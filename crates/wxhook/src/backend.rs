//! GUI 平台后端：极简自包含 HTTP 服务。
//!
//! 职责：
//!   1. 起一个 std TcpListener HTTP 服务：
//!      - `POST /wxhook/callback`  接收 wxhook 回调（recvMsg / loginSuccess 等）
//!      - `GET  /health`         服务健康
//!   2. 收到的消息写入最近 1000 条内存消息表，供 GUI 展示
//!   3. 把消息转发到用户配置的回调地址（fire-and-forget）
//!
//! 全部用 std 实现，不引入 axum / tokio 运行时。

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};

/// 最近消息记录（GUI 展示用，字段对齐 wxhook recvMsg 文档）
#[derive(Clone, Debug, Serialize)]
pub struct MessageRecord {
    pub seq: u64,
    /// 消息类型（1文本/3图片/34语音/42名片/43视频/47表情/48位置/49链接/2001红包/2002小程序/2003群邀请/10000系统）
    pub msg_type: i32,
    /// 收到消息的 13 位毫秒时间戳
    pub timestamp: u64,
    pub msg_id: u64,
    /// 会话显示名（群聊=群名，私聊=昵称）
    pub from: String,
    /// 原始会话 id（群 wxid / 好友 wxid）
    pub from_wxid: String,
    /// 来源类型：1私聊 2群聊
    pub from_type: i32,
    /// 消息来源：0别人发送 1自己发送
    pub msg_source: i32,
    /// 事件归类：收到群聊消息 / 收到私聊消息 / 自己发出消息
    pub event_label: String,
    pub content: String,
    /// 群内发言人（群聊时有值）
    pub sender: String,
    /// 被引用消息内容（开启 handleQuotedMsg 时才有）
    pub quoted_content: String,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct ServiceStatus {
    pub injected: bool,
    pub callbacks: usize,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub callback_urls: Vec<String>,
}

/// 共享状态
struct Shared {
    messages: Mutex<VecDeque<MessageRecord>>,
    callbacks: Mutex<Vec<String>>,
    token: Mutex<Option<String>>,
    seq: AtomicUsize,
    running: AtomicBool,
    /// 回调事件日志（GUI「运行日志」展示）
    events: Mutex<VecDeque<String>>,
    /// Hook 的 HTTP 端口（0=未注入）
    hook_port: AtomicUsize,
    /// 当前登录的 wxid（XML 卡片 fromusername 用）
    self_wxid: Mutex<String>,
}

/// 解码字符串里的 \uXXXX 转义（含代理对），并处理二次转义
fn decode_escapes(input: &str) -> String {
    if !input.contains("\\u") && !input.contains("\\\\u") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        // 匹配 \uXXXX（允许前面多一层反斜杠：\\uXXXX）
        let (esc_len, hex_start) = if chars[i] == '\\' {
            if i + 1 < chars.len() && chars[i + 1] == 'u' {
                (2, i + 2)
            } else if i + 2 < chars.len() && chars[i + 1] == '\\' && chars[i + 2] == 'u' {
                (3, i + 3)
            } else {
                (0, 0)
            }
        } else {
            (0, 0)
        };

        if esc_len > 0 && hex_start + 4 <= chars.len() {
            let hex: String = chars[hex_start..hex_start + 4].iter().collect();
            if let Ok(code) = u32::from_str_radix(&hex, 16) {
                // 代理对：高代理 D800-DBFF + 低代理 DC00-DFFF
                if (0xD800..=0xDBFF).contains(&code) {
                    let next_start = hex_start + 4;
                    let low = if next_start + 5 < chars.len()
                        && chars[next_start] == '\\'
                        && chars[next_start + 1] == 'u'
                    {
                        let hex2: String = chars[next_start + 2..next_start + 6].iter().collect();
                        u32::from_str_radix(&hex2, 16).ok()
                    } else {
                        None
                    };
                    if let Some(low_code) = low {
                        if (0xDC00..=0xDFFF).contains(&low_code) {
                            let combined = 0x10000 + ((code - 0xD800) << 10) + (low_code - 0xDC00);
                            if let Some(ch) = char::from_u32(combined) {
                                out.push(ch);
                                i = next_start + 6;
                                continue;
                            }
                        }
                    }
                } else if let Some(ch) = char::from_u32(code) {
                    out.push(ch);
                    i = hex_start + 4;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// 回调事件中文名（对齐官方文档）
fn callback_event_label(kind: &str) -> &'static str {
    match kind {
        "injectSuccess" => "注入成功",
        "loginSuccess" => "登录成功",
        "recvMsg" => "收到消息",
        "transPay" => "转账事件",
        "revokeMsg" => "撤回事件",
        "friendReq" => "好友请求",
        "authExpire" => "授权到期",
        "qrPay" => "二维码收款",
        "groupMemberChanges" => "群成员变动",
        "recvPat" => "收到拍一拍",
        _ => "未知事件",
    }
}

/// 把回调事件渲染成一行可读日志（每种事件取自己关心的字段）
fn render_event_log(kind: &str, data: &Value) -> String {
    fn s(v: Option<&Value>) -> String {
        match v {
            Some(Value::String(s)) => decode_escapes(s),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            _ => String::new(),
        }
    }
    fn n(v: Option<&Value>) -> u64 {
        match v {
            Some(Value::Number(x)) => x.as_u64().unwrap_or(0),
            Some(Value::String(x)) => x.parse::<u64>().unwrap_or(0),
            _ => 0,
        }
    }
    // 内容压成单行并截断
    fn clip(text: &str, max: usize) -> String {
        let flat: String = text
            .chars()
            .map(|c| {
                if c == '\n' || c == '\r' || c == '\t' {
                    ' '
                } else {
                    c
                }
            })
            .collect();
        let flat = flat.trim();
        let shown: String = flat.chars().take(max).collect();
        if flat.chars().count() > max {
            format!("{shown}…")
        } else {
            shown
        }
    }
    match kind {
        "injectSuccess" => {
            let ver = s(data.get("version"));
            let pid = n(data.get("pid"));
            let port = n(data.get("port"));
            let mut parts = Vec::new();
            if !ver.is_empty() {
                parts.push(format!("微信 {ver}"));
            }
            if pid > 0 {
                parts.push(format!("pid={pid}"));
            }
            if port > 0 {
                parts.push(format!("port={port}"));
            }
            if parts.is_empty() {
                "注入成功".to_string()
            } else {
                format!("注入成功｜{}", parts.join(" "))
            }
        }
        "loginSuccess" => {
            let wxid = s(data.get("wxid"));
            let nick = s(data.get("nickName").or_else(|| data.get("nickname")));
            match (nick.is_empty(), wxid.is_empty()) {
                (false, false) => format!("登录成功｜{nick}（{wxid}）"),
                (false, true) => format!("登录成功｜{nick}"),
                (true, false) => format!("登录成功｜{wxid}"),
                _ => "登录成功".to_string(),
            }
        }
        "transPay" => {
            // msgSource: 1收到转账 2对方接收 3发出转账 4自己接收 5对方退还 6自己退还
            let source = n(data.get("msgSource")) as i32;
            let action = match source {
                1 => "收到转账",
                2 => "对方接收",
                3 => "发出转账",
                4 => "自己接收",
                5 => "对方退还",
                6 => "自己退还",
                _ => "转账",
            };
            // money 单位是元（字符串），不是分
            let amount = {
                let raw = s(data.get("money"));
                if raw.is_empty() {
                    String::new()
                } else {
                    format!("{raw}元")
                }
            };
            let peer = s(data.get("fromWxid"));
            let memo = s(data.get("memo"));
            let mut parts = Vec::new();
            if !amount.is_empty() {
                parts.push(amount);
            }
            if !peer.is_empty() {
                parts.push(format!("对方 {peer}"));
            }
            if !memo.is_empty() {
                parts.push(clip(&memo, 20));
            }
            if parts.is_empty() {
                format!("转账事件｜{action}")
            } else {
                format!("转账事件｜{action}｜{}", parts.join("｜"))
            }
        }
        "revokeMsg" => {
            // msgSource: 0别人撤回 1自己撤回
            let source = n(data.get("msgSource")) as i32;
            let action = if source == 1 {
                "自己撤回"
            } else {
                "对方撤回"
            };
            let from_type = n(data.get("fromType")) as i32;
            let from_wxid = s(data.get("fromWxid"));
            let final_wxid = s(data.get("finalFromWxid"));
            let content = s(data.get("msg"));
            let mut parts = Vec::new();
            if !from_wxid.is_empty() {
                parts.push(from_wxid);
            }
            if from_type == 2 && !final_wxid.is_empty() {
                parts.push(final_wxid);
            }
            if !content.is_empty() {
                parts.push(clip(&content, 30));
            }
            if parts.is_empty() {
                format!("撤回事件｜{action}")
            } else {
                format!("撤回事件｜{action}｜{}", parts.join("｜"))
            }
        }
        "friendReq" => {
            // 4.x: wxid/content/scene；3.9.x 还有 nick
            let wxid = s(data.get("wxid"));
            let nick = s(data.get("nick"));
            let content = s(data.get("content"));
            let scene = n(data.get("scene")) as i32;
            let scene_text = match scene {
                1 => "QQ",
                3 => "微信号",
                6 => "单向添加",
                10 | 13 => "通讯录",
                14 => "群聊",
                15 => "手机号",
                17 => "名片",
                30 => "扫一扫",
                _ => "",
            };
            let mut parts = Vec::new();
            if !nick.is_empty() {
                parts.push(format!("{nick}（{wxid}）"));
            } else if !wxid.is_empty() {
                parts.push(wxid);
            }
            if !scene_text.is_empty() {
                parts.push(format!("来源 {scene_text}"));
            }
            if !content.is_empty() {
                parts.push(clip(&content, 30));
            }
            if parts.is_empty() {
                "好友请求".to_string()
            } else {
                format!("好友请求｜{}", parts.join("｜"))
            }
        }
        "authExpire" => {
            let msg = s(data.get("msg").or_else(|| data.get("content")));
            if msg.is_empty() {
                "授权到期".to_string()
            } else {
                format!("授权到期｜{}", clip(&msg, 40))
            }
        }
        "qrPay" => {
            // msgSource: 0已扫码 1已付款 2已取消
            let source = n(data.get("msgSource")) as i32;
            let state = match source {
                0 => "已扫码",
                1 => "已付款",
                2 => "已取消",
                _ => "",
            };
            // money 单位是元
            let raw = s(data.get("money"));
            let amount = if raw.is_empty() {
                String::new()
            } else {
                format!("{raw}元")
            };
            let nick = s(data.get("fromNickName"));
            let peer = s(data.get("fromWxid"));
            let mut parts = Vec::new();
            if !state.is_empty() {
                parts.push(state.to_string());
            }
            if !amount.is_empty() {
                parts.push(amount);
            }
            if !nick.is_empty() {
                parts.push(nick);
            } else if !peer.is_empty() {
                parts.push(peer);
            }
            if parts.is_empty() {
                "二维码收款".to_string()
            } else {
                format!("二维码收款｜{}", parts.join("｜"))
            }
        }
        "groupMemberChanges" => {
            // eventType: 0退群 1进群；finalFromWxid 成员wxid，多个用逗号隔开
            let event_type = n(data.get("eventType")) as i32;
            let action = if event_type == 1 { "进群" } else { "退群" };
            let group = s(data.get("fromWxid"));
            let members = s(data.get("finalFromWxid"));
            let inviter = s(data.get("inviterWxid"));
            let mut parts = Vec::new();
            if !group.is_empty() {
                parts.push(group);
            }
            if !members.is_empty() {
                parts.push(format!("{members} {action}"));
            }
            if event_type == 1 && !inviter.is_empty() {
                parts.push(format!("邀请人 {inviter}"));
            }
            if parts.is_empty() {
                "群成员变动".to_string()
            } else {
                format!("群成员变动｜{}", parts.join("｜"))
            }
        }
        "recvPat" => {
            // 群聊：群id｜拍的人(finalFromWxid) → 被拍的人(pattedWxid)
            // 私聊：拍的人(fromWxid) → 被拍的人(pattedWxid)，finalFromWxid 私聊无效
            let from_type = n(data.get("fromType")) as i32;
            let from_wxid = s(data.get("fromWxid"));
            let final_wxid = s(data.get("finalFromWxid"));
            let patted = s(data.get("pattedWxid"));

            if from_type == 2 {
                let mut parts = Vec::new();
                if !from_wxid.is_empty() {
                    parts.push(from_wxid);
                }
                if !final_wxid.is_empty() || !patted.is_empty() {
                    parts.push(format!("{final_wxid} → {patted}"));
                }
                if parts.is_empty() {
                    "收到拍一拍".to_string()
                } else {
                    format!("收到拍一拍｜{}", parts.join("｜"))
                }
            } else if !from_wxid.is_empty() || !patted.is_empty() {
                format!("收到拍一拍｜{from_wxid} → {patted}")
            } else {
                "收到拍一拍".to_string()
            }
        }
        other => {
            let label = callback_event_label(other);
            label.to_string()
        }
    }
}

/// 消息记录渲染成一行日志
fn render_message_log(record: &MessageRecord) -> String {
    let type_name = match record.msg_type {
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
    };
    // 内容压成单行并截断
    let flat: String = record
        .content
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let flat = flat.trim();
    let shown: String = flat.chars().take(40).collect();
    let ellipsis = if flat.chars().count() > 40 { "…" } else { "" };
    let target = if record.from.is_empty() {
        "—"
    } else {
        record.from.as_str()
    };
    // 方向由 msgSource 决定：1=自己发出
    let arrow = if record.msg_source == 1 { "→" } else { "←" };
    format!(
        "{} {arrow} {target}｜{type_name}：{shown}{ellipsis}",
        record.event_label
    )
}

/// 服务控制句柄
#[derive(Clone)]
pub struct Service {
    shared: Arc<Shared>,
}

impl Service {
    /// 更新 Hook 的 HTTP 端口（0=未注入）
    pub fn set_hook_port(&self, port: u16) {
        self.shared
            .hook_port
            .store(port as usize, Ordering::Relaxed);
    }

    /// 更新当前登录 wxid（XML 卡片 fromusername 用）
    pub fn set_self_wxid(&self, wxid: &str) {
        if let Ok(mut guard) = self.shared.self_wxid.lock() {
            *guard = wxid.to_string();
        }
    }

    pub fn status(&self) -> ServiceStatus {
        ServiceStatus {
            injected: self.shared.running.load(Ordering::Relaxed),
            callbacks: self
                .shared
                .callbacks
                .lock()
                .map(|list| list.len())
                .unwrap_or(0),
        }
    }

    pub fn recent_messages(&self, limit: usize) -> Vec<MessageRecord> {
        self.shared
            .messages
            .lock()
            .map(|queue| {
                let skip = queue.len().saturating_sub(limit);
                queue.iter().skip(skip).cloned().collect()
            })
            .unwrap_or_default()
    }

    /// 取回调事件日志（取完即清空）
    pub fn take_events(&self) -> Vec<String> {
        self.shared
            .events
            .lock()
            .map(|mut queue| queue.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn callback_urls(&self) -> Vec<String> {
        self.shared
            .callbacks
            .lock()
            .map(|list| list.clone())
            .unwrap_or_default()
    }

    pub fn update_callbacks(&self, urls: Vec<String>) -> Result<(), String> {
        let mut guard = self
            .shared
            .callbacks
            .lock()
            .map_err(|_| "回调列表锁失效".to_string())?;
        *guard = urls;
        Ok(())
    }

    pub fn update_token(&self, token: Option<String>) {
        if let Ok(mut guard) = self.shared.token.lock() {
            *guard = token;
        }
    }

    /// 清空消息表
    #[allow(dead_code)]
    pub fn clear_messages(&self) {
        if let Ok(mut queue) = self.shared.messages.lock() {
            queue.clear();
        }
    }
}

pub struct HttpServer {
    addr: std::net::SocketAddr,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    /// 监听线程存活标志（线程退出时清零，用于判断服务是否真的还在跑）
    alive: Arc<AtomicBool>,
}

impl HttpServer {
    pub fn start(config: Config) -> Result<Self, String> {
        let bind_addr = format!(
            "{}:{}",
            if config.host.trim().is_empty() {
                "127.0.0.1"
            } else {
                config.host.trim()
            },
            config.port
        );
        let listener = TcpListener::bind(&bind_addr)
            .map_err(|error| format!("监听 {bind_addr} 失败: {error}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("设置非阻塞失败: {error}"))?;
        let addr = listener
            .local_addr()
            .map_err(|error| format!("获取地址失败: {error}"))?;

        let shared = Arc::new(Shared {
            messages: Mutex::new(VecDeque::with_capacity(1000)),
            callbacks: Mutex::new(config.callback_urls.clone()),
            token: Mutex::new(config.token.clone()),
            seq: AtomicUsize::new(0),
            running: AtomicBool::new(true),
            events: Mutex::new(VecDeque::with_capacity(200)),
            hook_port: AtomicUsize::new(0),
            self_wxid: Mutex::new(String::new()),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));

        let thread_shared = shared.clone();
        let thread_stop = stop.clone();
        let thread_alive = alive.clone();
        std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        let shared = thread_shared.clone();
                        std::thread::spawn(move || {
                            let _ = handle_connection(stream, shared);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => break,
                }
            }
            // 线程退出：标记服务已停，shared.running 也同步
            thread_alive.store(false, Ordering::Relaxed);
            thread_shared.running.store(false, Ordering::Relaxed);
        });

        Ok(Self {
            addr,
            shared,
            stop,
            alive,
        })
    }

    pub fn addr(&self) -> std::net::SocketAddr {
        self.addr
    }

    /// 服务是否真的在跑（监听线程存活）
    pub fn is_running(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn service(&self) -> Service {
        Service {
            shared: self.shared.clone(),
        }
    }

    pub fn stop(&mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::Relaxed);
        self.alive.store(false, Ordering::Relaxed);
        self.shared.running.store(false, Ordering::Relaxed);
        Ok(())
    }
}

/// 处理单个 HTTP 连接（最简 HTTP/1.1）
fn handle_connection(mut stream: TcpStream, shared: Arc<Shared>) -> Result<(), String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                // 已拿到完整头 + 声明长度则结束
                if let Some(end) = find_header_end(&buffer) {
                    let head = String::from_utf8_lossy(&buffer[..end]).to_string();
                    let content_length = head
                        .lines()
                        .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
                        .and_then(|line| line.split(':').nth(1))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buffer.len() >= end + 4 + content_length {
                        break;
                    }
                }
                if buffer.len() > 8 * 1024 * 1024 {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    let Some(end) = find_header_end(&buffer) else {
        return respond(
            &mut stream,
            400,
            "Bad Request",
            &json!({"ok": false, "error": "请求头不完整"}).to_string(),
        );
    };
    let head = String::from_utf8_lossy(&buffer[..end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let body = String::from_utf8_lossy(&buffer[end + 4..]).to_string();

    // 路由
    if method == "GET" && path.starts_with("/health") {
        let status = json!({
            "ok": true,
            "running": shared.running.load(Ordering::Relaxed),
            "messages": shared.messages.lock().map(|q| q.len()).unwrap_or(0),
            "callbacks": shared.callbacks.lock().map(|l| l.len()).unwrap_or(0),
            "hook_port": shared.hook_port.load(Ordering::Relaxed),
        });
        return respond(&mut stream, 200, "OK", &status.to_string());
    }

    if method == "POST" && (path.starts_with("/wxhook/callback") || path.starts_with("/callback")) {
        let payload: Value = match serde_json::from_str(&body) {
            Ok(value) => value,
            Err(error) => {
                return respond(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": format!("JSON 无效: {error}")}).to_string(),
                );
            }
        };

        // wxhook 回调：{"type":"recvMsg","data":{...},"port":8888,"pid":1234}
        let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
        let data = payload.get("data").cloned().unwrap_or(Value::Null);

        // 消息类事件（recvMsg）进消息表；其余事件只记日志
        if let Some(record) = to_message_record(&payload, &shared) {
            if let Ok(mut events) = shared.events.lock() {
                events.push_back(format!("[回调] {}", render_message_log(&record)));
                while events.len() > 200 {
                    events.pop_front();
                }
            }
            if let Ok(mut queue) = shared.messages.lock() {
                queue.push_back(record.clone());
                while queue.len() > 1000 {
                    queue.pop_front();
                }
            }
        } else if !kind.is_empty() {
            if let Ok(mut events) = shared.events.lock() {
                events.push_back(format!("[回调] {}", render_event_log(kind, &data)));
                while events.len() > 200 {
                    events.pop_front();
                }
            }
        }

        // 回调地址完全由 wxhook 推送（callBackUrl），本机不再二次转发，
        // 避免用户地址收到重复消息。
        // let urls = shared
        //     .callbacks
        //     .lock()
        //     .map(|list| list.clone())
        //     .unwrap_or_default();
        // for url in urls {
        //     let body = body.clone();
        //     std::thread::spawn(move || {
        //         let _ = post_raw(&url, &body);
        //     });
        // }

        return respond(&mut stream, 200, "OK", &json!({"ok": true}).to_string());
    }

    respond(
        &mut stream,
        404,
        "Not Found",
        &json!({"ok": false, "error": "未知路径"}).to_string(),
    )
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn respond(stream: &mut TcpStream, code: u16, reason: &str, body: &str) -> Result<(), String> {
    let response = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.as_bytes().len()
    );
    stream
        .write_all(response.as_bytes())
        .map_err(|error| format!("写响应失败: {error}"))
}

/// wxhook 回调 → 统一消息记录（字段严格对齐官方 recvMsg 文档）
fn to_message_record(payload: &Value, shared: &Arc<Shared>) -> Option<MessageRecord> {
    let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
    if kind != "recvMsg" && kind != "recv_msg" {
        return None;
    }
    let data = payload.get("data").cloned().unwrap_or(Value::Null);
    let seq = shared.seq.fetch_add(1, Ordering::Relaxed) as u64 + 1;

    // 字符串/数字混用统一取字符串，并解码 \uXXXX 转义
    fn text(value: Option<&Value>) -> String {
        match value {
            Some(Value::String(s)) => decode_escapes(s),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            _ => String::new(),
        }
    }
    fn num(value: Option<&Value>) -> u64 {
        match value {
            Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
            Some(Value::String(s)) => s.parse::<u64>().unwrap_or(0),
            _ => 0,
        }
    }

    let from_type = num(data.get("fromType")) as i32;
    let msg_source = num(data.get("msgSource")) as i32;
    let from_wxid = text(data.get("fromWxid"));
    let from_name = text(data.get("fromWxidName"));
    let final_wxid = text(data.get("finalFromWxid"));
    let final_name = text(data.get("finalFromWxidName"));

    // 来自：群聊优先显示群名，私聊显示昵称/ wxid
    let from = if from_type == 2 {
        if !from_name.is_empty() {
            from_name
        } else {
            from_wxid.clone()
        }
    } else if !from_name.is_empty() {
        from_name
    } else {
        from_wxid.clone()
    };

    // 发送者：群聊取群内发言人，私聊留空
    let sender = if from_type == 2 {
        if !final_name.is_empty() {
            final_name
        } else {
            final_wxid
        }
    } else {
        String::new()
    };

    // 事件归类（按官方文档 msgSource + fromType）
    let event_label = if msg_source == 1 {
        "自己发出消息".to_string()
    } else if from_type == 2 {
        "收到群聊消息".to_string()
    } else {
        "收到私聊消息".to_string()
    };

    Some(MessageRecord {
        seq,
        msg_type: num(data.get("msgType")) as i32,
        timestamp: num(data.get("timeStamp")),
        msg_id: num(data.get("msgId")),
        from,
        from_wxid,
        from_type,
        msg_source,
        event_label,
        content: text(data.get("msg")),
        sender,
        quoted_content: text(data.get("quotedMsgContent")),
    })
}

/// 最简 POST（本机二次转发用，当前由 wxhook 直接推送故未启用）
#[allow(dead_code)]
fn post_raw(url: &str, body: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "只支持 http://".to_string())?;
    let (host_port, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let addr = if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{host_port}:80")
    };
    let mut stream =
        TcpStream::connect(&addr).map_err(|error| format!("连接 {addr} 失败: {error}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.as_bytes().len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("发送失败: {error}"))
}

/// 校验回调地址（只支持 http://）
pub fn validate_callback_url(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("地址为空".to_string());
    }
    if !url.to_ascii_lowercase().starts_with("http://") {
        return Err("只支持 http:// 地址".to_string());
    }
    Ok(())
}
