//! wxmsg 桌面程序：内置 HTML/CSS（Bootstrap）界面的 WebView 外壳。
//!
//! 配置由 `config.rs` 读写，通过 `wxmsg-http` 控制真实 Hook。

// 以 GUI 子系统启动，避免双击时额外弹出命令行窗口。
#![windows_subsystem = "windows"]

mod backend;
mod config;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use config::AppConfig;
use serde_json::{json, Value};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::window::WindowBuilder;
use wry::{WebView, WebViewBuilder};

const CONFIG_FILE: &str = "config.toml";
type WebViewSlot = Rc<RefCell<Option<WebView>>>;

struct WebApp {
    config_path: PathBuf,
    config: AppConfig,
    server: Option<backend::HttpServer>,
    service: Option<backend::Service>,
    status: backend::ServiceStatus,
    log: String,
    /// 后台线程完成回调测试后写入，snapshot 每轮取出并回传前端。
    test_results: Arc<Mutex<Vec<Value>>>,
}

impl WebApp {
    fn new() -> Self {
        let config_path = default_config_path();
        let mut log = String::new();
        let config = match AppConfig::load(&config_path) {
            Ok(config) => config,
            Err(error) => {
                log.push_str(&format!("[配置] {error}\n"));
                AppConfig::default()
            }
        };
        let mut app = Self {
            config_path,
            config,
            server: None,
            service: None,
            status: backend::ServiceStatus::default(),
            log,
            test_results: Arc::new(Mutex::new(Vec::new())),
        };
        app.log_line(format!("配置文件: {}", app.config_path.display()));
        if !app.config_path.exists() {
            if let Err(error) = app.config.save(&app.config_path) {
                app.log_line(format!("初始化配置失败: {error}"));
            }
        }
        if let Err(error) = app.start_server() {
            app.log_line(format!("HTTP 服务启动失败: {error}"));
        }
        app
    }

    fn log_line(&mut self, line: impl AsRef<str>) {
        if !self.log.is_empty() && !self.log.ends_with('\n') {
            self.log.push('\n');
        }
        self.log.push_str(line.as_ref());
        self.log.push('\n');
        if self.log.len() > 200_000 {
            let keep_from = self.log.len() - 100_000;
            self.log = self.log[keep_from..].to_string();
        }
    }

    fn refresh_status(&mut self) {
        if let Some(service) = &self.service {
            self.status = service.status();
        }
    }

    fn start_server(&mut self) -> Result<(), String> {
        if self.server.is_some() {
            return Err("HTTP 服务已在运行".to_string());
        }
        let server = backend::HttpServer::start(self.config.to_http_config())?;
        let addr = server.addr();
        let service = server.service();
        self.status = service.status();
        self.server = Some(server);
        self.service = Some(service.clone());
        self.log_line(format!("HTTP 服务已启动: http://{addr}"));

        if self.config.auto_inject {
            if let Err(error) = service.inject().and_then(|_| service.start_listen()) {
                self.log_line(format!("自动注入失败: {error}"));
                return Err(format!("自动注入失败: {error}"));
            }
            self.log_line("自动注入并开始监听");
        }
        Ok(())
    }

    fn stop_server(&mut self) -> Result<(), String> {
        if let Some(service) = self.service.take() {
            let _ = service.unload();
        }
        if let Some(mut server) = self.server.take() {
            server.stop()?;
            self.status = backend::ServiceStatus::default();
            self.log_line("HTTP 服务已停止");
            Ok(())
        } else {
            Err("HTTP 服务未运行".to_string())
        }
    }

    fn with_service<F>(&mut self, action: F) -> Result<(), String>
    where
        F: FnOnce(&backend::Service) -> Result<(), String>,
    {
        let Some(service) = self.service.clone() else {
            return Err("请先启动 HTTP 服务".to_string());
        };
        let result = action(&service);
        self.refresh_status();
        match &result {
            Ok(()) => {}
            Err(error) => self.log_line(format!("操作失败: {error}")),
        }
        result
    }

    /// 向回调地址发一条测试消息。
    ///
    /// 必须在 Rust 侧发起：WebView 里的 `fetch` 会被 CORS 拦下（即便是 localhost）。
    /// 结果先入队，由下一轮 `snapshot` 带回前端。
    fn test_callback(&mut self, id: String, url: String) {
        let is_http = url
            .get(..7)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"));
        if !is_http {
            self.log_line(format!("回调测试失败: 不支持的地址 {url}"));
            if let Ok(mut queue) = self.test_results.lock() {
                queue.push(json!({
                    "id": id,
                    "ok": false,
                    "status": 0,
                    "error": "只支持 http:// 地址（https 暂不支持）",
                }));
            }
            return;
        }
        self.log_line(format!("回调测试: {url}"));

        let body = serde_json::to_vec(&json!({
            "seq": 0,
            "msg_type": 1,
            "from": "wxmsg-test",
            "content": "wxmsg 回调连通性测试",
            "msg_id": 0,
            "timestamp": 0,
        }))
        .unwrap_or_default();

        let results = self.test_results.clone();
        std::thread::spawn(move || {
            let payload = match post_json(&url, &body) {
                Ok(status) => json!({
                    "id": id,
                    "ok": (200..300).contains(&status),
                    "status": status,
                    "error": "",
                }),
                Err(error) => json!({
                    "id": id, "ok": false, "status": 0, "error": error,
                }),
            };
            if let Ok(mut queue) = results.lock() {
                queue.push(payload);
            }
        });
    }

    fn handle_command(&mut self, command: &str, payload: &Value) -> Option<(String, String)> {
        let result: Result<&str, String> = match command {
            "sync" | "get_state" => Ok(""),
            "start_server" => self.start_server().map(|_| "服务已启动"),
            "stop_server" => self.stop_server().map(|_| "服务已停止"),
            "save_config" => {
                let Some(config) = payload.get("config") else {
                    return Some(("danger".to_string(), "缺少配置内容".to_string()));
                };
                let silent = payload
                    .get("silent")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                match serde_json::from_value::<AppConfig>(config.clone()) {
                    Ok(config) => {
                        let callback_urls = config.effective_callback_urls();
                        for url in &callback_urls {
                            if let Err(error) = backend::validate_callback_url(url) {
                                return Some((
                                    "danger".to_string(),
                                    format!("回调地址无效: {error}"),
                                ));
                            }
                        }
                        if let Err(error) = config.save(&self.config_path) {
                            return Some(("danger".to_string(), error.to_string()));
                        }
                        // 判断哪些改动需要重启服务
                        let restart_needed = self
                            .server
                            .as_ref()
                            .map(|server| {
                                let addr = server.addr();
                                let want_host = if config.host.trim().is_empty() {
                                    "127.0.0.1"
                                } else {
                                    config.host.trim()
                                };
                                addr.ip().to_string() != want_host || addr.port() != config.port
                            })
                            .unwrap_or(false);

                        self.config = config;
                        // 统一应用可热更项：token + 回调列表
                        if let Some(service) = &self.service {
                            service.update_token(self.config.effective_token());
                            if let Err(error) = service.update_callbacks(callback_urls) {
                                return Some((
                                    "danger".to_string(),
                                    format!("更新回调地址失败: {error}"),
                                ));
                            }
                        }
                        self.log_line(format!("配置已保存: {}", self.config_path.display()));

                        if silent {
                            Ok("")
                        } else if restart_needed {
                            Ok("已保存。端口/监听地址改动需重启服务才生效")
                        } else {
                            Ok("配置已保存")
                        }
                    }
                    Err(error) => Err(format!("配置格式无效: {error}")),
                }
            }
            "inject" => self
                .with_service(|service| service.inject().and_then(|_| service.start_listen()))
                .map(|_| "注入成功，已开始监听"),
            "unload" => self
                .with_service(|service| service.unload())
                .map(|_| "卸载成功"),
            "listen" => self
                .with_service(|service| service.start_listen())
                .map(|_| "已开始监听"),
            "unlisten" => self
                .with_service(|service| service.stop_listen())
                .map(|_| "已取消监听"),
            "test_callback" => {
                // 由 Rust 侧直接发 HTTP 请求，绕开 WebView 的 CORS 限制。
                let id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let url = payload
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                self.test_callback(id, url);
                Ok("")
            }
            "copy_text" => {
                let text = payload
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if text.is_empty() {
                    Err("没有可复制的内容".to_string())
                } else {
                    copy_to_clipboard(&text)
                        .map(|_| "已复制")
                        .map_err(|error| format!("复制失败：{error}"))
                }
            }
            other => Err(format!("未知命令: {other}")),
        };

        match result {
            Ok(message) if !message.is_empty() => {
                Some(("success".to_string(), message.to_string()))
            }
            Ok(_) => None,
            Err(error) => Some(("danger".to_string(), error)),
        }
    }

    fn snapshot(&mut self, notice: Option<(String, String)>) -> Value {
        self.refresh_status();
        let messages = self
            .service
            .as_ref()
            .map(|service| service.recent_messages(100))
            .unwrap_or_default();
        let callback_list = self
            .service
            .as_ref()
            .map(|service| service.callback_urls())
            .unwrap_or_default();
        let addr = self
            .server
            .as_ref()
            .map(|server| format!("{}", server.addr()))
            .unwrap_or_else(|| "—".to_string());
        let notice = notice.map(|(level, text)| json!({"level": level, "text": text}));
        // 运行日志 = GUI 自身操作日志 + 服务层事件日志（服务/回调/收发）
        let log_text = {
            let mut out = String::new();
            let local = self.log.trim_end_matches('\n');
            if !local.is_empty() {
                out.push_str(local);
                out.push('\n');
            }
            if let Some(service) = &self.service {
                for line in service.events() {
                    out.push_str(&line);
                    out.push('\n');
                }
            }
            out
        };
        // 取出后台线程完成的回调测试结果（取完即清空）
        let test_results: Vec<Value> = self
            .test_results
            .lock()
            .map(|mut queue| queue.drain(..).collect())
            .unwrap_or_default();
        json!({
            "type": "state",
            "config": self.config,
            "status": self.status,
            "callback_list": callback_list,
            "addr": addr,
            "messages": messages,
            "server_running": self.server.is_some(),
            "log": log_text,
            "notice": notice,
            "test_results": test_results,
        })
    }
}

impl Drop for WebApp {
    fn drop(&mut self) {
        if let Some(service) = self.service.take() {
            let _ = service.unload();
        }
        if let Some(mut server) = self.server.take() {
            let _ = server.stop();
        }
    }
}

/// 解析测试回调使用的 http URL，返回 Host、连接地址和请求路径。
fn parse_http_target(url: &str) -> Result<(String, String, String), String> {
    let Some(scheme) = url.get(..7) else {
        return Err("只支持 http:// 地址".to_string());
    };
    if !scheme.eq_ignore_ascii_case("http://") {
        return Err("只支持 http:// 地址".to_string());
    }
    let rest = &url[7..];
    let (host_port, raw_path) = match rest.find(|character| character == '/' || character == '?') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if host_port.is_empty() {
        return Err("回调地址缺少主机名".to_string());
    }
    let path = if raw_path.starts_with('/') {
        raw_path.to_string()
    } else if raw_path.starts_with('?') {
        format!("/{raw_path}")
    } else {
        "/".to_string()
    };
    let addr = if host_port.starts_with('[') {
        if host_port.contains("]:") {
            host_port.to_string()
        } else {
            format!("{host_port}:80")
        }
    } else if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{host_port}:80")
    };
    Ok((host_port.to_string(), addr, path))
}

/// 向指定 http 地址 POST 一段 JSON，返回状态码。
///
/// 手写最简 HTTP/1.1，避免给 GUI 引入 async 运行时依赖。
fn post_json(url: &str, body: &[u8]) -> Result<u16, String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    let (host_header, addr, path) = parse_http_target(url)?;
    let mut stream =
        TcpStream::connect(&addr).map_err(|error| format!("连接 {addr} 失败: {error}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(8)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(8)));

    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\nUser-Agent: wxmsg-gui\r\n\r\n",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.write_all(body))
        .map_err(|error| format!("发送失败: {error}"))?;

    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let head = String::from_utf8_lossy(&response);
    head.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| "响应格式无效".to_string())
}

/// 把文本写入 Windows 剪贴板（CF_UNICODETEXT）。
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    use std::ptr;
    extern "system" {
        fn OpenClipboard(hwnd: *mut core::ffi::c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn CloseClipboard() -> i32;
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut core::ffi::c_void;
        fn GlobalLock(handle: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn GlobalUnlock(handle: *mut core::ffi::c_void) -> i32;
        fn GlobalFree(handle: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn SetClipboardData(format: u32, handle: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;

    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();

    unsafe {
        // 剪贴板可能被别的程序占用，重试几次
        let mut opened = false;
        for _ in 0..10 {
            if OpenClipboard(ptr::null_mut()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        if !opened {
            return Err("打开剪贴板失败（可能被其它程序占用）".to_string());
        }

        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if handle.is_null() {
            CloseClipboard();
            return Err("分配剪贴板内存失败".to_string());
        }
        let locked = GlobalLock(handle) as *mut u16;
        if locked.is_null() {
            GlobalFree(handle);
            CloseClipboard();
            return Err("锁定剪贴板内存失败".to_string());
        }
        ptr::copy_nonoverlapping(wide.as_ptr(), locked, wide.len());
        GlobalUnlock(handle);

        EmptyClipboard();
        if SetClipboardData(CF_UNICODETEXT, handle).is_null() {
            GlobalFree(handle);
            CloseClipboard();
            return Err("写入剪贴板失败".to_string());
        }
        CloseClipboard();
    }
    Ok(())
}

fn send_state(app: &Rc<RefCell<WebApp>>, slot: &WebViewSlot, notice: Option<(String, String)>) {
    let value = {
        let mut app = app.borrow_mut();
        app.snapshot(notice)
    };
    let Ok(serialized) = serde_json::to_string(&value) else {
        return;
    };
    let serialized = serialized.replace("</", "<\\/");
    if let Some(webview) = slot.borrow().as_ref() {
        let _ = webview.evaluate_script(&format!("window.onNative({serialized});"));
    }
}

fn handle_ipc(app: &Rc<RefCell<WebApp>>, slot: &WebViewSlot, body: &str) {
    let value: Value = match serde_json::from_str(body) {
        Ok(value) => value,
        Err(error) => {
            send_state(
                app,
                slot,
                Some(("danger".to_string(), format!("命令 JSON 无效: {error}"))),
            );
            return;
        }
    };
    let command = value.get("cmd").and_then(Value::as_str).unwrap_or_default();
    let notice = {
        let mut app = app.borrow_mut();
        app.handle_command(command, &value)
    };
    send_state(app, slot, notice);
}

/// 窗口图标：直接用 build 时嵌入的 256×256 PNG 解码，不走 Win32 资源 API。
///
/// 早前版本用 `LoadIconW` + `DrawIconEx` 取图标，在部分环境下会让进程启动即退出；
/// 这里改成纯内存解码，稳定且不依赖资源 ID。
fn load_window_icon() -> Option<tao::window::Icon> {
    const ICON_PNG: &[u8] = include_bytes!("../assets/wxmsg_icon_256.png");

    let decoder = png::Decoder::new(ICON_PNG);
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buffer).ok()?;

    // 统一成 RGBA8
    let rgba = match info.color_type {
        png::ColorType::Rgba => {
            buffer.truncate(info.buffer_size());
            buffer
        }
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for chunk in buffer.chunks_exact(3) {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        _ => return None,
    };

    tao::window::Icon::from_rgba(rgba, info.width, info.height).ok()
}

fn default_config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("WXMSG_CONFIG") {
        return PathBuf::from(path);
    }
    let current = PathBuf::from(CONFIG_FILE);
    if current.exists() {
        return current;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join(CONFIG_FILE);
        }
    }
    current
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let event_loop = EventLoop::new();
    let mut builder = WindowBuilder::new()
        .with_title("wxmsg")
        .with_inner_size(LogicalSize::new(1180.0, 780.0))
        .with_min_inner_size(LogicalSize::new(920.0, 620.0));
    // 任务栏/标题栏图标：从 exe 自身资源里读，和嵌入的 ICO 保持一致
    if let Some(icon) = load_window_icon() {
        builder = builder.with_window_icon(Some(icon));
    }
    let window = builder.build(&event_loop)?;

    let app = Rc::new(RefCell::new(WebApp::new()));
    let slot: WebViewSlot = Rc::new(RefCell::new(None));
    let initial = {
        let mut app = app.borrow_mut();
        app.snapshot(None)
    };
    let initial_json = serde_json::to_string(&initial)?.replace("</", "<\\/");
    let html = include_str!("ui/index.html")
        .replace("__BOOTSTRAP_CSS__", include_str!("ui/bootstrap.min.css"))
        .replace("__INITIAL_STATE__", &initial_json);

    let app_for_ipc = app.clone();
    let slot_for_ipc = slot.clone();
    let webview = WebViewBuilder::new()
        .with_html(html)
        .with_ipc_handler(move |request| {
            handle_ipc(&app_for_ipc, &slot_for_ipc, request.body());
        })
        .build(&window)?;
    *slot.borrow_mut() = Some(webview);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            *control_flow = ControlFlow::Exit;
        }
        let _ = &window;
    });
}

#[cfg(test)]
mod tests {
    use super::parse_http_target;

    #[test]
    fn parses_query_without_path() {
        let (host, addr, path) =
            parse_http_target("http://127.0.0.1:8080?x=1").expect("URL 应解析成功");
        assert_eq!(host, "127.0.0.1:8080");
        assert_eq!(addr, "127.0.0.1:8080");
        assert_eq!(path, "/?x=1");
    }

    #[test]
    fn parses_ipv6_default_port() {
        let (host, addr, path) = parse_http_target("HTTP://[::1]?x=1").expect("URL 应解析成功");
        assert_eq!(host, "[::1]");
        assert_eq!(addr, "[::1]:80");
        assert_eq!(path, "/?x=1");
    }
}
