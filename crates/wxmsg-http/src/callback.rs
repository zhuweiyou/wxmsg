//! 消息回调客户端：独立后台队列 + 固定线程，用 `std::net::TcpStream` 发最简 HTTP POST。
//!
//! 仅支持 `http://`。消息 JSON 投递到有界队列后立即返回，不等待回调结果；
//! 后台线程串行发送，每条消息最多重试两次（间隔 200ms、500ms）。

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const IO_TIMEOUT: Duration = Duration::from_millis(500);
const RETRY_DELAYS_MS: [u64; 2] = [200, 500];
/// 回调队列容量，满时丢最旧消息。
const CALLBACK_QUEUE_CAPACITY: usize = 4096;

/// 有界回调队列（`Mutex<VecDeque>` + `Condvar`）。
#[derive(Clone)]
pub struct CallbackQueue {
    shared: Arc<(Mutex<VecDeque<Vec<u8>>>, Condvar)>,
    stopped: Arc<AtomicBool>,
    capacity: usize,
}

impl CallbackQueue {
    pub fn new(capacity: usize) -> Self {
        Self {
            shared: Arc::new((Mutex::new(VecDeque::new()), Condvar::new())),
            stopped: Arc::new(AtomicBool::new(false)),
            capacity,
        }
    }

    /// 入队一条回调请求体；队列满时丢最旧的一条并打日志。
    pub fn push(&self, body: Vec<u8>) {
        let (lock, condvar) = &*self.shared;
        let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let mut dropped = false;
        while queue.len() >= self.capacity {
            queue.pop_front();
            dropped = true;
        }
        queue.push_back(body);
        condvar.notify_one();
        if dropped {
            eprintln!(
                "[wxmsg-http] 回调队列已满（{} 条），丢弃最旧消息",
                self.capacity
            );
        }
    }

    fn pop(&self) -> Option<Vec<u8>> {
        let (lock, condvar) = &*self.shared;
        let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if self.stopped.load(Ordering::SeqCst) {
                return None;
            }
            if let Some(body) = queue.pop_front() {
                return Some(body);
            }
            queue = condvar
                .wait(queue)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// 通知后台线程退出；队列里未发送的消息不再投递。
    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let (_, condvar) = &*self.shared;
        condvar.notify_all();
    }

    /// 当前等待发送的回调条数。
    pub(crate) fn len(&self) -> usize {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

/// 启动回调后台线程，返回投递队列；地址移除时由 `shutdown` 停止。
pub fn start_worker(url: String, events: crate::server::EventLog) -> Arc<CallbackQueue> {
    let queue = Arc::new(CallbackQueue::new(CALLBACK_QUEUE_CAPACITY));
    let worker_queue = queue.clone();
    std::thread::spawn(move || {
        while let Some(body) = worker_queue.pop() {
            match post_json_with_retry(&url, &body) {
                Ok(status) => {
                    crate::server::record_event(&events, "回调", format!("{url} → HTTP {status}"))
                }
                Err(error) => {
                    crate::server::record_event(&events, "回调失败", format!("{url} → {error}"))
                }
            }
        }
    });
    queue
}

/// 后台线程内的发送逻辑：首次 + 两次重试；成功返回状态码，最终失败返回错误。
fn post_json_with_retry(url: &str, body: &[u8]) -> Result<u16, String> {
    let mut delays = RETRY_DELAYS_MS.iter();
    loop {
        match post_json_once(url, body) {
            Ok(status) => {
                println!("[wxmsg-http] 消息回调成功: {url} status={status}");
                return Ok(status);
            }
            Err(error) => match delays.next() {
                Some(delay) => std::thread::sleep(Duration::from_millis(*delay)),
                None => {
                    eprintln!("[wxmsg-http] 消息回调失败（已重试 2 次）: {url} error={error}");
                    return Err(error);
                }
            },
        }
    }
}

fn post_json_once(url: &str, body: &[u8]) -> Result<u16, String> {
    let target = parse_http_url(url)?;
    let address = target.authority();
    let socket_address = address
        .to_socket_addrs()
        .map_err(|error| format!("解析回调地址 {address} 失败: {error}"))?
        .next()
        .ok_or_else(|| format!("回调地址 {address} 没有可用 IP"))?;
    let mut stream = TcpStream::connect_timeout(&socket_address, CONNECT_TIMEOUT)
        .map_err(|error| format!("连接回调地址 {address} 失败: {error}"))?;
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));

    let host_header = target.host_header();
    let head = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        target.path,
        host_header,
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .map_err(|error| format!("写回调请求头失败: {error}"))?;
    stream
        .write_all(body)
        .map_err(|error| format!("写回调请求体失败: {error}"))?;
    stream
        .flush()
        .map_err(|error| format!("刷新回调连接失败: {error}"))?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .map_err(|error| format!("读取回调响应失败: {error}"))?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| format!("回调响应状态行不合法: {status_line:?}"))?;
    if (200..300).contains(&status) {
        Ok(status)
    } else {
        Err(format!("回调响应 HTTP {status}"))
    }
}

struct HttpTarget {
    host: String,
    port: u16,
    path: String,
}

impl HttpTarget {
    fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn host_header(&self) -> String {
        if self.host.contains(':') {
            if self.port == 80 {
                format!("[{}]", self.host)
            } else {
                format!("[{}]:{}", self.host, self.port)
            }
        } else if self.port == 80 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

fn parse_http_url(url: &str) -> Result<HttpTarget, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "回调地址只支持 http://".to_string())?;
    let (authority, suffix) = match rest.find(|character| character == '/' || character == '?') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err("回调地址缺少主机名".to_string());
    }
    let path = if suffix.starts_with('/') {
        suffix.to_string()
    } else if suffix.starts_with('?') {
        format!("/{suffix}")
    } else {
        "/".to_string()
    };

    let (host, port) = if let Some(value) = authority.strip_prefix('[') {
        let (host, tail) = value
            .split_once(']')
            .ok_or_else(|| "回调地址中的 IPv6 方括号不完整".to_string())?;
        let port = if tail.is_empty() {
            80
        } else if let Some(port) = tail.strip_prefix(':') {
            parse_port(port)?
        } else {
            return Err("回调地址中的 IPv6 端口格式错误".to_string());
        };
        (host.to_string(), port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return Err("IPv6 回调地址请使用 [] 包裹".to_string());
        }
        (host.to_string(), parse_port(port)?)
    } else {
        (authority.to_string(), 80)
    };

    if host.is_empty() {
        return Err("回调地址缺少主机名".to_string());
    }
    Ok(HttpTarget { host, port, path })
}

/// 启动前校验回调地址，避免服务启动后才在每条消息上重复失败。
pub(crate) fn validate_http_url(url: &str) -> Result<(), String> {
    parse_http_url(url).map(|_| ())
}

fn parse_port(value: &str) -> Result<u16, String> {
    value
        .parse::<u16>()
        .map_err(|_| format!("回调地址端口不合法: {value}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_url_with_port_and_path() {
        let target = parse_http_url("http://127.0.0.1:8080/msg?x=1").expect("URL 应解析成功");
        assert_eq!(target.host, "127.0.0.1");
        assert_eq!(target.port, 8080);
        assert_eq!(target.path, "/msg?x=1");
    }

    #[test]
    fn defaults_to_port_80_and_root_path() {
        let target = parse_http_url("http://localhost").expect("URL 应解析成功");
        assert_eq!(target.host, "localhost");
        assert_eq!(target.port, 80);
        assert_eq!(target.path, "/");
    }

    #[test]
    fn rejects_https_url() {
        assert!(parse_http_url("https://127.0.0.1/msg").is_err());
    }

    #[test]
    fn parses_ipv6_url() {
        let target = parse_http_url("http://[::1]:9000/msg").expect("URL 应解析成功");
        assert_eq!(target.host, "::1");
        assert_eq!(target.port, 9000);
        assert_eq!(target.authority(), "[::1]:9000");
        assert_eq!(target.host_header(), "[::1]:9000");
    }

    #[test]
    fn parses_query_without_explicit_path() {
        let target = parse_http_url("http://127.0.0.1:8080?x=1").expect("URL 应解析成功");
        assert_eq!(target.host, "127.0.0.1");
        assert_eq!(target.port, 8080);
        assert_eq!(target.path, "/?x=1");
    }

    #[test]
    fn callback_queue_drops_oldest() {
        let queue = CallbackQueue::new(2);
        queue.push(b"one".to_vec());
        queue.push(b"two".to_vec());
        queue.push(b"three".to_vec());
        assert_eq!(queue.pop(), Some(b"two".to_vec()));
        assert_eq!(queue.pop(), Some(b"three".to_vec()));
    }

    #[test]
    fn callback_queues_are_independent() {
        let first = CallbackQueue::new(1);
        let second = CallbackQueue::new(1);
        first.push(b"first-a".to_vec());
        second.push(b"second-a".to_vec());
        first.push(b"first-b".to_vec());
        assert_eq!(first.pop(), Some(b"first-b".to_vec()));
        assert_eq!(second.pop(), Some(b"second-a".to_vec()));
    }

    #[test]
    fn posts_json_to_local_server() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("测试监听应成功");
        let address = listener.local_addr().expect("应能读取测试地址");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("应接受回调连接");
            let mut reader = BufReader::new(stream.try_clone().expect("应能克隆连接"));
            let mut request_line = String::new();
            reader.read_line(&mut request_line).expect("应读到请求行");
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("应读到请求头");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().expect("Content-Length 应是数字");
                }
            }
            let mut body = vec![0u8; content_length];
            std::io::Read::read_exact(&mut reader, &mut body).expect("应读到请求体");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .expect("应写回响应");
            (request_line, body)
        });

        let status =
            post_json_once(&format!("http://{address}/msg"), br#"{"seq":1}"#).expect("回调应成功");
        let (request_line, body) = server.join().expect("测试服务应结束");
        assert_eq!(status, 200);
        assert!(request_line.starts_with("POST /msg HTTP/1.1"));
        assert_eq!(body, br#"{"seq":1}"#);
    }
}
