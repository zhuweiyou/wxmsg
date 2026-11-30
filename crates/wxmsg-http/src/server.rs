//! HTTP 路由、全局状态与 wxmsg 调用封装。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::callback::CallbackQueue;

/// 请求体上限：8MB。
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
/// HTTP 并发请求上限。
pub const MAX_CONNECTIONS: usize = 64;
/// GUI 最近消息缓冲上限。
const RECENT_MESSAGES_CAPACITY: usize = 1000;
/// 运行时事件日志环形缓冲上限。
const EVENT_LOG_CAPACITY: usize = 800;

/// 运行时事件日志（环形缓冲），记录服务/回调/收发事件，供 GUI「运行日志」展示。
pub(crate) type EventLog = Arc<Mutex<VecDeque<String>>>;

/// 创建空的事件日志。
pub(crate) fn new_event_log() -> EventLog {
    Arc::new(Mutex::new(VecDeque::new()))
}

/// 追加一条运行时事件，时间戳为本地 HH:MM:SS（固定 UTC+8，中国无夏令时）。
pub(crate) fn record_event(log: &EventLog, kind: &str, text: impl AsRef<str>) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
        + 8 * 3600;
    let line = format!(
        "{:02}:{:02}:{:02} [{}] {}",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60,
        kind,
        text.as_ref()
    );
    if let Ok(mut queue) = log.lock() {
        if queue.len() >= EVENT_LOG_CAPACITY {
            queue.pop_front();
        }
        queue.push_back(line);
    }
}

/// 消息类型标签（wxmsg 标准 msg_type），用于日志显示。
fn kind_label(msg_type: i32) -> &'static str {
    match msg_type {
        1 => "文本",
        3 => "图片",
        34 => "语音",
        43 => "视频",
        42 => "名片",
        47 => "表情",
        49 => "链接/文件",
        _ => "其它",
    }
}

/// 截断过长文本，避免日志被巨长内容刷屏。
fn clip(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= max {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max).collect();
    out.push('…');
    out
}

/// 服务全局状态。
pub(crate) struct AppState {
    started: Instant,
    injected: AtomicBool,
    listener_id: Arc<AtomicU64>,
    next_seq: Arc<AtomicU64>,
    token: Arc<std::sync::RwLock<Option<String>>>,
    /// 回调队列与地址支持运行时热更新（改配置后无需重启服务）。
    callbacks: Arc<Mutex<CallbackSet>>,
    /// 运行时事件日志：服务/回调/收发事件，供 GUI「运行日志」展示。
    events: EventLog,
    recent_messages: Arc<Mutex<VecDeque<crate::MessageRecord>>>,
    connection_limit: Arc<tokio::sync::Semaphore>,
    inject_lock: Mutex<()>,
    listen_lock: Mutex<()>,
}

/// 一组「URL → 队列」的配对，整体可替换。
pub(crate) struct CallbackSet {
    entries: Vec<(String, Arc<CallbackQueue>)>,
}

/// 带 HTTP 状态码的业务错误。
pub(crate) struct ApiError {
    pub status: u16,
    pub message: String,
}

impl ApiError {
    fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: 409,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: 500,
            message: message.into(),
        }
    }
}

impl AppState {
    pub(crate) fn new(token: Option<String>, callback_urls: Vec<String>) -> Self {
        let events = new_event_log();
        let entries = callback_urls
            .iter()
            .cloned()
            .map(|url| {
                let queue = crate::callback::start_worker(url.clone(), events.clone());
                (url, queue)
            })
            .collect();
        Self {
            started: Instant::now(),
            injected: AtomicBool::new(false),
            listener_id: Arc::new(AtomicU64::new(0)),
            next_seq: Arc::new(AtomicU64::new(1)),
            token: Arc::new(std::sync::RwLock::new(token)),
            callbacks: Arc::new(Mutex::new(CallbackSet { entries })),
            events,
            recent_messages: Arc::new(Mutex::new(VecDeque::new())),
            connection_limit: Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS)),
            inject_lock: Mutex::new(()),
            listen_lock: Mutex::new(()),
        }
    }

    /// 追加一条运行时事件到共享日志。
    pub(crate) fn record(&self, kind: &str, text: impl AsRef<str>) {
        record_event(&self.events, kind, text);
    }

    /// 取当前事件日志快照（全量副本）。
    pub(crate) fn events_snapshot(&self) -> Vec<String> {
        self.events
            .lock()
            .map(|queue| queue.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// 运行时热更新回调地址列表（改配置后无需重启服务）。
    ///
    /// 未变化的地址沿用原队列（不清空其缓冲），新增的建新队列，移除的关闭旧队列。
    pub(crate) fn update_callback_urls(&self, urls: Vec<String>) -> Result<(), String> {
        for url in &urls {
            crate::callback::validate_http_url(url)?;
        }

        let mut guard = match self.callbacks.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let old = std::mem::replace(&mut guard.entries, Vec::new());
        let mut reused: Vec<(String, Arc<CallbackQueue>)> = Vec::new();
        let mut new_entries: Vec<(String, Arc<CallbackQueue>)> = Vec::new();

        let summary = urls.join(", ");
        for url in urls {
            if let Some(pos) = old.iter().position(|(u, _)| u == &url) {
                let queue = old[pos].1.clone();
                reused.push((url.clone(), queue.clone()));
                new_entries.push((url, queue));
            } else {
                let queue = crate::callback::start_worker(url.clone(), self.events.clone());
                new_entries.push((url, queue));
            }
        }

        // 关闭被移除的队列
        for (url, queue) in old {
            if !reused.iter().any(|(u, _)| u == &url) {
                queue.shutdown();
            }
        }
        let count = new_entries.len();
        guard.entries = new_entries;
        drop(guard);
        if count == 0 {
            record_event(&self.events, "回调", "回调地址已清空");
        } else {
            record_event(
                &self.events,
                "回调",
                format!("回调地址 {count} 个: {summary}"),
            );
        }
        Ok(())
    }

    /// 仅注入 Hook，不注册消息订阅。重复注入返回 409。
    pub(crate) fn inject(&self) -> Result<(), ApiError> {
        let _guard = self
            .inject_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.is_injected() {
            return Err(ApiError::conflict("已经注入；请先调用 /unload"));
        }

        match wxmsg::inject() {
            Ok(()) => {
                self.injected.store(true, Ordering::SeqCst);
                // 新会话没有监听；顺手清掉旧会话可能遗留的 listener id。
                self.listener_id.store(0, Ordering::SeqCst);
                Ok(())
            }
            Err(error) if error.contains("已经注入") => Err(ApiError::conflict(error)),
            Err(error) => Err(ApiError::internal(error)),
        }
    }

    /// 注入后注册消息订阅并启动唯一的消息消费线程。
    pub(crate) fn inject_and_listen(&self) -> Result<(), ApiError> {
        self.inject()?;
        if let Err(error) = self.start_listen() {
            let _ = self.unload();
            return Err(error);
        }
        Ok(())
    }

    /// 注册消息订阅；未注入或重复监听返回 409。
    pub(crate) fn start_listen(&self) -> Result<(), ApiError> {
        let _guard = self
            .listen_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.is_injected() {
            return Err(ApiError::conflict("尚未注入；请先调用 /inject"));
        }
        if self.listener_id.load(Ordering::SeqCst) != 0 {
            return Err(ApiError::conflict("已经在监听"));
        }

        match wxmsg::on_msg() {
            Ok(subscription) => {
                let id = subscription.id();
                self.start_message_pump(subscription);
                self.listener_id.store(id, Ordering::SeqCst);
                Ok(())
            }
            Err(error) => Err(ApiError::internal(format!("注册消息监听失败: {error}"))),
        }
    }

    /// 取消消息订阅；未监听返回 409。
    pub(crate) fn stop_listen(&self) -> Result<(), ApiError> {
        let _guard = self
            .listen_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let id = self.listener_id.swap(0, Ordering::SeqCst);
        if id == 0 {
            return Err(ApiError::conflict("尚未监听"));
        }
        wxmsg::off_msg(id);
        Ok(())
    }

    /// 唯一的消息消费线程：只做回调队列投递，不做网络 I/O。
    fn start_message_pump(&self, subscription: wxmsg::Subscription) {
        let callbacks = self.callbacks.clone();
        let events = self.events.clone();
        let recent_messages = self.recent_messages.clone();
        let next_seq = self.next_seq.clone();
        let listener_id = self.listener_id.clone();
        std::thread::spawn(move || {
            while let Ok(message) = subscription.recv() {
                let payload = crate::MessageRecord {
                    seq: next_seq.fetch_add(1, Ordering::SeqCst),
                    msg_type: message.msg_type,
                    timestamp: message.timestamp,
                    msg_id: message.msg_id,
                    from: message.from,
                    content: message.content,
                };
                // 记录「收到」事件：类型 + 来源 + 内容摘要
                record_event(
                    &events,
                    "收到",
                    format!(
                        "{} #{} 来自 {}: {}",
                        kind_label(payload.msg_type),
                        payload.seq,
                        clip(&payload.from, 32),
                        clip(&payload.content, 60)
                    ),
                );
                if let Ok(mut recent) = recent_messages.lock() {
                    if recent.len() >= RECENT_MESSAGES_CAPACITY {
                        recent.pop_front();
                    }
                    recent.push_back(payload.clone());
                }
                let Ok(body) = serde_json::to_vec(&payload) else {
                    eprintln!("[wxmsg-http] 回调消息序列化失败");
                    continue;
                };
                // 每轮重新读队列列表，热更新后立即生效
                if let Ok(guard) = callbacks.lock() {
                    for (_, callback) in &guard.entries {
                        callback.push(body.clone());
                    }
                }
            }
            listener_id.store(0, Ordering::SeqCst);
        });
    }

    /// 卸载 Hook；未注入时返回 409。
    pub(crate) fn unload(&self) -> Result<(), ApiError> {
        let _guard = self
            .inject_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.injected.load(Ordering::SeqCst) {
            return Err(ApiError::conflict("尚未注入；请先调用 /inject"));
        }
        // 底层管道已经断开时，清理本地状态即可，不返回 500 卡死服务。
        if !wxmsg::is_connected() {
            self.injected.store(false, Ordering::SeqCst);
            self.listener_id.store(0, Ordering::SeqCst);
            return Ok(());
        }

        match wxmsg::unload() {
            Ok(()) => {
                self.injected.store(false, Ordering::SeqCst);
                self.listener_id.store(0, Ordering::SeqCst);
                Ok(())
            }
            Err(error) if error.contains("尚未注入") => {
                self.injected.store(false, Ordering::SeqCst);
                self.listener_id.store(0, Ordering::SeqCst);
                Err(ApiError::conflict(error))
            }
            Err(error) => {
                if !wxmsg::is_connected() {
                    self.injected.store(false, Ordering::SeqCst);
                    self.listener_id.store(0, Ordering::SeqCst);
                }
                Err(ApiError::internal(error))
            }
        }
    }

    pub(crate) fn is_injected(&self) -> bool {
        self.injected.load(Ordering::SeqCst) && wxmsg::is_connected()
    }

    pub(crate) fn is_listening(&self) -> bool {
        self.is_injected() && self.listener_id.load(Ordering::SeqCst) != 0
    }

    pub(crate) fn queued(&self) -> usize {
        let guard = match self.callbacks.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.entries.iter().map(|(_, queue)| queue.len()).sum()
    }

    pub(crate) fn callback_count(&self) -> usize {
        let guard = match self.callbacks.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.entries.len()
    }

    /// 当前启用的回调地址列表，供 GUI 展示。
    pub(crate) fn callback_urls(&self) -> Vec<String> {
        let guard = match self.callbacks.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.entries.iter().map(|(url, _)| url.clone()).collect()
    }

    /// 运行时热更新 token（改配置后立即生效，无需重启服务）。
    pub(crate) fn update_token(&self, token: Option<String>) {
        let enabled = token.is_some();
        let mut guard = match self.token.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = token;
        drop(guard);
        if enabled {
            record_event(&self.events, "鉴权", "token 已更新（已启用鉴权）");
        } else {
            record_event(&self.events, "鉴权", "token 已清除（无鉴权）");
        }
    }

    pub(crate) fn recent_messages(&self, limit: usize) -> Vec<crate::MessageRecord> {
        let recent = match self.recent_messages.lock() {
            Ok(recent) => recent,
            Err(poisoned) => poisoned.into_inner(),
        };
        let skip = recent.len().saturating_sub(limit);
        recent.iter().skip(skip).cloned().collect()
    }

    fn uptime_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        if let Ok(guard) = self.callbacks.lock() {
            for (_, queue) in &guard.entries {
                queue.shutdown();
            }
        }
    }
}

/// 构造 axum 路由。
pub(crate) fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/inject", post(inject))
        .route("/unload", post(unload))
        .route("/send_text", post(send_text))
        .route("/send_image", post(send_image))
        .route("/send_video", post(send_video))
        .route("/listen", post(listen))
        .route("/unlisten", post(unlisten))
        .fallback(fallback)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

/// CORS、鉴权和并发限制中间件。
async fn guard(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
    let mut response = if request.method() == Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else if !is_authorized(&state, &request) {
        error_response(401, "未授权：缺少或无效的 token")
    } else if content_length_too_large(&request) {
        error_response(413, format!("请求体超过 {} 字节限制", MAX_BODY_BYTES))
    } else {
        match state.connection_limit.clone().try_acquire_owned() {
            Ok(_permit) => next.run(request).await,
            Err(_) => error_response(503, "服务繁忙：并发请求数已达 64 上限"),
        }
    };
    apply_common_headers(&mut response);
    response
}

fn apply_common_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization"),
    );
    headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
}

fn is_authorized(state: &AppState, request: &Request) -> bool {
    let guard = match state.token.read() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let Some(expected) = guard.as_deref() else {
        return true;
    };
    if let Some(value) = request.headers().get(header::AUTHORIZATION) {
        if let Ok(value) = value.to_str() {
            if let Some((scheme, credentials)) = value.split_once(' ') {
                if scheme.eq_ignore_ascii_case("bearer") && credentials.trim() == expected {
                    return true;
                }
            }
        }
    }
    query_token(request.uri()).as_deref() == Some(expected)
}

fn query_token(uri: &Uri) -> Option<String> {
    let query = uri.query()?;
    form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == "token")
        .map(|(_, value)| value.into_owned())
}

fn content_length_too_large(request: &Request) -> bool {
    request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|length| length > MAX_BODY_BYTES)
}

async fn health(State(state): State<Arc<AppState>>) -> Response {
    ok_response(json!({
        "service": "wxmsg-http",
        "version": env!("CARGO_PKG_VERSION"),
        "injected": state.is_injected(),
        "listener": state.is_listening(),
        "queued": state.queued(),
        "callbacks": state.callback_count(),
        "uptime_secs": state.uptime_secs(),
    }))
}

async fn inject(State(state): State<Arc<AppState>>) -> Response {
    let state = state.clone();
    match tokio::task::spawn_blocking(move || state.inject_and_listen()).await {
        Ok(Ok(())) => ok_response(Value::Null),
        Ok(Err(error)) => error_response(error.status, error.message),
        Err(error) => error_response(500, format!("注入任务失败: {error}")),
    }
}

async fn listen(State(state): State<Arc<AppState>>) -> Response {
    let state = state.clone();
    match tokio::task::spawn_blocking(move || state.start_listen()).await {
        Ok(Ok(())) => ok_response(Value::Null),
        Ok(Err(error)) => error_response(error.status, error.message),
        Err(error) => error_response(500, format!("监听任务失败: {error}")),
    }
}

async fn unlisten(State(state): State<Arc<AppState>>) -> Response {
    let state = state.clone();
    match tokio::task::spawn_blocking(move || state.stop_listen()).await {
        Ok(Ok(())) => ok_response(Value::Null),
        Ok(Err(error)) => error_response(error.status, error.message),
        Err(error) => error_response(500, format!("取消监听任务失败: {error}")),
    }
}

async fn unload(State(state): State<Arc<AppState>>) -> Response {
    let state = state.clone();
    match tokio::task::spawn_blocking(move || state.unload()).await {
        Ok(Ok(())) => ok_response(Value::Null),
        Ok(Err(error)) => error_response(error.status, error.message),
        Err(error) => error_response(500, format!("卸载任务失败: {error}")),
    }
}

fn ok_response(data: Value) -> Response {
    Json(json!({"ok": true, "data": data})).into_response()
}

fn error_response(status: u16, message: impl Into<String>) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(json!({"ok": false, "error": message.into()}))).into_response()
}

fn parse_json<T: DeserializeOwned>(payload: Result<Json<T>, JsonRejection>) -> Result<T, Response> {
    match payload {
        Ok(Json(value)) => Ok(value),
        Err(rejection) => {
            let status = rejection.status().as_u16();
            Err(error_response(
                status,
                format!("请求 JSON 无效: {rejection}"),
            ))
        }
    }
}

fn require_non_empty(value: &str, name: &str) -> Result<(), Response> {
    if value.trim().is_empty() {
        Err(error_response(400, format!("{name} 不能为空")))
    } else {
        Ok(())
    }
}

fn wxmsg_error(error: String) -> Response {
    if error.contains("尚未注入") || error.contains("已经注入") {
        error_response(409, error)
    } else if error.contains("不存在")
        || error.contains("不能为空")
        || error.contains("过长")
        || error.contains("路径")
        || error.contains("wxid")
    {
        error_response(400, error)
    } else {
        error_response(500, error)
    }
}

fn finish_ticket(ticket: wxmsg::SendTicket, wait: bool) -> Response {
    let id = ticket.id();
    if !wait {
        return ok_response(json!({"id": id}));
    }
    match ticket.wait() {
        Ok(status0) => ok_response(json!({"id": id, "status0": status0})),
        Err(error) => error_response(500, error),
    }
}

fn spawn_error(error: tokio::task::JoinError) -> Response {
    error_response(500, format!("发送任务失败: {error}"))
}

#[derive(Debug, Deserialize)]
struct SendTextBody {
    wxid: String,
    content: String,
    #[serde(default = "default_wait")]
    wait: bool,
}

async fn send_text(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<SendTextBody>, JsonRejection>,
) -> Response {
    let body = match parse_json(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if let Err(response) = require_non_empty(&body.wxid, "wxid") {
        return response;
    }
    record_event(
        &state.events,
        "发送",
        format!(
            "文本 → {}: {}",
            clip(&body.wxid, 32),
            clip(&body.content, 60)
        ),
    );
    match tokio::task::spawn_blocking(move || match wxmsg::send_text(&body.wxid, &body.content) {
        Ok(ticket) => finish_ticket(ticket, body.wait),
        Err(error) => wxmsg_error(error),
    })
    .await
    {
        Ok(response) => response,
        Err(error) => spawn_error(error),
    }
}

#[derive(Debug, Deserialize)]
struct SendFileBody {
    wxid: String,
    path: String,
    #[serde(default = "default_wait")]
    wait: bool,
}

async fn send_image(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<SendFileBody>, JsonRejection>,
) -> Response {
    let body = match parse_json(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if let Err(response) = require_non_empty(&body.wxid, "wxid") {
        return response;
    }
    if let Err(response) = require_non_empty(&body.path, "path") {
        return response;
    }
    record_event(
        &state.events,
        "发送",
        format!("图片 → {}: {}", clip(&body.wxid, 32), clip(&body.path, 60)),
    );
    match tokio::task::spawn_blocking(move || match wxmsg::send_image(&body.wxid, &body.path) {
        Ok(ticket) => finish_ticket(ticket, body.wait),
        Err(error) => wxmsg_error(error),
    })
    .await
    {
        Ok(response) => response,
        Err(error) => spawn_error(error),
    }
}

async fn send_video(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<SendFileBody>, JsonRejection>,
) -> Response {
    let body = match parse_json(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if let Err(response) = require_non_empty(&body.wxid, "wxid") {
        return response;
    }
    if let Err(response) = require_non_empty(&body.path, "path") {
        return response;
    }
    record_event(
        &state.events,
        "发送",
        format!("视频 → {}: {}", clip(&body.wxid, 32), clip(&body.path, 60)),
    );
    match tokio::task::spawn_blocking(move || match wxmsg::send_video(&body.wxid, &body.path) {
        Ok(ticket) => finish_ticket(ticket, body.wait),
        Err(error) => wxmsg_error(error),
    })
    .await
    {
        Ok(response) => response,
        Err(error) => spawn_error(error),
    }
}

fn default_wait() -> bool {
    true
}

async fn fallback(request: Request) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    error_response(404, format!("路由不存在: {method} {uri}"))
}

async fn method_not_allowed(request: Request) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    error_response(405, format!("方法不允许: {method} {uri}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    fn test_app(token: Option<&str>) -> Router {
        build_router(Arc::new(AppState::new(
            token.map(str::to_string),
            Vec::new(),
        )))
    }

    async fn body_json(response: Response) -> Value {
        let bytes = to_bytes(response.into_body(), MAX_BODY_BYTES)
            .await
            .expect("响应体应可读取");
        serde_json::from_slice(&bytes).expect("响应应是 JSON")
    }

    #[tokio::test]
    async fn health_returns_service_info() {
        let response = test_app(None)
            .oneshot(
                HttpRequest::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求应成功");
        assert_eq!(response.status(), StatusCode::OK);
        let value = body_json(response).await;
        assert_eq!(value["ok"], true);
        assert_eq!(value["data"]["service"], "wxmsg-http");
        assert_eq!(value["data"]["injected"], false);
        assert_eq!(value["data"]["listener"], false);
        assert_eq!(value["data"]["queued"], 0);
        assert_eq!(value["data"]["callbacks"], 0);
    }

    #[tokio::test]
    async fn unknown_route_returns_404_json() {
        let response = test_app(None)
            .oneshot(
                HttpRequest::builder()
                    .uri("/nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求应成功");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let value = body_json(response).await;
        assert_eq!(value["ok"], false);
    }

    #[tokio::test]
    async fn wrong_method_returns_405_json() {
        let response = test_app(None)
            .oneshot(
                HttpRequest::builder()
                    .method(Method::PUT)
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求应成功");
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        let value = body_json(response).await;
        assert_eq!(value["ok"], false);
    }

    #[tokio::test]
    async fn oversized_content_length_returns_413_json() {
        let response = test_app(None)
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/send_text")
                    .header(header::CONTENT_LENGTH, (MAX_BODY_BYTES + 1).to_string())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求应成功");
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let value = body_json(response).await;
        assert_eq!(value["ok"], false);
    }

    #[tokio::test]
    async fn options_is_cors_preflight_without_token() {
        let response = test_app(Some("secret"))
            .oneshot(
                HttpRequest::builder()
                    .method(Method::OPTIONS)
                    .uri("/send_text")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求应成功");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&HeaderValue::from_static("*"))
        );
    }

    #[tokio::test]
    async fn token_can_come_from_header_or_query() {
        let app = test_app(Some("secret"));
        let no_auth = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求应成功");
        assert_eq!(no_auth.status(), StatusCode::UNAUTHORIZED);

        let with_header = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/health")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求应成功");
        assert_eq!(with_header.status(), StatusCode::OK);

        let with_query = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/health?token=secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求应成功");
        assert_eq!(with_query.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn send_text_wait_defaults_to_true() {
        let body: SendTextBody = serde_json::from_str(r#"{"wxid":"filehelper","content":"hello"}"#)
            .expect("JSON 应解析成功");
        assert!(body.wait);
        let body: SendTextBody =
            serde_json::from_str(r#"{"wxid":"filehelper","content":"hello","wait":false}"#)
                .expect("JSON 应解析成功");
        assert!(!body.wait);
    }

    #[test]
    fn message_payload_shape_matches_callback_api() {
        let message = crate::MessageRecord {
            seq: 1,
            msg_type: 1,
            timestamp: 0,
            msg_id: 0,
            from: "wxid_x".to_string(),
            content: "hello".to_string(),
        };
        let value = serde_json::to_value(message).expect("应能序列化");
        assert_eq!(
            value,
            json!({
                "seq": 1,
                "msg_type": 1,
                "timestamp": 0,
                "msg_id": 0,
                "from": "wxid_x",
                "content": "hello"
            })
        );
    }

    #[test]
    fn update_callback_urls_hot_swaps_entries() {
        let state = AppState::new(
            None,
            vec![
                "http://127.0.0.1:1/a".to_string(),
                "http://127.0.0.1:1/b".to_string(),
            ],
        );
        assert_eq!(state.callback_count(), 2);
        assert_eq!(state.callback_urls().len(), 2);

        // 换成 1 个新地址
        state
            .update_callback_urls(vec!["http://127.0.0.1:1/c".to_string()])
            .expect("合法回调地址应更新成功");
        assert_eq!(state.callback_count(), 1, "热更新后数量应为 1");
        assert_eq!(
            state.callback_urls(),
            vec!["http://127.0.0.1:1/c".to_string()]
        );

        // 增加到 3 个
        state
            .update_callback_urls(vec![
                "http://127.0.0.1:1/c".to_string(),
                "http://127.0.0.1:1/d".to_string(),
                "http://127.0.0.1:1/e".to_string(),
            ])
            .expect("合法回调地址应更新成功");
        assert_eq!(state.callback_count(), 3, "热更新后数量应为 3");
    }

    #[test]
    fn update_callback_urls_rejects_invalid_url_without_changing_entries() {
        let state = AppState::new(None, vec!["http://127.0.0.1:1/a".to_string()]);
        let result = state.update_callback_urls(vec!["https://127.0.0.1/b".to_string()]);
        assert!(result.is_err(), "https 回调地址应被拒绝");
        assert_eq!(
            state.callback_urls(),
            vec!["http://127.0.0.1:1/a".to_string()],
            "失败时不应替换已有回调"
        );
    }

    #[test]
    fn update_token_hot_swaps_without_restart() {
        let state = AppState::new(Some("old".to_string()), Vec::new());
        assert_eq!(state.token.read().unwrap().as_deref(), Some("old"));
        state.update_token(Some("new".to_string()));
        assert_eq!(state.token.read().unwrap().as_deref(), Some("new"));
        state.update_token(None);
        assert!(state.token.read().unwrap().is_none());
    }
}
