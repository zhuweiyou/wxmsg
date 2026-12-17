//! wxhook GUI 的共享状态、日志与心跳探测。

use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wxhook::backend;
use wxhook::config::{self, AppConfig};

#[derive(Clone, Default)]
pub struct WxStatus {
    pub reachable: bool,
    pub logged_in: bool,
    pub login_status: i32,
    pub wxid: String,
    pub pid: Option<u32>,
    pub module_base: u64,
}

pub struct Data {
    pub config_path: PathBuf,
    pub config: AppConfig,
    pub server: Option<backend::HttpServer>,
    pub service: Option<backend::Service>,
    pub wx: Arc<Mutex<WxStatus>>,
    pub injecting: Arc<AtomicBool>,
    pub probe_port: Arc<AtomicUsize>,
    pub bg_log: Arc<Mutex<String>>,
    pub log: String,
}

impl Default for Data {
    fn default() -> Self {
        Self {
            config_path: PathBuf::new(),
            config: AppConfig::default(),
            server: None,
            service: None,
            wx: Arc::new(Mutex::new(WxStatus::default())),
            injecting: Arc::new(AtomicBool::new(false)),
            probe_port: Arc::new(AtomicUsize::new(0)),
            bg_log: Arc::new(Mutex::new(String::new())),
            log: String::new(),
        }
    }
}

pub fn push_log(data: &mut Data, line: &str) {
    if !data.log.is_empty() && !data.log.ends_with('\n') {
        data.log.push('\n');
    }
    data.log.push_str(line);
    data.log.push('\n');
    if data.log.len() > 200_000 {
        let mut keep = data.log.len() - 100_000;
        while keep < data.log.len() && !data.log.is_char_boundary(keep) {
            keep += 1;
        }
        data.log = data.log[keep..].to_string();
    }
}

/// 处理掉 service 累积的事件和后台日志，拼进 UI 日志。
pub fn drain_logs(data: &mut Data) {
    let events = data
        .service
        .as_ref()
        .map(|service| service.take_events())
        .unwrap_or_default();
    for line in events {
        push_log(data, &line);
    }
    let bg = std::mem::take(&mut *data.bg_log.lock().unwrap_or_else(|e| e.into_inner()));
    for line in bg.lines() {
        if !line.is_empty() {
            push_log(data, line);
        }
    }
}

pub fn callback_text(callbacks: &[config::CallbackConfig]) -> String {
    callbacks
        .iter()
        .map(|cb| {
            if cb.enabled {
                cb.url.clone()
            } else {
                format!("# {}", cb.url)
            }
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

pub fn parse_callbacks(text: &str) -> Vec<config::CallbackConfig> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let (enabled, url) = match line.strip_prefix('#') {
            Some(url) => (false, url.trim()),
            None => (true, line),
        };
        if !url.is_empty() {
            out.push(config::CallbackConfig {
                url: url.to_string(),
                enabled,
            });
        }
    }
    out
}

pub fn login_text(s: &WxStatus) -> &'static str {
    if !s.reachable {
        return "未连接";
    }
    if s.logged_in {
        return "已登录";
    }
    match s.login_status {
        0 => "未登录",
        1 => "待手机确认",
        2 => "登录中",
        3 => "已登录",
        4 => "点击登录界面",
        _ => "未知",
    }
}

pub fn msg_type_label(t: i32) -> &'static str {
    match t {
        1 => "文本",
        3 => "图片",
        34 => "语音",
        42 => "名片",
        43 => "视频",
        47 => "表情",
        48 => "位置",
        49 => "链接/附件",
        2001 => "红包",
        2002 => "小程序",
        2003 => "群邀请",
        10000 => "系统消息",
        _ => "未知",
    }
}

pub fn format_time(timestamp_ms: u64) -> String {
    if timestamp_ms == 0 {
        return "—".to_string();
    }
    let Ok(utc) = time::OffsetDateTime::from_unix_timestamp((timestamp_ms / 1000) as i64) else {
        return timestamp_ms.to_string();
    };
    let local = match time::UtcOffset::current_local_offset() {
        Ok(offset) => utc.to_offset(offset),
        Err(_) => utc,
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        local.year(),
        u8::from(local.month()),
        local.day(),
        local.hour(),
        local.minute(),
        local.second()
    )
}

/// 对 Hook HTTP 端口做一次 getLoginStatus 探测（500ms 超时）。
pub fn query_login_status(port: u16) -> Option<(i32, String, Option<u32>)> {
    let addr = format!("127.0.0.1:{port}");
    let addr: std::net::SocketAddr = addr.parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let body = r#"{"type":"getLoginStatus","data":{}}"#;
    let req = format!(
        "POST /wechat/httpapi HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    use std::io::{Read, Write};
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let body = text.find("\r\n\r\n").map(|i| &text[i + 4..]).unwrap_or("");
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let status = value
        .get("result")
        .and_then(|r| r.get("status"))
        .and_then(|v| v.as_i64())
        .unwrap_or(-1) as i32;
    let wxid = value
        .get("wxid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let pid = value.get("pid").and_then(|v| v.as_u64()).map(|v| v as u32);
    Some((status, wxid, pid))
}

pub fn spawn_heartbeat(
    status: Arc<Mutex<WxStatus>>,
    probe_port: Arc<AtomicUsize>,
    injecting: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        let mut last = WxStatus::default();
        loop {
            std::thread::sleep(Duration::from_millis(1000));
            let port = probe_port.load(Ordering::Relaxed) as u16;
            if port < 1024 {
                if let Ok(mut guard) = status.lock() {
                    *guard = WxStatus::default();
                }
                continue;
            }
            if injecting.load(Ordering::Relaxed) {
                continue;
            }
            let preserved_module_base = status
                .lock()
                .map(|guard| guard.module_base)
                .unwrap_or(last.module_base);
            let next = match query_login_status(port) {
                Some((login_status, wxid, pid)) => WxStatus {
                    reachable: true,
                    logged_in: login_status == 3,
                    login_status,
                    wxid,
                    pid: pid.or(last.pid),
                    module_base: preserved_module_base,
                },
                None => WxStatus {
                    reachable: false,
                    pid: last.pid,
                    module_base: preserved_module_base,
                    ..WxStatus::default()
                },
            };
            if let Ok(mut guard) = status.lock() {
                *guard = next.clone();
            }
            last = next;
        }
    });
}
