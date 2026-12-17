//! wxhook 桌面程序：内置 HTML/CSS（Bootstrap）界面的 WebView 外壳。
//!
//! 配置由 `config.rs` 读写，通过 `wxhook-http` 控制真实 Hook。

// 以 GUI 子系统启动，避免双击时额外弹出命令行窗口。
#![windows_subsystem = "windows"]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::window::WindowBuilder;
use wry::{WebView, WebViewBuilder};
use wxhook::config::AppConfig;
use wxhook::{backend, inject};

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
    /// hooks\ 目录扫描结果（dll + 配对 json），供「注入参数」面板下拉。
    hooks: Vec<Value>,
    /// wxhook 心跳状态（后台线程写入，UI 只读快照，绝不阻塞 UI）
    wxhook_status: Arc<Mutex<WxhookStatus>>,
    /// 注入是否进行中（后台线程）
    injecting: Arc<AtomicBool>,
    /// 心跳线程要探测的端口（0=不探测）
    probe_port: Arc<AtomicUsize>,
    /// 后台线程（注入/授权）日志缓冲，snapshot 每轮取走
    bg_log: Arc<Mutex<String>>,
    /// 上一次推送的完整状态 JSON（用于判断是否有变化，未变则回 noop）
    last_state_json: String,
}

/// wxhook 心跳结果（后台线程轮询，UI 只读）
#[derive(Clone, Debug, Default, serde::Serialize)]
struct WxhookStatus {
    /// HTTP 连通（=注入成功）
    reachable: bool,
    /// 登录状态：result.status == 3
    logged_in: bool,
    /// 官方 result.status 原值：0未登录 1待手机确认 2登录中 3完成 4点击登录界面 5未知
    login_status: i32,
    /// 当前登录的 wxid
    wxid: String,
    /// 微信 pid
    pid: Option<u32>,
    /// 已加载 Hook 模块的基址（HMODULE），卸载用
    #[serde(skip)]
    module_base: u64,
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
            hooks: Vec::new(),
            wxhook_status: Arc::new(Mutex::new(WxhookStatus::default())),
            injecting: Arc::new(AtomicBool::new(false)),
            probe_port: Arc::new(AtomicUsize::new(0)),
            bg_log: Arc::new(Mutex::new(String::new())),
            last_state_json: String::new(),
        };
        app.log_line(format!(
            "[服务] 配置 {}",
            app.config_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        ));
        if !app.config_path.exists() {
            if let Err(error) = app.config.save(&app.config_path) {
                app.log_line(format!("[服务] 初始化配置失败: {error}"));
            }
        }
        if let Err(error) = app.start_server() {
            app.log_line(format!("[服务] HTTP 启动失败: {error}"));
        }
        // 启动即用配置里的端口开始探测（不必等前端第一次 sync）
        app.probe_port
            .store(app.config.inject.port as usize, Ordering::Relaxed);
        app.spawn_heartbeat();
        if let Err(error) = app.inject_wxhook() {
            app.log_line(format!("[注入] 自动注入失败: {error}"));
        }
        app
    }

    /// 起常驻心跳线程：每 1 秒探一次 wxhook（短超时，绝不阻塞 UI）
    fn spawn_heartbeat(&self) {
        let wxhook_status = self.wxhook_status.clone();
        let probe_port = self.probe_port.clone();
        let injecting = self.injecting.clone();
        let mut last = WxhookStatus::default();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(1000));
            let port = probe_port.load(Ordering::Relaxed);
            if port < 1024 {
                if let Ok(mut guard) = wxhook_status.lock() {
                    *guard = WxhookStatus::default();
                }
                continue;
            }
            // 注入进行中时先不探（避免和注入线程抢进程）
            let busy = injecting.load(Ordering::Relaxed);
            let url = format!("http://127.0.0.1:{port}/wechat/httpapi");
            let body = r#"{"type":"getLoginStatus","data":{}}"#;
            let next = match post_json_timeout(&url, body.as_bytes(), 500) {
                Ok(text) => {
                    let mut state = WxhookStatus {
                        reachable: true,
                        ..Default::default()
                    };
                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                        // 官方 getLoginStatus：result.status 0~5，3=登录完成
                        let result = value.get("result");
                        if let Some(status) =
                            result.and_then(|r| r.get("status")).and_then(Value::as_i64)
                        {
                            state.login_status = status as i32;
                            state.logged_in = status == 3;
                        }
                        // wxid / pid 在顶层
                        if let Some(wxid) = value.get("wxid").and_then(Value::as_str) {
                            state.wxid = wxid.to_string();
                        }
                        if let Some(pid) = value.get("pid").and_then(Value::as_i64) {
                            state.pid = Some(pid as u32);
                        }
                    }
                    state
                }
                Err(_) => WxhookStatus {
                    reachable: false,
                    pid: last.pid,
                    ..Default::default()
                },
            };
            let next = if busy && last.pid.is_some() && next.pid.is_none() {
                WxhookStatus {
                    pid: last.pid,
                    ..next
                }
            } else {
                next
            };
            if let Ok(mut guard) = wxhook_status.lock() {
                *guard = next.clone();
            }
            last = next;
        });
    }

    fn log_line(&mut self, line: impl AsRef<str>) {
        if !self.log.is_empty() && !self.log.ends_with('\n') {
            self.log.push('\n');
        }
        self.log.push_str(line.as_ref());
        self.log.push('\n');
        if self.log.len() > 200_000 {
            // 按字节估算截断点后，向下回退到最近的 UTF-8 字符边界。
            // 直接按字节切 `self.log[keep_from..]` 会把中文（3 字节）从中间切开，
            // 触发 "byte index is not a char boundary" panic；而该 panic 发生在
            // WebView2 IPC 回调（跨 FFI extern）里，会升级成 non-unwinding panic →
            // __fastfail → 进程 0xc0000409(STATUS_STACK_BUFFER_OVERRUN)/BEX64 崩溃。
            let mut keep_from = self.log.len() - 100_000;
            while keep_from < self.log.len() && !self.log.is_char_boundary(keep_from) {
                keep_from += 1;
            }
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
        self.log_line(format!("[服务] 监听 http://{addr}"));
        Ok(())
    }

    fn stop_server(&mut self) -> Result<(), String> {
        if let Some(mut server) = self.server.take() {
            let _ = server.stop();
            self.service = None;
            self.status = backend::ServiceStatus::default();
            self.log_line("[服务] 已停止");
            Ok(())
        } else {
            Err("HTTP 服务未运行".to_string())
        }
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
            self.log_line(format!("[回调] 测试失败: 不支持的地址 {url}"));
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
        self.log_line(format!("[回调] 测试 {url}"));

        let body = serde_json::to_vec(&json!({
            "seq": 0,
            "msg_type": 1,
            "from": "wxhook-test",
            "content": "wxhook 回调连通性测试",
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

    /// 组装 wxhook 的 callBackUrl。
    ///
    /// 由 Hook 直接推送到所有地址（本机端点 + 「消息回调」页启用地址），
    /// 本机接收端点只负责面板展示与日志，不再二次转发。
    fn build_callback_url(&self) -> String {
        let mut urls: Vec<String> = Vec::new();
        // 1) 我们自己的接收端点（面板显示消息靠它）
        let host = if self.config.host.trim().is_empty() {
            "127.0.0.1"
        } else {
            self.config.host.trim()
        };
        urls.push(format!(
            "http://{host}:{}/wxhook/callback",
            self.config.port
        ));
        // 2) 用户在「消息回调」页启用的地址（Hook 直接推送，不经本机转发）
        for url in self.config.effective_callback_urls() {
            let trimmed = url.trim().to_string();
            if !trimmed.is_empty() && !urls.iter().any(|item| item == &trimmed) {
                urls.push(trimmed);
            }
        }
        urls.join(",")
    }

    /// 组装 wxhook 启动参数 JSON（port 必填 + 可选勾选项）
    fn build_wxhook_config(&self) -> String {
        let inj = &self.config.inject;
        let mut map = serde_json::Map::new();
        map.insert("port".to_string(), json!(inj.port.to_string()));
        map.insert("callBackUrl".to_string(), json!(self.build_callback_url()));
        map.insert("cacheData".to_string(), json!(""));
        map.insert("timeOut".to_string(), json!("5000"));
        map.insert("flag".to_string(), json!(""));
        map.insert("ver".to_string(), json!(""));
        map.insert(
            "decryptImg".to_string(),
            json!(if inj.decrypt_img { "1" } else { "0" }),
        );
        map.insert(
            "autoLogin".to_string(),
            json!(if inj.auto_login { "1" } else { "0" }),
        );
        map.insert(
            "resend".to_string(),
            json!(if inj.resend { "1" } else { "0" }),
        );
        map.insert(
            "httpMode".to_string(),
            json!(if inj.http_mode { "1" } else { "0" }),
        );
        map.insert(
            "groupMemberEvent".to_string(),
            json!(if inj.group_member_event { "1" } else { "0" }),
        );
        map.insert(
            "revokeMsgEvent".to_string(),
            json!(if inj.revoke_msg_event { "1" } else { "0" }),
        );
        map.insert(
            "hookSilk".to_string(),
            json!(if inj.hook_silk { "1" } else { "0" }),
        );
        map.insert(
            "handleQuotedMsg".to_string(),
            json!(if inj.handle_quoted_msg { "1" } else { "0" }),
        );
        Value::Object(map).to_string()
    }

    /// 用 wxhook 注入微信（后台线程执行，UI 立即返回不阻塞）
    fn inject_wxhook(&mut self) -> Result<(), String> {
        if self.injecting.load(Ordering::Relaxed) {
            return Err("正在注入中，请稍候".to_string());
        }
        let inj = self.config.inject.clone();
        if inj.dll.trim().is_empty() {
            return Err("请先在「注入参数」选择 Hook DLL".to_string());
        }
        if inj.port < 1024 {
            return Err("HTTP 端口必须 >= 1024".to_string());
        }
        if inj.weixin_path.trim().is_empty() {
            return Err("请先填写微信 exe 路径".to_string());
        }
        if !std::path::Path::new(inj.weixin_path.trim()).exists() {
            return Err(format!("微信 exe 不存在: {}", inj.weixin_path));
        }
        let dll_path = hooks_dir().join(inj.dll.trim());
        if !dll_path.exists() {
            return Err(format!("DLL 不存在: {}", dll_path.display()));
        }

        let config_json = self.build_wxhook_config();
        self.log_line(format!("[注入] 启动参数 {config_json}"));
        let params = inject::InjectParams {
            dll_path: dll_path.display().to_string(),
            exe_path: inj.weixin_path.clone(),
            config_json,
            patch: true,
        };

        self.injecting.store(true, Ordering::Relaxed);
        // 注入完成后立即让心跳去探这个端口
        self.probe_port.store(inj.port as usize, Ordering::Relaxed);

        let injecting = self.injecting.clone();
        let wxhook_status = self.wxhook_status.clone();
        let bg_log = self.bg_log.clone();
        std::thread::spawn(move || {
            let result = if inject::weixin_pids().is_empty() {
                if let Ok(mut buf) = bg_log.lock() {
                    buf.push_str("[注入] 未发现微信进程，启动微信并注入…\n");
                }
                inject::run_inject(&params)
            } else {
                match inject::main_weixin_pid() {
                    Some(pid) => {
                        if let Ok(mut buf) = bg_log.lock() {
                            buf.push_str(&format!(
                                "[注入] 发现已运行的微信 pid={pid}，原地附加注入（不重启微信）…\n"
                            ));
                        }
                        inject::attach(pid, &params)
                    }
                    None => Err("检测到 Weixin.exe 但找不到主进程".to_string()),
                }
            };
            match result {
                Ok(r) => {
                    if let Ok(mut guard) = wxhook_status.lock() {
                        guard.reachable = true;
                        guard.pid = Some(r.pid);
                        guard.module_base = r.module_base;
                    }
                    if let Ok(mut buf) = bg_log.lock() {
                        buf.push_str(&r.log);
                        if !r.log.ends_with('\n') {
                            buf.push('\n');
                        }
                    }
                }
                Err(error) => {
                    if let Ok(mut buf) = bg_log.lock() {
                        buf.push_str(&format!("[注入失败] {error}\n"));
                    }
                }
            }
            injecting.store(false, Ordering::Relaxed);
        });
        Ok(())
    }

    /// 卸载 Hook（不结束微信）
    fn kill_weixin(&mut self) -> Result<(), String> {
        let state = self
            .wxhook_status
            .lock()
            .ok()
            .and_then(|guard| guard.pid.map(|pid| (pid, guard.module_base)));
        let Some((pid, module_base)) = state else {
            self.log_line("[注入] 未注入，无需卸载".to_string());
            return Ok(());
        };
        if module_base == 0 {
            self.log_line("[注入] 未找到 Hook 模块，跳过卸载（微信保持运行）".to_string());
            return Ok(());
        }
        match inject::detach(pid, module_base) {
            Ok(()) => {
                self.log_line("[注入] Hook 已卸载（微信保持运行）".to_string());
                if let Ok(mut guard) = self.wxhook_status.lock() {
                    *guard = WxhookStatus::default();
                }
            }
            Err(error) => self.log_line(format!("[注入] 卸载 Hook 失败（微信保持运行）: {error}")),
        }
        Ok(())
    }

    /// 扫描 hooks\ 目录下的 *.dll，检查配套 json
    fn scan_hooks(&mut self) {
        let mut list: Vec<Value> = Vec::new();
        let dir = hooks_dir();
        let alt = patches_dir();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let mut names: Vec<String> = entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.path()
                        .extension()
                        .map(|x| x.eq_ignore_ascii_case("dll"))
                        .unwrap_or(false)
                })
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect();
            names.sort();
            for name in names {
                // 配套 json 查找：同目录 → patches 目录
                let same_dir_cfg = dir.join(format!("{name}.json"));
                let alt_cfg = alt.join(format!("{name}.json"));
                let (has_config, config_path) = if same_dir_cfg.exists() {
                    (true, same_dir_cfg.display().to_string())
                } else if alt_cfg.exists() {
                    (true, alt_cfg.display().to_string())
                } else {
                    (false, String::new())
                };
                list.push(json!({
                    "name": name,
                    "path": dir.join(&name).display().to_string(),
                    "has_config": has_config,
                    "config_path": config_path,
                }));
            }
        }
        self.hooks = list;
    }

    fn handle_command(&mut self, command: &str, payload: &Value) -> Option<(String, String)> {
        let result: Result<String, String> = match command {
            "sync" | "get_state" => {
                // 把当前配置端口同步给心跳线程（改端口后自动生效）
                self.probe_port
                    .store(self.config.inject.port as usize, Ordering::Relaxed);
                Ok(String::new())
            }
            "scan_hooks" => {
                // 下拉展开时的静默刷新，不弹提示
                self.scan_hooks();
                Ok(String::new())
            }
            "start_server" => self.start_server().map(|_| "服务已启动".to_string()),
            "stop_server" => self.stop_server().map(|_| "服务已停止".to_string()),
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

                        // 注入参数里会影响 Hook 启动的项（改后必须重启微信才生效）
                        let inject_changed = {
                            let old = &self.config.inject;
                            let new = &config.inject;
                            old.port != new.port
                                || old.dll.trim() != new.dll.trim()
                                || old.weixin_path.trim() != new.weixin_path.trim()
                                || old.decrypt_img != new.decrypt_img
                                || old.auto_login != new.auto_login
                                || old.resend != new.resend
                                || old.http_mode != new.http_mode
                                || old.group_member_event != new.group_member_event
                                || old.revoke_msg_event != new.revoke_msg_event
                                || old.hook_silk != new.hook_silk
                                || old.handle_quoted_msg != new.handle_quoted_msg
                        };
                        let weixin_running = self
                            .wxhook_status
                            .lock()
                            .map(|guard| guard.reachable)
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
                        self.log_line("[服务] 配置已保存");

                        if inject_changed && weixin_running {
                            // 关键提醒：微信在跑时改注入参数不生效，静默保存也要提示
                            Ok("已保存。注入参数改动需「重启并注入」才生效（微信正在运行）"
                                .to_string())
                        } else if silent {
                            Ok("".to_string())
                        } else if restart_needed {
                            Ok("已保存。端口/监听地址改动需重启服务才生效".to_string())
                        } else {
                            Ok("配置已保存".to_string())
                        }
                    }
                    Err(error) => Err(format!("配置格式无效: {error}")),
                }
            }
            "inject" => self.inject_wxhook().map(|_| "注入成功".to_string()),
            "unload" => self.kill_weixin().map(|_| "Hook 已卸载".to_string()),
            "listen" | "unlisten" => Ok("".to_string()),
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
                Ok("".to_string())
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
                        .map(|_| "已复制".to_string())
                        .map_err(|error| format!("复制失败：{error}"))
                }
            }
            "clear_log" => {
                // 清空 GUI 本地操作日志 + 服务层事件日志
                self.log.clear();
                Ok("日志已清空".to_string())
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
        // 运行日志 = GUI 操作日志 + 后台注入/授权日志 + 回调事件日志
        let bg = self
            .bg_log
            .lock()
            .map(|mut buf| std::mem::take(&mut *buf))
            .unwrap_or_default();
        if !bg.is_empty() {
            self.log_line(bg.trim_end_matches('\n'));
        }
        if let Some(service) = &self.service {
            for line in service.take_events() {
                self.log_line(line);
            }
        }
        let log_text = self.log.clone();
        // 取出后台线程完成的回调测试结果（取完即清空）
        let test_results: Vec<Value> = self
            .test_results
            .lock()
            .map(|mut queue| queue.drain(..).collect())
            .unwrap_or_default();
        let wxhook = self
            .wxhook_status
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        let injecting = self.injecting.load(Ordering::Relaxed);
        if let Some(service) = &self.service {
            let port = if wxhook.reachable {
                self.config.inject.port
            } else {
                0
            };
            service.set_hook_port(port);
            service.set_self_wxid(&wxhook.wxid);
        }
        let value = json!({
            "type": "state",
            "config": self.config,
            "status": self.status,
            "callback_list": callback_list,
            "addr": addr,
            "messages": messages,
            "server_running": self.server.as_ref().map(|s| s.is_running()).unwrap_or(false),
            "log": log_text,
            "notice": notice,
            "test_results": test_results,
            "hooks": self.hooks.clone(),
            "injecting": injecting,
            "wxhook": {
                "reachable": wxhook.reachable,
                "logged_in": wxhook.logged_in,
                "login_status": wxhook.login_status,
                "wxid": wxhook.wxid,
                "pid": wxhook.pid,
            },
        });

        // 状态没变化 → 返回 noop，前端零渲染（避免每 500ms 整页重建）
        // notice / test_results 是一次性事件，出现时不参与去重
        let has_one_shot = value.get("notice").map(|v| !v.is_null()).unwrap_or(false)
            || value
                .get("test_results")
                .and_then(Value::as_array)
                .map(|list| !list.is_empty())
                .unwrap_or(false);
        if !has_one_shot {
            let serialized = value.to_string();
            if serialized == self.last_state_json {
                return json!({"type": "noop"});
            }
            self.last_state_json = serialized;
        }
        value
    }
}

impl Drop for WebApp {
    fn drop(&mut self) {
        if let Ok(guard) = self.wxhook_status.lock() {
            if let Some(pid) = guard.pid {
                if guard.module_base != 0 {
                    let _ = inject::detach(pid, guard.module_base);
                }
            }
        }
        self.service = None;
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

/// 带自定义超时的 POST（心跳用，短超时避免卡 UI）
fn post_json_timeout(url: &str, body: &[u8], timeout_ms: u64) -> Result<String, String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    let (host_header, addr, path) = parse_http_target(url)?;
    let mut stream =
        TcpStream::connect(&addr).map_err(|error| format!("连接 {addr} 失败: {error}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(timeout_ms)));
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\nUser-Agent: wxhook\r\n\r\n",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.write_all(body))
        .map_err(|error| format!("发送失败: {error}"))?;
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let text = String::from_utf8_lossy(&response).to_string();
    text.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| "响应格式无效".to_string())?;
    Ok(match text.find("\r\n\r\n") {
        Some(index) => text[index + 4..].to_string(),
        None => String::new(),
    })
}

/// 向指定 http 地址 POST 一段 JSON，返回 (状态码, 响应体)。
/// 手写最简 HTTP/1.1，避免给 GUI 引入 async 运行时依赖。
fn post_json_raw(url: &str, body: &[u8]) -> Result<(u16, String), String> {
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
         Content-Length: {}\r\nConnection: close\r\nUser-Agent: wxhook\r\n\r\n",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.write_all(body))
        .map_err(|error| format!("发送失败: {error}"))?;

    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let text = String::from_utf8_lossy(&response).to_string();
    let code = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| "响应格式无效".to_string())?;
    let payload = match text.find("\r\n\r\n") {
        Some(index) => text[index + 4..].to_string(),
        None => String::new(),
    };
    Ok((code, payload))
}

/// 向指定 http 地址 POST 一段 JSON，返回响应体字符串。
#[allow(dead_code)]
fn post_json_body(url: &str, body: &[u8]) -> Result<String, String> {
    post_json_raw(url, body).map(|(_, payload)| payload)
}

/// 向指定 http 地址 POST 一段 JSON，返回状态码。
fn post_json(url: &str, body: &[u8]) -> Result<u16, String> {
    post_json_raw(url, body).map(|(code, _)| code)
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
    const ICON_PNG: &[u8] = include_bytes!("../assets/wxhook_icon_256.png");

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

/// 数据根目录（构建目录之外，cargo clean 不会清掉）。
///
/// 查找顺序：
///   1. `WXHOOK_HOME` 环境变量（最高优先级，可指到任意位置）
///   2. 当前目录 `data\`（存在则用）
///   3. exe 同级 `data\`（存在则用）
///   4. exe 同级
pub(crate) fn data_root() -> PathBuf {
    if let Some(home) = std::env::var_os("WXHOOK_HOME") {
        return PathBuf::from(home);
    }
    if let Ok(cwd) = std::env::current_dir() {
        let data = cwd.join("data");
        if data.is_dir() {
            return data;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let data = dir.join("data");
            if data.exists() {
                return data;
            }
            return dir.to_path_buf();
        }
    }
    PathBuf::from(".")
}

/// hooks 目录（dll + 配套 json 同放这里）
fn hooks_dir() -> PathBuf {
    data_root().join("hooks")
}

/// patches 目录（备选补丁配置位置）
fn patches_dir() -> PathBuf {
    data_root().join("patches")
}

fn default_config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("WXHOOK_CONFIG") {
        return PathBuf::from(path);
    }
    data_root().join(CONFIG_FILE)
}

/// 安装 panic 兜底：任何线程 panic 都把信息与回溯追加到数据目录 crash.log。
///
/// GUI 是无控制台的 windows 子系统，panic 默认信息无处可去；一旦 panic 发生在
/// WebView2 IPC 等跨 FFI 回调里还会被升级为 non-unwinding panic 直接 __fastfail，
/// 进程瞬间消失、现场全无。落盘一份能定位问题。
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_default();
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<非字符串 panic>".to_string()
        };
        let backtrace = std::backtrace::Backtrace::force_capture();
        let line = format!(
            "[{}] panic @ {location}\n消息: {payload}\n回溯:\n{backtrace}\n---------------\n",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        );
        let path = data_root().join("crash.log");
        use std::io::Write as _;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = file.write_all(line.as_bytes());
        }
        // 让 backtrace 输出不受 RUST_BACKTRACE 环境变量缺失影响
        if std::env::var_os("RUST_BACKTRACE").is_none() {
            eprintln!("{line}");
        }
    }));
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    install_panic_hook();
    let event_loop = EventLoop::new();
    let mut builder = WindowBuilder::new()
        .with_title("wxhook")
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
        .replace("__VUE_JS__", include_str!("ui/vue.min.js"))
        .replace("__INITIAL_STATE__", &initial_json);

    let app_for_ipc = app.clone();
    let slot_for_ipc = slot.clone();
    // WebView2 用户数据放到数据目录，避免在 exe 旁生成 <exe名>.exe.WebView2
    let webview_data = data_root().join("webview2");
    let _ = std::fs::create_dir_all(&webview_data);
    let web_context = wry::WebContext::new(Some(webview_data));
    let mut web_context = web_context;
    let webview = WebViewBuilder::new_with_web_context(&mut web_context)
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
