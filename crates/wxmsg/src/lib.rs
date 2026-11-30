//! wxmsg：命名管道版微信消息收发。
//!
//! ```no_run
//! wxmsg::inject()?;
//! let subscription = wxmsg::on_msg()?;
//! std::thread::spawn(move || {
//!     while let Ok(message) = subscription.recv() {
//!         println!("{}: {}", message.from, message.content);
//!     }
//! });
//! let ticket = wxmsg::send_text("filehelper", "hello")?;
//! ticket.wait()?; // 不调用就是 fire-and-forget
//! wxmsg::unload()?;
//! # Ok::<(), String>(())
//! ```
//!
//! 宿主和注入的 `wxmsg_hook.dll` 通过两个命名管道通信，没有消息文件。
//! 目标微信版本：4.2.0.53。

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{
    self, Receiver, RecvError, RecvTimeoutError, Sender, SyncSender, TryRecvError, TrySendError,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    ReadFile, WriteFile, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND,
};
use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    CreateRemoteThread, GetExitCodeThread, OpenProcess, WaitForSingleObject,
    LPTHREAD_START_ROUTINE, PROCESS_CREATE_THREAD, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE,
};

use wxmsg_proto as proto;

pub type Result<T> = std::result::Result<T, String>;
pub type ListenerId = u64;

/// 微信收到的一条消息。
#[derive(Clone, Debug)]
pub struct Message {
    pub msg_type: i32,
    pub timestamp: u64,
    pub msg_id: u64,
    pub from: String,
    pub content: String,
}

/// 发送票据。不调用 `wait()` 就是 fire-and-forget；调用后等待这条消息的 ACK。
pub struct SendTicket {
    id: u64,
    receiver: Receiver<Ack>,
}

impl SendTicket {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// 等这条消息真正走完 DoSend，返回 status0。
    pub fn wait(self) -> Result<u8> {
        match self.receiver.recv_timeout(Duration::from_secs(15)) {
            Ok(ack) if ack.ok => Ok(ack.status0),
            Ok(ack) => Err(format!("发送失败 status0=0x{:02X}", ack.status0)),
            Err(_) => Err("等待发送确认超时".to_string()),
        }
    }
}

struct Ack {
    ok: bool,
    status0: u8,
}

type ListenerSender = SyncSender<Message>;

struct ListenerEntry {
    id: ListenerId,
    sender: ListenerSender,
}

struct Session {
    send_tx: Sender<Vec<u8>>,
    pending: Arc<Mutex<HashMap<u64, Sender<Ack>>>>,
    stopped_rx: Option<Receiver<()>>,
    temp_dir: PathBuf,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);
/// 当前注入会话是否仍与 Hook DLL 保持命名管道连接。
static CONNECTED: AtomicBool = AtomicBool::new(false);
static NEXT_SEND_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_LISTENER_ID: AtomicU64 = AtomicU64::new(1);
static LISTENERS: Mutex<Vec<ListenerEntry>> = Mutex::new(Vec::new());

const LISTENER_QUEUE: usize = 1024;
const PIPE_BUFFER: u32 = 64 * 1024;

/// 当前注入会话是否仍与 Hook DLL 保持连接。
pub fn is_connected() -> bool {
    CONNECTED.load(Ordering::SeqCst)
}

/// 注入 Hook DLL，等待 READY 后返回。
pub fn inject() -> Result<()> {
    let mut session = SESSION.lock().map_err(|_| "session 锁异常".to_string())?;
    if session.is_some() {
        if CONNECTED.load(Ordering::SeqCst) {
            return Err("已经注入；请先调用 unload()".to_string());
        }
        // 上次注入的管道已经断开：丢弃旧 session，允许重新注入。
        if let Some(stale) = session.take() {
            if let Ok(mut listeners) = LISTENERS.lock() {
                listeners.clear();
            }
            let temp_dir = stale.temp_dir.clone();
            drop(stale);
            let _ = fs::remove_dir_all(temp_dir);
        }
    }
    CONNECTED.store(false, Ordering::SeqCst);

    let (pid, working_set) = find_weixin_pid()
        .ok_or_else(|| "没有找到 Weixin.exe 主进程，请先启动并登录微信".to_string())?;
    let hook_dll = find_hook_dll()?;

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let token = format!("{pid:x}_{stamp:x}");
    let temp_dir = std::env::temp_dir().join(format!("wxmsg_{token}"));
    fs::create_dir_all(&temp_dir).map_err(|error| format!("创建临时目录失败: {error}"))?;

    let dll_path = temp_dir.join(format!("wxmsg_hook_{token}.dll"));
    fs::copy(&hook_dll, &dll_path).map_err(|error| format!("复制 hook DLL 失败: {error}"))?;

    let send_name = format!(r"\\.\pipe\wxmsg_{token}_send");
    let recv_name = format!(r"\\.\pipe\wxmsg_{token}_recv");
    let send_server = create_pipe(&send_name, PIPE_ACCESS_OUTBOUND)?;
    let recv_server = create_pipe(&recv_name, PIPE_ACCESS_INBOUND)?;

    let (send_tx, send_rx) = mpsc::channel::<Vec<u8>>();
    let (ready_tx, ready_rx) = mpsc::channel::<std::result::Result<(), String>>();
    let (stopped_tx, stopped_rx) = mpsc::channel::<()>();
    let pending: Arc<Mutex<HashMap<u64, Sender<Ack>>>> = Arc::new(Mutex::new(HashMap::new()));

    {
        let server = send_server as usize;
        std::thread::spawn(move || {
            pipe_writer(server as _, send_rx);
        });
    }
    {
        let server = recv_server as usize;
        let pending = pending.clone();
        std::thread::spawn(move || {
            pipe_reader(server as _, ready_tx, stopped_tx, pending);
        });
    }

    println!(
        "[wxmsg] Weixin.exe pid={pid} working_set={}MB",
        working_set / 1024 / 1024
    );
    inject_dll(pid, &dll_path)?;

    match ready_rx.recv_timeout(Duration::from_secs(8)) {
        Ok(Ok(())) => {}
        Ok(Err(message)) => {
            let _ = send_tx.send(proto::encode_stop());
            return Err(format!("hook 安装失败: {message}"));
        }
        Err(_) => {
            let _ = send_tx.send(proto::encode_stop());
            return Err("等待 hook READY 超时（微信版本不是 4.2.0.53？）".to_string());
        }
    }

    if let Ok(mut listeners) = LISTENERS.lock() {
        listeners.clear();
    }
    *session = Some(Session {
        send_tx,
        pending,
        stopped_rx: Some(stopped_rx),
        temp_dir,
    });
    CONNECTED.store(true, Ordering::SeqCst);
    println!("[wxmsg] hook 已就绪");
    Ok(())
}

/// 入队一条文本消息。立即返回 ticket；不 wait 就是异步发送。
pub fn send_text(wxid: &str, content: &str) -> Result<SendTicket> {
    validate_wxid(wxid)?;
    if content.len() > 64 * 1024 {
        return Err("content 过长".to_string());
    }

    enqueue(|id| {
        proto::encode_send(&proto::SendMessage {
            id,
            wxid: wxid.as_bytes().to_vec(),
            content: content.as_bytes().to_vec(),
        })
    })
}

/// 发送本地图片。只接受本机文件；网络图片/base64 请调用方先保存成本地文件。
///
/// 路径原样交给微信，库不做解析或规范化；只检查路径是否存在。
/// 调用方负责传入微信可访问的路径，建议使用绝对 Windows 路径。
pub fn send_image<P: AsRef<Path>>(wxid: &str, path: P) -> Result<SendTicket> {
    validate_wxid(wxid)?;
    let path = checked_local_path(path.as_ref(), "图片")?.to_string();
    enqueue(move |id| {
        proto::encode_send_image(&proto::SendImageMessage {
            id,
            wxid: wxid.as_bytes().to_vec(),
            path: path.into_bytes(),
        })
    })
}

/// 发送本地视频。只接受本机文件；网络视频请调用方先保存成本地文件。
///
/// 路径原样交给微信，库不做解析或规范化；只检查路径是否存在。
pub fn send_video<P: AsRef<Path>>(wxid: &str, path: P) -> Result<SendTicket> {
    validate_wxid(wxid)?;
    let path = checked_local_path(path.as_ref(), "视频")?.to_string();
    enqueue(move |id| {
        proto::encode_send_video(&proto::SendVideoMessage {
            id,
            wxid: wxid.as_bytes().to_vec(),
            path: path.into_bytes(),
        })
    })
}

/// 发送原始 appmsg XML（小程序卡片、链接卡片、引用回复等）。
///
/// `from_wxid` 会从 `WXMSG_SELF_WXID` 或 `%USERPROFILE%\\xwechat_files`
/// 最近登录的账号目录解析。
pub fn send_xml(wxid: &str, xml: &str) -> Result<SendTicket> {
    let from_wxid = resolve_self_wxid()?;
    send_xml_with_from(wxid, &from_wxid, xml)
}

/// 发送原始 appmsg XML，显式指定当前登录账号的真实 wxid。
pub fn send_xml_with_from(wxid: &str, from_wxid: &str, xml: &str) -> Result<SendTicket> {
    validate_wxid(wxid)?;
    validate_wxid(from_wxid)?;
    if xml.trim().is_empty() {
        return Err("xml 不能为空".to_string());
    }
    if xml.len() > 1_000_000 {
        return Err("xml 过长".to_string());
    }
    let wxid = wxid.to_string();
    let from_wxid = from_wxid.to_string();
    let xml = xml.to_string();
    enqueue(move |id| {
        proto::encode_send_xml(&proto::SendXmlMessage {
            id,
            wxid: wxid.into_bytes(),
            from_wxid: from_wxid.into_bytes(),
            xml: xml.into_bytes(),
        })
    })
}

/// 引用回复文本。`self_wxid` 填当前登录微信的真实 wxid，`to_wxid` 是聊天对象/群 id。
pub fn send_refer_text(
    message: &Message,
    self_wxid: &str,
    to_wxid: &str,
    text: &str,
) -> Result<SendTicket> {
    validate_wxid(self_wxid)?;
    validate_wxid(to_wxid)?;
    if text.trim().is_empty() {
        return Err("回复内容不能为空".to_string());
    }
    let fromusr = if to_wxid.ends_with("@chatroom") {
        to_wxid
    } else {
        message.from.as_str()
    };
    let msgsource = "<msgsource><alnode><fr>1</fr></alnode></msgsource>";
    let xml = format!(
        "<msg><appmsg appid=\"\" sdkver=\"0\"><title>{}</title><des></des><action></action><type>57</type><showtype>0</showtype><soundtype>0</soundtype><mediatagname></mediatagname><messageext></messageext><messageaction></messageaction><content></content><contentattr>0</contentattr><url></url><lowurl></lowurl><dataurl></dataurl><lowdataurl></lowdataurl><songalbumurl></songalbumurl><songlyric></songlyric><template_id></template_id><appattach><totallen>0</totallen><attachid></attachid><emoticonmd5></emoticonmd5><fileext></fileext><aeskey></aeskey></appattach><extinfo></extinfo><sourceusername></sourceusername><sourcedisplayname></sourcedisplayname><thumburl></thumburl><md5></md5><statextstr></statextstr><refermsg><content>{}</content><createtime>{}</createtime><displayname></displayname><fromusr>{}</fromusr><svrid>{}</svrid><msgsource>{}</msgsource><type>{}</type><chatusr>{}</chatusr></refermsg></appmsg><fromusername>{}</fromusername><appinfo><version>0</version><appname></appname><isforceupdate>0</isforceupdate></appinfo></msg>",
        xml_escape(text),
        xml_escape(&message.content),
        message.timestamp,
        xml_escape(fromusr),
        message.msg_id,
        xml_escape(msgsource),
        message.msg_type,
        xml_escape(&message.from),
        xml_escape(self_wxid)
    );
    send_xml_with_from(to_wxid, self_wxid, &xml)
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn resolve_self_wxid() -> Result<String> {
    if let Ok(value) = std::env::var("WXMSG_SELF_WXID") {
        let value = value.trim();
        if !value.is_empty() {
            return Ok(value.to_string());
        }
    }

    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .ok_or_else(|| "无法读取 USERPROFILE，无法解析当前微信 wxid".to_string())?;
    let root = home.join("xwechat_files");
    let entries = fs::read_dir(&root)
        .map_err(|error| format!("读取微信数据目录失败 {}: {error}", root.display()))?;

    let mut best: Option<(SystemTime, String)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if !name.starts_with("wxid_") {
            continue;
        }
        let wxid = match name.rfind('_') {
            Some(index) if index > "wxid_".len() => &name[..index],
            _ => name,
        };
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(UNIX_EPOCH);
        if best
            .as_ref()
            .map(|(time, _)| modified > *time)
            .unwrap_or(true)
        {
            best = Some((modified, wxid.to_string()));
        }
    }

    best.map(|(_, wxid)| wxid)
        .ok_or_else(|| "没有在 xwechat_files 下找到 wxid_ 账号目录".to_string())
}

fn checked_local_path<'a>(path: &'a Path, kind: &str) -> Result<&'a str> {
    if path.as_os_str().is_empty() {
        return Err(format!("{kind}路径不能为空"));
    }
    if !path.exists() {
        return Err(format!("{kind}不存在: {}", path.display()));
    }
    let path = path
        .to_str()
        .ok_or_else(|| format!("{kind}路径不是有效 UTF-8"))?;
    if path.len() > 32 * 1024 {
        return Err(format!("{kind}路径过长"));
    }
    Ok(path)
}

fn validate_wxid(wxid: &str) -> Result<()> {
    if wxid.is_empty() || wxid.contains(['\n', '\r']) {
        return Err("wxid 不能为空或包含换行".to_string());
    }
    Ok(())
}

fn enqueue<F>(build_frame: F) -> Result<SendTicket>
where
    F: FnOnce(u64) -> Vec<u8>,
{
    let session = SESSION.lock().map_err(|_| "session 锁异常".to_string())?;
    let session = session
        .as_ref()
        .ok_or_else(|| "尚未注入；请先调用 inject()".to_string())?;

    let id = NEXT_SEND_ID.fetch_add(1, Ordering::SeqCst);
    let (ack_tx, ack_rx) = mpsc::channel::<Ack>();
    if let Ok(mut pending) = session.pending.lock() {
        pending.insert(id, ack_tx);
    } else {
        return Err("pending 锁异常".to_string());
    }

    let frame = build_frame(id);
    if session.send_tx.send(frame).is_err() {
        if let Ok(mut pending) = session.pending.lock() {
            pending.remove(&id);
        }
        return Err("命名管道写入失败".to_string());
    }

    Ok(SendTicket {
        id,
        receiver: ack_rx,
    })
}

/// 消息订阅。持有独立的接收端，不创建消费线程，由调用方自行 `recv`。
pub struct Subscription {
    id: ListenerId,
    receiver: Receiver<Message>,
}

impl Subscription {
    pub fn id(&self) -> ListenerId {
        self.id
    }

    /// 阻塞等待下一条消息，监听被移除或 `unload()` 后返回错误。
    pub fn recv(&self) -> std::result::Result<Message, RecvError> {
        self.receiver.recv()
    }

    /// 最多等待 `timeout` 取一条消息。
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> std::result::Result<Message, RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }

    /// 非阻塞取一条消息。
    pub fn try_recv(&self) -> std::result::Result<Message, TryRecvError> {
        self.receiver.try_recv()
    }
}

/// 注册消息订阅，返回独立接收端；不创建任何线程。
///
/// 每个订阅有独立的有界队列（容量 `LISTENER_QUEUE`），慢订阅只影响自己。
pub fn on_msg() -> Result<Subscription> {
    let session = SESSION.lock().map_err(|_| "session 锁异常".to_string())?;
    if session.is_none() {
        return Err("尚未注入；请先调用 inject()".to_string());
    }

    let id = NEXT_LISTENER_ID.fetch_add(1, Ordering::SeqCst);
    let (sender, receiver) = mpsc::sync_channel::<Message>(LISTENER_QUEUE);
    let mut listeners = LISTENERS
        .lock()
        .map_err(|_| "listener 锁异常".to_string())?;
    listeners.push(ListenerEntry { id, sender });
    Ok(Subscription { id, receiver })
}

/// 取消一个监听；不调用也可以，`unload()` 会清空全部监听。
pub fn off_msg(id: ListenerId) {
    if let Ok(mut listeners) = LISTENERS.lock() {
        listeners.retain(|entry| entry.id != id);
    }
}

/// 等待 pending ACK，发送 STOP，等待 DLL 恢复 Hook 并卸载。
pub fn unload() -> Result<()> {
    let mut session = SESSION.lock().map_err(|_| "session 锁异常".to_string())?;
    if session.is_none() {
        return Err("尚未注入；请先调用 inject()".to_string());
    }

    // 管道已经断开时不能发送 STOP，直接清理本地会话即可。
    if !CONNECTED.load(Ordering::SeqCst) {
        if let Ok(mut listeners) = LISTENERS.lock() {
            listeners.clear();
        }
        let stale = session.take().unwrap();
        let temp_dir = stale.temp_dir.clone();
        drop(stale);
        let _ = fs::remove_dir_all(temp_dir);
        println!("[wxmsg] hook 已断开，已清理会话");
        return Ok(());
    }

    let current = session.as_ref().unwrap();

    // 已经发出的消息给 2 秒收 ACK；没 wait 的 ticket 也在这时完成。
    let pending = current.pending.clone();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let empty = pending
            .lock()
            .map(|pending| pending.is_empty())
            .unwrap_or(true);
        if empty {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    if current.send_tx.send(proto::encode_stop()).is_err() {
        CONNECTED.store(false, Ordering::SeqCst);
        return Err("命名管道已断开".to_string());
    }

    let stopped = current
        .stopped_rx
        .as_ref()
        .map(|receiver| receiver.recv_timeout(Duration::from_secs(5)).is_ok())
        .unwrap_or(false);
    if !stopped {
        return Err("等待 DLL 停止超时".to_string());
    }

    if let Ok(mut listeners) = LISTENERS.lock() {
        listeners.clear();
    }
    let session = session.take().unwrap();
    let temp_dir = session.temp_dir.clone();
    drop(session);
    for _ in 0..20 {
        if fs::remove_dir_all(&temp_dir).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    CONNECTED.store(false, Ordering::SeqCst);
    println!("[wxmsg] hook 已卸载");
    Ok(())
}

fn create_pipe(name: &str, access: u32) -> Result<usize> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe {
        CreateNamedPipeW(
            wide.as_ptr(),
            access,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            PIPE_BUFFER,
            PIPE_BUFFER,
            0,
            std::ptr::null(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        Err(format!(
            "CreateNamedPipeW({name}) 失败，错误码 {}",
            unsafe { GetLastError() }
        ))
    } else {
        Ok(handle as usize)
    }
}

fn connect_pipe(handle: usize) -> bool {
    let handle = handle as _;
    let connected = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) } != 0;
    connected || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED
}

fn pipe_writer(server: usize, receiver: Receiver<Vec<u8>>) {
    if !connect_pipe(server) {
        unsafe { CloseHandle(server as _) };
        return;
    }
    while let Ok(frame) = receiver.recv() {
        if !write_all(server, &frame) {
            break;
        }
    }
    unsafe { CloseHandle(server as _) };
}

fn pipe_reader(
    server: usize,
    ready_tx: Sender<std::result::Result<(), String>>,
    stopped_tx: Sender<()>,
    pending: Arc<Mutex<HashMap<u64, Sender<Ack>>>>,
) {
    if !connect_pipe(server) {
        CONNECTED.store(false, Ordering::SeqCst);
        let _ = ready_tx.send(Err("宿主连接命名管道失败".to_string()));
        unsafe { CloseHandle(server as _) };
        return;
    }

    let mut buffer = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    let mut ready_sent = false;

    loop {
        let mut read = 0u32;
        let ok = unsafe {
            ReadFile(
                server as _,
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read as usize]);

        while let Some((kind, payload)) = proto::parse_frame(&mut buffer) {
            match kind {
                proto::KIND_READY => {
                    if !ready_sent {
                        ready_sent = true;
                        let _ = ready_tx.send(Ok(()));
                    }
                }
                proto::KIND_ERROR => {
                    CONNECTED.store(false, Ordering::SeqCst);
                    let _ = ready_tx.send(Err(proto::decode_error(&payload)));
                }
                proto::KIND_RECV => {
                    if let Some(message) = proto::decode_recv(&payload) {
                        dispatch_message(Message {
                            msg_type: message.msg_type,
                            timestamp: message.timestamp,
                            msg_id: message.msg_id,
                            from: String::from_utf8_lossy(&message.from).into_owned(),
                            content: String::from_utf8_lossy(&message.content).into_owned(),
                        });
                    }
                }
                proto::KIND_ACK => {
                    if let Some(ack) = proto::decode_ack(&payload) {
                        let sender = pending
                            .lock()
                            .ok()
                            .and_then(|mut pending| pending.remove(&ack.id));
                        if let Some(sender) = sender {
                            let _ = sender.send(Ack {
                                ok: ack.ok,
                                status0: ack.status0,
                            });
                        }
                    }
                }
                proto::KIND_STOPPED => {
                    CONNECTED.store(false, Ordering::SeqCst);
                    let _ = stopped_tx.send(());
                }
                _ => {}
            }
        }
    }

    CONNECTED.store(false, Ordering::SeqCst);
    if !ready_sent {
        let _ = ready_tx.send(Err("Hook 就绪前命名管道断开".to_string()));
    }
    let _ = stopped_tx.send(());
    unsafe { CloseHandle(server as _) };
}

fn dispatch_message(message: Message) {
    let senders: Vec<ListenerSender> = match LISTENERS.lock() {
        Ok(listeners) => listeners.iter().map(|entry| entry.sender.clone()).collect(),
        Err(_) => return,
    };

    for sender in senders {
        match sender.try_send(message.clone()) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(_)) => {
                // 只丢这个慢监听自己的消息，不阻塞其他监听。
            }
        }
    }
}

fn write_all(handle: usize, data: &[u8]) -> bool {
    let mut offset = 0usize;
    while offset < data.len() {
        let mut written = 0u32;
        let chunk = &data[offset..];
        let ok = unsafe {
            WriteFile(
                handle as _,
                chunk.as_ptr(),
                chunk.len() as u32,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || written == 0 {
            return false;
        }
        offset += written as usize;
    }
    true
}

fn find_hook_dll() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("WXMSG_HOOK_DLL") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "WXMSG_HOOK_DLL 指向的文件不存在: {}",
            path.display()
        ));
    }

    let exe = std::env::current_exe().map_err(|error| format!("读取当前 exe 路径失败: {error}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "当前 exe 没有父目录".to_string())?;
    for name in ["wxmsg_hook.dll", "wxmsg-hook.dll"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "找不到 wxmsg_hook.dll（应在 {} 或设置 WXMSG_HOOK_DLL）",
        dir.display()
    ))
}

fn find_weixin_pid() -> Option<(u32, usize)> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }

        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut best: Option<(u32, usize)> = None;

        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&value| value == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if name.eq_ignore_ascii_case("Weixin.exe") {
                    let process = OpenProcess(
                        PROCESS_QUERY_INFORMATION
                            | PROCESS_QUERY_LIMITED_INFORMATION
                            | PROCESS_VM_READ,
                        0,
                        entry.th32ProcessID,
                    );
                    if !process.is_null() {
                        let mut counters = PROCESS_MEMORY_COUNTERS::default();
                        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
                        if K32GetProcessMemoryInfo(process, &mut counters, counters.cb) != 0
                            && counters.WorkingSetSize > best.map(|(_, size)| size).unwrap_or(0)
                        {
                            best = Some((entry.th32ProcessID, counters.WorkingSetSize));
                        }
                        let _ = CloseHandle(process);
                    }
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
        best
    }
}

fn inject_dll(pid: u32, dll_path: &Path) -> Result<()> {
    unsafe {
        let process = OpenProcess(
            PROCESS_CREATE_THREAD
                | PROCESS_QUERY_INFORMATION
                | PROCESS_VM_OPERATION
                | PROCESS_VM_WRITE
                | PROCESS_VM_READ,
            0,
            pid,
        );
        if process.is_null() {
            return Err(format!(
                "OpenProcess({pid}) 失败，错误码 {}；微信以管理员运行时，调用方也要以管理员运行",
                GetLastError()
            ));
        }

        let wide: Vec<u16> = dll_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let bytes = wide.len() * std::mem::size_of::<u16>();
        let remote = VirtualAllocEx(
            process,
            std::ptr::null(),
            bytes,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        if remote.is_null() {
            let _ = CloseHandle(process);
            return Err(format!("VirtualAllocEx 失败，错误码 {}", GetLastError()));
        }

        let mut written = 0usize;
        let ok = WriteProcessMemory(
            process,
            remote,
            wide.as_ptr() as *const c_void,
            bytes,
            &mut written,
        );
        if ok == 0 || written != bytes {
            let error = GetLastError();
            let _ = VirtualFreeEx(process, remote, 0, MEM_RELEASE);
            let _ = CloseHandle(process);
            return Err(format!("WriteProcessMemory 失败，错误码 {error}"));
        }

        let kernel32_name: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        let kernel32 = GetModuleHandleW(kernel32_name.as_ptr());
        let load_library = GetProcAddress(kernel32, b"LoadLibraryW\0".as_ptr());
        let start: LPTHREAD_START_ROUTINE = match load_library {
            Some(function) => Some(std::mem::transmute(function)),
            None => {
                let _ = VirtualFreeEx(process, remote, 0, MEM_RELEASE);
                let _ = CloseHandle(process);
                return Err("找不到 LoadLibraryW".to_string());
            }
        };

        let thread = CreateRemoteThread(
            process,
            std::ptr::null(),
            0,
            start,
            remote,
            0,
            std::ptr::null_mut(),
        );
        if thread.is_null() {
            let error = GetLastError();
            let _ = VirtualFreeEx(process, remote, 0, MEM_RELEASE);
            let _ = CloseHandle(process);
            return Err(format!("CreateRemoteThread 失败，错误码 {error}"));
        }

        let wait = WaitForSingleObject(thread, 15_000);
        let mut exit_code = 0u32;
        let _ = GetExitCodeThread(thread, &mut exit_code);
        let _ = VirtualFreeEx(process, remote, 0, MEM_RELEASE);
        let _ = CloseHandle(thread);
        let _ = CloseHandle(process);

        if wait != 0 {
            return Err("LoadLibraryW 远程线程超时".to_string());
        }
        if exit_code == 0 {
            return Err("LoadLibraryW 返回 0，DLL 加载失败（位数/权限/路径）".to_string());
        }
        Ok(())
    }
}
