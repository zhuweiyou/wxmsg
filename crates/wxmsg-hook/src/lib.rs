//! 注入到 Weixin.exe 的 Hook DLL（命名管道版）。
//!
//! 发送：INT3 截获 GetCoroCtx，在微信协程线程上走
//! GetCoroCtx -> GetMsgSvc -> GetMsgCtx -> DoSend。
//! 接收：INT3 截获 DoAddMsg，从 RSI 指向的消息上下文读取发送人/内容。
//!
//! 与宿主通过两个命名管道通信（名字由 DLL 文件名里的 token 推导），
//! 不写任何消息文件。收到 stop 帧后恢复原始字节、移除 VEH 并自行卸载。

#![allow(non_snake_case)]

use std::collections::VecDeque;
use std::ffi::{c_void, OsString};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{
    CloseHandle, EXCEPTION_BREAKPOINT, EXCEPTION_SINGLE_STEP, GENERIC_READ, GENERIC_WRITE, HANDLE,
    HMODULE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, FlushInstructionCache, RemoveVectoredExceptionHandler,
    EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
};
use windows_sys::Win32::System::LibraryLoader::{
    DisableThreadLibraryCalls, FreeLibraryAndExitThread, GetModuleFileNameW, GetModuleHandleA,
};
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualProtect, VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_RESERVE,
    PAGE_EXECUTE_READWRITE, PAGE_GUARD, PAGE_NOACCESS, PAGE_READWRITE,
};
use windows_sys::Win32::System::Pipes::PeekNamedPipe;
use windows_sys::Win32::System::Threading::{CreateThread, GetCurrentProcess};

use wxmsg_proto as proto;

const R_CORO: usize = 0x211A0;
const R_SVC: usize = 0x355620;
const R_MSGCTX: usize = 0x7023D0;
const R_SEND: usize = 0x1773830;
const CTOR_RVA: usize = 0x775600;
const R_DOADDMSG: usize = 0x17896ED;
const R_IMGCTOR: usize = 0x1A0D3E0;
const R_VIDCTOR: usize = 0x1A0E7F0;

const OBJ_TOTAL: usize = 0x1010;
const IFACE_OFF: usize = 0x10;
const STATUS_SZ: usize = 0x48B;

const EXPECT_CORO: &[u8] = &[0x56, 0x48, 0x83, 0xEC, 0x40, 0x48, 0x89, 0xCE];
const EXPECT_SVC: &[u8] = &[0x48, 0x89, 0xD0, 0x48, 0x8B, 0x51, 0x30];
const EXPECT_MSGCTX: &[u8] = &[0x55, 0x56, 0x57, 0x48, 0x81, 0xEC, 0x90, 0x00];
const EXPECT_SEND: &[u8] = &[0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41];
const EXPECT_CTOR: &[u8] = &[0x55, 0x56, 0x57, 0x48, 0x83, 0xEC, 0x50];
const EXPECT_RECV: &[u8] = &[0x41, 0xB9, 0x07, 0x00, 0x00, 0x00, 0x4C, 0x8D];
const EXPECT_IMGCTOR: &[u8] = &[0x55, 0x56, 0x57, 0x48, 0x83, 0xEC, 0x50];
const EXPECT_VIDCTOR: &[u8] = &[0x55, 0x56, 0x57, 0x48, 0x83, 0xEC, 0x60];

const OUT_TEXT: u8 = 0;
const OUT_IMAGE: u8 = 1;
const OUT_VIDEO: u8 = 2;

/// 单个 `GetCoroCtx` 断点内最多连续发送的消息数。
/// 上限存在的意义是避免单次回调长时间占用微信协程线程，剩余消息由下个断点续排。
const BATCH_LIMIT: usize = 64;
/// 单条消息的最大重试次数，达到后向宿主机回一个失败 ACK。
const MAX_RETRIES: u8 = 3;
/// 借协程上下文持续失败时，最多等待多久后向宿主机回失败 ACK。
const BORROW_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

struct Message {
    id: u64,
    kind: u8,
    wxid: Vec<u8>,
    payload: Vec<u8>,
    attempts: u8,
    /// 首次借上下文失败后设置；超过该时间仍借不到就回失败 ACK。
    borrow_deadline: Option<Instant>,
}

static HINST: AtomicUsize = AtomicUsize::new(0);
static BASE: AtomicUsize = AtomicUsize::new(0);
static SEND_TARGET: AtomicUsize = AtomicUsize::new(0);
static SEND_ORIG: AtomicU32 = AtomicU32::new(0);
static RECV_TARGET: AtomicUsize = AtomicUsize::new(0);
static RECV_ORIG: AtomicU32 = AtomicU32::new(0);
static STATUS0: AtomicU32 = AtomicU32::new(0);
static IMGCTOR_OK: AtomicBool = AtomicBool::new(false);
static VIDCTOR_OK: AtomicBool = AtomicBool::new(false);

static VEH_ACTIVE: AtomicU32 = AtomicU32::new(0);
static SENDING: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 发送锁 RAII guard：无论正常返回、panic 还是提前 break，都复位 `SENDING`，
/// 避免微信内部发送能力被永久卡死（异常路径不会把 `SENDING` 留在 true）。
struct SendGuard;
impl Drop for SendGuard {
    fn drop(&mut self) {
        SENDING.store(false, Ordering::SeqCst);
    }
}

static QUEUE: OnceLock<Mutex<VecDeque<Message>>> = OnceLock::new();
static INBOX: OnceLock<Mutex<VecDeque<proto::RecvMessage>>> = OnceLock::new();
static ACKS: OnceLock<Mutex<VecDeque<proto::AckMessage>>> = OnceLock::new();

#[no_mangle]
pub unsafe extern "system" fn DllMain(hinst: HMODULE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason == 1 {
        HINST.store(hinst as usize, Ordering::SeqCst);
        let _ = DisableThreadLibraryCalls(hinst);
        let _ = CreateThread(
            std::ptr::null(),
            0,
            Some(worker),
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
        );
    }
    1
}

unsafe extern "system" fn worker(_: *mut c_void) -> u32 {
    std::thread::sleep(Duration::from_millis(120));

    let hinst = HINST.load(Ordering::SeqCst) as HMODULE;
    let _ = QUEUE.set(Mutex::new(VecDeque::new()));
    let _ = INBOX.set(Mutex::new(VecDeque::new()));
    let _ = ACKS.set(Mutex::new(VecDeque::new()));

    let dll_path = match module_path(hinst) {
        Some(path) => path,
        None => unload_now(hinst),
    };
    let token = match token_from_path(&dll_path) {
        Some(token) => token,
        None => unload_now(hinst),
    };
    let send_name = format!(r"\\.\pipe\wxmsg_{token}_send");
    let recv_name = format!(r"\\.\pipe\wxmsg_{token}_recv");

    let recv_pipe = match open_pipe(&recv_name, GENERIC_WRITE) {
        Some(handle) => handle,
        None => unload_now(hinst),
    };
    let send_pipe = match open_pipe(&send_name, GENERIC_READ) {
        Some(handle) => handle,
        None => {
            let _ = CloseHandle(recv_pipe);
            unload_now(hinst)
        }
    };

    let mut base = 0usize;
    for _ in 0..1200 {
        let module = GetModuleHandleA(b"Weixin.dll\0".as_ptr());
        if !module.is_null() {
            base = module as usize;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if base == 0 {
        fail_and_unload(recv_pipe, send_pipe, "Weixin.dll not found", hinst);
    }

    let send_target = base + R_CORO;
    let recv_target = base + R_DOADDMSG;
    let send_orig = EXPECT_CORO[0];
    let recv_orig = EXPECT_RECV[0];

    let send_bytes = std::slice::from_raw_parts(send_target as *const u8, EXPECT_CORO.len());
    let recv_bytes = std::slice::from_raw_parts(recv_target as *const u8, EXPECT_RECV.len());
    if send_bytes != EXPECT_CORO || recv_bytes != EXPECT_RECV {
        fail_and_unload(
            recv_pipe,
            send_pipe,
            "unsupported Weixin.dll (expect 4.2.0.53)",
            hinst,
        );
    }

    let checks: [(&str, usize, &[u8]); 4] = [
        ("GetMsgSvc", base + R_SVC, EXPECT_SVC),
        ("GetMsgCtx", base + R_MSGCTX, EXPECT_MSGCTX),
        ("DoSend", base + R_SEND, EXPECT_SEND),
        ("MsgCtor", base + CTOR_RVA, EXPECT_CTOR),
    ];
    for (name, address, expect) in checks {
        let bytes = std::slice::from_raw_parts(address as *const u8, expect.len());
        if bytes != expect {
            fail_and_unload(
                recv_pipe,
                send_pipe,
                &format!("unsupported Weixin.dll: {name}"),
                hinst,
            );
        }
    }

    let img_ctor = base + R_IMGCTOR;
    let img_ok = readable(img_ctor as *const u8, EXPECT_IMGCTOR.len())
        && std::slice::from_raw_parts(img_ctor as *const u8, EXPECT_IMGCTOR.len())
            == EXPECT_IMGCTOR;
    IMGCTOR_OK.store(img_ok, Ordering::SeqCst);

    let vid_ctor = base + R_VIDCTOR;
    let vid_ok = readable(vid_ctor as *const u8, EXPECT_VIDCTOR.len())
        && std::slice::from_raw_parts(vid_ctor as *const u8, EXPECT_VIDCTOR.len())
            == EXPECT_VIDCTOR;
    VIDCTOR_OK.store(vid_ok, Ordering::SeqCst);

    BASE.store(base, Ordering::SeqCst);
    SEND_TARGET.store(send_target, Ordering::SeqCst);
    SEND_ORIG.store(send_orig as u32, Ordering::SeqCst);
    RECV_TARGET.store(recv_target, Ordering::SeqCst);
    RECV_ORIG.store(recv_orig as u32, Ordering::SeqCst);

    let veh = AddVectoredExceptionHandler(1, Some(veh));
    if veh.is_null() {
        fail_and_unload(
            recv_pipe,
            send_pipe,
            "AddVectoredExceptionHandler failed",
            hinst,
        );
    }
    if !write_byte(send_target, 0xCC) || !write_byte(recv_target, 0xCC) {
        write_byte(send_target, send_orig);
        write_byte(recv_target, recv_orig);
        RemoveVectoredExceptionHandler(veh);
        fail_and_unload(recv_pipe, send_pipe, "cannot write hook bytes", hinst);
    }

    if !write_frame(recv_pipe, &proto::encode_ready()) {
        write_byte(send_target, send_orig);
        write_byte(recv_target, recv_orig);
        RemoveVectoredExceptionHandler(veh);
        let _ = CloseHandle(recv_pipe);
        let _ = CloseHandle(send_pipe);
        unload_now(hinst)
    }

    let mut send_buffer = Vec::new();
    loop {
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        if !poll_send_pipe(send_pipe, &mut send_buffer) {
            break;
        }
        flush_inbox(recv_pipe);
        flush_acks(recv_pipe);
        std::thread::sleep(Duration::from_millis(10));
    }

    STOPPING.store(true, Ordering::SeqCst);
    write_byte(send_target, send_orig);
    write_byte(recv_target, recv_orig);

    let deadline = Instant::now() + Duration::from_secs(2);
    while (VEH_ACTIVE.load(Ordering::SeqCst) > 0 || SENDING.load(Ordering::SeqCst))
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    write_byte(send_target, send_orig);
    write_byte(recv_target, recv_orig);
    flush_inbox(recv_pipe);
    flush_acks(recv_pipe);
    std::thread::sleep(Duration::from_millis(50));
    RemoveVectoredExceptionHandler(veh);
    let _ = write_frame(recv_pipe, &proto::encode_stopped());
    let _ = CloseHandle(recv_pipe);
    let _ = CloseHandle(send_pipe);
    unload_now(hinst)
}

fn unload_now(hinst: HMODULE) -> ! {
    unsafe { FreeLibraryAndExitThread(hinst, 0) }
}

unsafe fn fail_and_unload(
    recv_pipe: HANDLE,
    send_pipe: HANDLE,
    message: &str,
    hinst: HMODULE,
) -> ! {
    let _ = write_frame(recv_pipe, &proto::encode_error(message));
    let _ = CloseHandle(recv_pipe);
    let _ = CloseHandle(send_pipe);
    unload_now(hinst)
}

fn poll_send_pipe(pipe: HANDLE, buffer: &mut Vec<u8>) -> bool {
    let mut available = 0u32;
    let ok = unsafe {
        PeekNamedPipe(
            pipe,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return false;
    }

    if available > 0 {
        let length = (available as usize).min(1024 * 1024);
        let mut chunk = vec![0u8; length];
        let mut read = 0u32;
        let ok = unsafe {
            ReadFile(
                pipe,
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return false;
        }
        buffer.extend_from_slice(&chunk[..read as usize]);
    }

    while let Some((kind, payload)) = proto::parse_frame(buffer) {
        match kind {
            proto::KIND_SEND => {
                if let Some(message) = proto::decode_send(&payload) {
                    if let Some(queue) = QUEUE.get() {
                        if let Ok(mut queue) = queue.lock() {
                            queue.push_back(Message {
                                id: message.id,
                                kind: OUT_TEXT,
                                wxid: message.wxid,
                                payload: message.content,
                                attempts: 0,
                                borrow_deadline: None,
                            });
                        }
                    }
                }
            }
            proto::KIND_SEND_IMAGE => {
                if let Some(message) = proto::decode_send_image(&payload) {
                    if let Some(queue) = QUEUE.get() {
                        if let Ok(mut queue) = queue.lock() {
                            queue.push_back(Message {
                                id: message.id,
                                kind: OUT_IMAGE,
                                wxid: message.wxid,
                                payload: message.path,
                                attempts: 0,
                                borrow_deadline: None,
                            });
                        }
                    }
                }
            }
            proto::KIND_SEND_VIDEO => {
                if let Some(message) = proto::decode_send_video(&payload) {
                    if let Some(queue) = QUEUE.get() {
                        if let Ok(mut queue) = queue.lock() {
                            queue.push_back(Message {
                                id: message.id,
                                kind: OUT_VIDEO,
                                wxid: message.wxid,
                                payload: message.path,
                                attempts: 0,
                                borrow_deadline: None,
                            });
                        }
                    }
                }
            }
            proto::KIND_STOP => STOP_REQUESTED.store(true, Ordering::SeqCst),
            _ => {}
        }
    }
    true
}

fn flush_inbox(pipe: HANDLE) {
    let messages: Vec<proto::RecvMessage> = match INBOX.get() {
        Some(inbox) => match inbox.lock() {
            Ok(mut inbox) => inbox.drain(..).collect(),
            Err(_) => return,
        },
        None => return,
    };
    for message in messages {
        if !write_frame(pipe, &proto::encode_recv(&message)) {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            return;
        }
    }
}

fn flush_acks(pipe: HANDLE) {
    let acks: Vec<proto::AckMessage> = match ACKS.get() {
        Some(acks) => match acks.lock() {
            Ok(mut acks) => acks.drain(..).collect(),
            Err(_) => return,
        },
        None => return,
    };
    for ack in acks {
        if !write_frame(pipe, &proto::encode_ack(&ack)) {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            return;
        }
    }
}

fn write_frame(pipe: HANDLE, frame: &[u8]) -> bool {
    let mut offset = 0usize;
    while offset < frame.len() {
        let mut written = 0u32;
        let chunk = &frame[offset..];
        let ok = unsafe {
            WriteFile(
                pipe,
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

fn open_pipe(name: &str, access: u32) -> Option<HANDLE> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    for _ in 0..100 {
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            return Some(handle);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

unsafe extern "system" fn veh(info: *mut EXCEPTION_POINTERS) -> i32 {
    let _active = ActiveGuard::new();
    if info.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let record = (*info).ExceptionRecord;
    let context = (*info).ContextRecord;
    if record.is_null() || context.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }

    let code = (*record).ExceptionCode;
    let address = (*record).ExceptionAddress as usize;

    if code == EXCEPTION_BREAKPOINT {
        let send_target = SEND_TARGET.load(Ordering::SeqCst);
        let recv_target = RECV_TARGET.load(Ordering::SeqCst);

        if address == send_target && send_target != 0 {
            let _ = write_byte(send_target, SEND_ORIG.load(Ordering::SeqCst) as u8);
            if !STOPPING.load(Ordering::SeqCst) && !SENDING.swap(true, Ordering::SeqCst) {
                // RAII guard：无论正常返回、panic 还是提前 break，都复位 SENDING，
                // 避免发送能力被永久卡死（review#3 阻塞问题）。
                let _guard = SendGuard;

                // 必须先确认队列有货再借 ctx（review#6 注释修正）：
                // GetCoroCtx 被微信众多流程调用（发送、截图、转发等），本断点无法
                // 区分调用方；队列空时立刻返回，与未注入时行为完全一致，
                // 不干扰任何非发送流程。
                //
                // 借到 ctx 后一次用完、循环排空（单批上限 BATCH_LIMIT），
                // 避免每条消息都重走 GetCoroCtx → GetMsgSvc → GetMsgCtx。
                //
                // ctx 跨多条 DoSend 复用的假设（review#2）已在文本/图片单条链路
                // 验证；批量与混合类型的压力验证见 PR 描述。send_one_with_ctx 失败
                // 会立即退出本批，避免消息串线。
                let base = BASE.load(Ordering::SeqCst);
                let first = pop_first_message();
                if let Some(first) = first {
                    // 先取消息再借 ctx：借 ctx 失败时把消息放回队头，并记录等待截止时间；
                    // 持续失败超过截止时间后回失败 ACK，避免队头永久阻塞。
                    match borrow_ctx(base) {
                        Some(ctx) => {
                            let mut pending = Some(first);
                            for _ in 0..BATCH_LIMIT {
                                // review#4：每轮检查停止请求，避免卸载过程中继续发送
                                if STOPPING.load(Ordering::SeqCst) {
                                    if let Some(unsent) = pending.take() {
                                        requeue_front(unsent);
                                    }
                                    break;
                                }
                                let Some(message) = pending.take().or_else(pop_first_message)
                                else {
                                    break;
                                };
                                let ok =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        send_one_with_ctx(base, ctx, &message)
                                    }))
                                    .unwrap_or(false);
                                let status0 = STATUS0.load(Ordering::SeqCst) as u8;
                                if ok {
                                    push_ack(proto::AckMessage {
                                        id: message.id,
                                        ok: true,
                                        status0,
                                    });
                                } else if message.attempts < MAX_RETRIES {
                                    requeue_front(message);
                                    // 失败重试时退出本批，下个断点再试。
                                    break;
                                } else {
                                    push_ack(proto::AckMessage {
                                        id: message.id,
                                        ok: false,
                                        status0,
                                    });
                                }
                            }
                        }
                        None => {
                            // 借 ctx 失败：不消耗发送重试次数，但受等待截止时间约束。
                            queue_front_after_borrow_failure(first);
                        }
                    }
                }
            }
            (*context).EFlags |= 0x100;
            return EXCEPTION_CONTINUE_EXECUTION;
        }

        if address == recv_target && recv_target != 0 {
            let _ = write_byte(recv_target, RECV_ORIG.load(Ordering::SeqCst) as u8);
            if !STOPPING.load(Ordering::SeqCst) {
                let msg_ctx = (*context).Rsi as usize as *mut c_void;
                if let Some(message) = parse_recv(msg_ctx) {
                    if let Some(inbox) = INBOX.get() {
                        if let Ok(mut inbox) = inbox.lock() {
                            if inbox.len() < 1000 {
                                inbox.push_back(message);
                            }
                        }
                    }
                }
            }
            (*context).EFlags |= 0x100;
            return EXCEPTION_CONTINUE_EXECUTION;
        }

        return EXCEPTION_CONTINUE_SEARCH;
    }

    if code == EXCEPTION_SINGLE_STEP {
        (*context).EFlags &= !0x100;
        if !STOPPING.load(Ordering::SeqCst) {
            let send_target = SEND_TARGET.load(Ordering::SeqCst);
            let recv_target = RECV_TARGET.load(Ordering::SeqCst);
            if send_target != 0
                && unsafe { *(send_target as *const u8) } == SEND_ORIG.load(Ordering::SeqCst) as u8
            {
                let _ = write_byte(send_target, 0xCC);
            }
            if recv_target != 0
                && unsafe { *(recv_target as *const u8) } == RECV_ORIG.load(Ordering::SeqCst) as u8
            {
                let _ = write_byte(recv_target, 0xCC);
            }
        }
        return EXCEPTION_CONTINUE_EXECUTION;
    }

    EXCEPTION_CONTINUE_SEARCH
}

fn push_ack(ack: proto::AckMessage) {
    if let Some(acks) = ACKS.get() {
        if let Ok(mut acks) = acks.lock() {
            if acks.len() < 1000 {
                acks.push_back(ack);
            }
        }
    }
}

/// 从发送队列头部取一条消息；队列为空时返回 `None`。
///
/// 这是「是否要借 ctx」的唯一判据：`None` 表示本次断点与发送无关
/// （微信内部截图、转发等流程同样会命中 `GetCoroCtx` 断点），
/// 此时必须立即返回，绝不能进入四步链。
fn pop_first_message() -> Option<Message> {
    QUEUE.get().and_then(|queue| {
        let mut queue = queue.lock().ok()?;
        queue.pop_front()
    })
}

/// 发送失败时把消息放回队头（`attempts + 1`），等下一个断点重试。
fn requeue_front(message: Message) {
    if let Some(queue) = QUEUE.get() {
        if let Ok(mut queue) = queue.lock() {
            queue.push_front(Message {
                attempts: message.attempts + 1,
                ..message
            });
        }
    }
}

/// 借 ctx 失败时记录等待截止时间；超时后回失败 ACK，避免队头永久阻塞。
fn queue_front_after_borrow_failure(mut message: Message) {
    let now = Instant::now();
    let deadline = message
        .borrow_deadline
        .unwrap_or_else(|| now + BORROW_WAIT_TIMEOUT);
    if now >= deadline {
        push_ack(proto::AckMessage {
            id: message.id,
            ok: false,
            status0: 0,
        });
        return;
    }

    message.borrow_deadline = Some(deadline);
    if let Some(queue) = QUEUE.get() {
        if let Ok(mut queue) = queue.lock() {
            queue.push_front(message);
        }
    }
}

struct ActiveGuard;

impl ActiveGuard {
    fn new() -> Self {
        VEH_ACTIVE.fetch_add(1, Ordering::SeqCst);
        ActiveGuard
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        VEH_ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

unsafe fn parse_recv(msg_ctx: *mut c_void) -> Option<proto::RecvMessage> {
    if msg_ctx.is_null() {
        return None;
    }
    let context = msg_ctx as *const u8;
    if !readable(context.add(0x18), 8) {
        return None;
    }
    let object = *(context.add(0x18) as *const *const u8);
    if object.is_null() {
        return None;
    }

    let msg_type = if readable(object.add(0x0C), 4) {
        *(object.add(0x0C) as *const i32)
    } else {
        0
    };
    let timestamp = if readable(object.add(0x150), 8) {
        *(object.add(0x150) as *const u64)
    } else {
        0
    };
    let msg_id = if readable(object.add(0x148), 8) {
        *(object.add(0x148) as *const u64)
    } else {
        0
    };
    let from = read_std_string(object.add(0x018), 1024).unwrap_or_default();
    let content = read_std_string(object.add(0x180), 8192).unwrap_or_default();

    Some(proto::RecvMessage {
        msg_type,
        timestamp,
        msg_id,
        from,
        content,
    })
}

unsafe fn read_std_string(base: *const u8, max: usize) -> Option<Vec<u8>> {
    if !readable(base, 0x20) {
        return None;
    }
    let size = *(base.add(0x10) as *const usize);
    let capacity = *(base.add(0x18) as *const usize);
    if size > 200_000 {
        return None;
    }
    let copy = size.min(max);
    if copy == 0 {
        return Some(Vec::new());
    }
    let data = if capacity > 0x0F {
        *(base as *const *const u8)
    } else {
        base
    };
    if data.is_null() || !readable(data, copy) {
        return None;
    }
    Some(std::slice::from_raw_parts(data, copy).to_vec())
}

fn readable(pointer: *const u8, length: usize) -> bool {
    if pointer.is_null() || (pointer as usize) < 0x10000 {
        return false;
    }
    if length == 0 {
        return true;
    }
    let mut info = std::mem::MaybeUninit::<MEMORY_BASIC_INFORMATION>::zeroed();
    let result = unsafe {
        VirtualQuery(
            pointer as *const c_void,
            info.as_mut_ptr(),
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if result == 0 {
        return false;
    }
    let info = unsafe { info.assume_init() };
    if info.State != MEM_COMMIT || info.Protect & (PAGE_GUARD | PAGE_NOACCESS) != 0 {
        return false;
    }
    let end = (pointer as usize).saturating_add(length);
    let region_end = (info.BaseAddress as usize).saturating_add(info.RegionSize);
    end <= region_end
}

#[repr(C)]
struct Sp {
    p: *mut c_void,
    ctrl: *mut c_void,
}

#[repr(C)]
struct SendVec {
    begin: *mut Sp,
    end: *mut Sp,
}

#[repr(C)]
struct Pair {
    p: *mut c_void,
    c: *mut c_void,
}

/// 用已借到的 ctx 发送一条队列消息（不再重走四步链）。
unsafe fn send_one_with_ctx(base: usize, ctx: *mut c_void, message: &Message) -> bool {
    match message.kind {
        OUT_TEXT => send_text_with_ctx(base, ctx, &message.wxid, &message.payload),
        OUT_IMAGE => send_image_with_ctx(base, ctx, &message.wxid, &message.payload),
        OUT_VIDEO => send_video_with_ctx(base, ctx, &message.wxid, &message.payload),
        _ => false,
    }
}

unsafe fn alloc_message() -> Option<(*mut u8, *mut u8)> {
    let obj = VirtualAlloc(
        std::ptr::null(),
        OBJ_TOTAL + 0x100,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_READWRITE,
    ) as *mut u8;
    let status = VirtualAlloc(
        std::ptr::null(),
        STATUS_SZ + 0x100,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_READWRITE,
    ) as *mut u8;
    if obj.is_null() || status.is_null() {
        return None;
    }
    std::ptr::write_bytes(status, 0xAA, STATUS_SZ + 0x100);
    Some((obj, status))
}

/// 用已借到的 ctx 发送文本。
unsafe fn send_text_with_ctx(base: usize, ctx: *mut c_void, wxid: &[u8], content: &[u8]) -> bool {
    let Some((obj, status)) = alloc_message() else {
        return false;
    };
    let iface = obj.add(IFACE_OFF);
    *(obj.add(0x08) as *mut u32) = 10;
    *(obj.add(0x0C) as *mut u32) = 1;

    let ctor: unsafe extern "system" fn(*mut u8) -> *mut u8 = std::mem::transmute(base + CTOR_RVA);
    ctor(iface);

    *(iface.add(0x118) as *mut i32) = 1;
    *(iface.add(0x11C) as *mut i32) = 0;
    set_str(iface.add(0xB0), wxid);
    set_str(iface.add(0x758), content);

    send_object_with_ctx(base, ctx, obj, iface, status)
}

/// 用已借到的 ctx 发送视频。
unsafe fn send_video_with_ctx(base: usize, ctx: *mut c_void, wxid: &[u8], path: &[u8]) -> bool {
    if !VIDCTOR_OK.load(Ordering::SeqCst) {
        return false;
    }
    let Some((obj, status)) = alloc_message() else {
        return false;
    };
    let iface = obj.add(IFACE_OFF);
    std::ptr::write_bytes(iface, 0, 0x1000);
    *(obj.add(0x08) as *mut u32) = 10;
    *(obj.add(0x0C) as *mut u32) = 1;

    let ctor: unsafe extern "system" fn(*mut u8) -> *mut u8 = std::mem::transmute(base + R_VIDCTOR);
    ctor(iface);

    *(iface.add(0x9C) as *mut u32) = 1;
    *(iface.add(0x118) as *mut u32) = 43;
    *(iface.add(0x11C) as *mut u32) = 0;
    set_str(iface.add(0xB0), wxid);
    let wide_path: Vec<u16> = String::from_utf8_lossy(path).encode_utf16().collect();
    set_wstr(iface.add(0x120), &wide_path);

    send_object_with_ctx(base, ctx, obj, iface, status)
}

/// 用已借到的 ctx 发送图片。
unsafe fn send_image_with_ctx(base: usize, ctx: *mut c_void, wxid: &[u8], path: &[u8]) -> bool {
    if !IMGCTOR_OK.load(Ordering::SeqCst) {
        return false;
    }
    let Some((obj, status)) = alloc_message() else {
        return false;
    };
    let iface = obj.add(IFACE_OFF);
    std::ptr::write_bytes(iface, 0, 0x1000);
    *(obj.add(0x08) as *mut u32) = 10;
    *(obj.add(0x0C) as *mut u32) = 1;

    let ctor: unsafe extern "system" fn(*mut u8) -> *mut u8 = std::mem::transmute(base + R_IMGCTOR);
    ctor(iface);

    // 真实 UI 图片对象：iface+0x9C=1，iface+0x118=3，路径字段是 std::wstring。
    *(iface.add(0x9C) as *mut u32) = 1;
    *(iface.add(0x118) as *mut u32) = 3;
    *(iface.add(0x11C) as *mut u32) = 0;
    set_str(iface.add(0xB0), wxid);
    let wide_path: Vec<u16> = String::from_utf8_lossy(path).encode_utf16().collect();
    set_wstr(iface.add(0x120), &wide_path);

    send_object_with_ctx(base, ctx, obj, iface, status)
}

/// 借协程线程并取到 ctx（四步链的前三步：GetCoroCtx -> GetMsgSvc -> GetMsgCtx）。
/// 一次借用可复用于多条消息 —— 这是「循环排空队列」优化的关键。
/// 调用方必须保证 ctx 在当前断点回调内使用完毕，**不跨断点缓存**（缓存会导致崩溃）。
unsafe fn borrow_ctx(base: usize) -> Option<*mut c_void> {
    let mut coro = Pair {
        p: std::ptr::null_mut(),
        c: std::ptr::null_mut(),
    };
    let p_coro: unsafe extern "system" fn(*mut Pair) = std::mem::transmute(base + R_CORO);
    p_coro(&mut coro);
    if coro.p.is_null() {
        return None;
    }

    let mut svc = Pair {
        p: std::ptr::null_mut(),
        c: std::ptr::null_mut(),
    };
    let p_svc: unsafe extern "system" fn(*mut c_void, *mut Pair) =
        std::mem::transmute(base + R_SVC);
    p_svc(coro.p, &mut svc);
    if svc.p.is_null() {
        return None;
    }

    let mut ctx = Pair {
        p: std::ptr::null_mut(),
        c: std::ptr::null_mut(),
    };
    let p_msg: unsafe extern "system" fn(*mut c_void, *mut Pair) =
        std::mem::transmute(base + R_MSGCTX);
    p_msg(svc.p, &mut ctx);
    if ctx.p.is_null() {
        return None;
    }

    Some(ctx.p)
}

/// 用已借到的 ctx 执行 DoSend（不再重复走四步链）。
unsafe fn send_object_with_ctx(
    base: usize,
    ctx: *mut c_void,
    obj: *mut u8,
    iface: *mut u8,
    status: *mut u8,
) -> bool {
    let mut elem = [Sp {
        p: iface as *mut c_void,
        ctrl: obj as *mut c_void,
    }];
    let mut vec = SendVec {
        begin: elem.as_mut_ptr(),
        end: elem.as_mut_ptr().add(1),
    };

    let p_send: unsafe extern "system" fn(*mut c_void, *mut u8, *mut SendVec, u8) =
        std::mem::transmute(base + R_SEND);
    p_send(ctx, status, &mut vec, 1);
    STATUS0.store(*status as u32, Ordering::SeqCst);
    true
}

unsafe fn set_str(p: *mut u8, value: &[u8]) {
    if value.len() <= 15 {
        std::ptr::write_bytes(p, 0, 0x10);
        std::ptr::copy_nonoverlapping(value.as_ptr(), p, value.len());
        *(p.add(0x10) as *mut usize) = value.len();
        *(p.add(0x18) as *mut usize) = 0x0F;
    } else {
        let buffer = VirtualAlloc(
            std::ptr::null(),
            value.len() + 1,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        ) as *mut u8;
        if buffer.is_null() {
            return;
        }
        std::ptr::copy_nonoverlapping(value.as_ptr(), buffer, value.len());
        *buffer.add(value.len()) = 0;
        *(p as *mut *mut u8) = buffer;
        *(p.add(0x10) as *mut usize) = value.len();
        *(p.add(0x18) as *mut usize) = value.len();
    }
}

unsafe fn set_wstr(p: *mut u8, value: &[u16]) {
    if value.len() <= 7 {
        std::ptr::write_bytes(p, 0, 0x10);
        std::ptr::copy_nonoverlapping(value.as_ptr(), p as *mut u16, value.len());
        *(p.add(0x10) as *mut usize) = value.len();
        *(p.add(0x18) as *mut usize) = 7;
    } else {
        let buffer = VirtualAlloc(
            std::ptr::null(),
            (value.len() + 1) * std::mem::size_of::<u16>(),
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        ) as *mut u16;
        if buffer.is_null() {
            return;
        }
        std::ptr::copy_nonoverlapping(value.as_ptr(), buffer, value.len());
        *buffer.add(value.len()) = 0;
        *(p as *mut *mut u16) = buffer;
        *(p.add(0x10) as *mut usize) = value.len();
        *(p.add(0x18) as *mut usize) = value.len();
    }
}

unsafe fn write_byte(address: usize, value: u8) -> bool {
    let mut old = 0u32;
    if VirtualProtect(
        address as *const c_void,
        1,
        PAGE_EXECUTE_READWRITE,
        &mut old,
    ) == 0
    {
        return false;
    }
    *(address as *mut u8) = value;
    let mut ignored = 0u32;
    let _ = VirtualProtect(address as *const c_void, 1, old, &mut ignored);
    let _ = FlushInstructionCache(GetCurrentProcess(), address as *const c_void, 1);
    true
}

fn module_path(module: HMODULE) -> Option<PathBuf> {
    let mut buffer = [0u16; 1024];
    let length = unsafe { GetModuleFileNameW(module, buffer.as_mut_ptr(), buffer.len() as u32) };
    if length == 0 || length as usize >= buffer.len() {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(
        &buffer[..length as usize],
    )))
}

fn token_from_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_string_lossy();
    stem.strip_prefix("wxmsg_hook_")
        .map(|token| token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 队列测试串行执行，避免多个测试互相清空全局 QUEUE。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 测试专用的队列复位：清空并重新初始化全局队列。
    /// 返回值持有测试锁，直到测试结束。
    fn reset_queue() -> std::sync::MutexGuard<'static, ()> {
        let guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match QUEUE.get() {
            Some(queue) => {
                if let Ok(mut queue) = queue.lock() {
                    queue.clear();
                }
            }
            None => {
                let _ = QUEUE.set(Mutex::new(VecDeque::new()));
            }
        }
        guard
    }

    fn sample(id: u64, attempts: u8) -> Message {
        Message {
            id,
            kind: OUT_TEXT,
            wxid: b"test_wxid".to_vec(),
            payload: b"hello".to_vec(),
            attempts,
            borrow_deadline: None,
        }
    }

    #[test]
    fn queue_front_after_borrow_failure_keeps_attempts() {
        let _test_guard = reset_queue();
        let queue = QUEUE.get().unwrap();
        queue.lock().unwrap().push_back(sample(1, 0));
        queue.lock().unwrap().push_back(sample(2, 1));

        let first = pop_first_message().expect("应该有第一条");
        assert_eq!(first.id, 1);
        assert_eq!(first.attempts, 0);

        // 借 ctx 失败：原样放回队头，并设置等待截止时间
        queue_front_after_borrow_failure(first);
        {
            let guard = queue.lock().unwrap();
            let top = guard.front().unwrap();
            assert_eq!(top.id, 1);
            assert_eq!(top.attempts, 0, "借 ctx 失败不应消耗 attempts");
            assert!(top.borrow_deadline.is_some(), "应记录等待截止时间");
            assert_eq!(guard.len(), 2, "不应丢消息");
        }
    }

    #[test]
    fn expired_borrow_deadline_returns_failure_ack() {
        let _test_guard = reset_queue();
        match ACKS.get() {
            Some(acks) => acks.lock().unwrap().clear(),
            None => {
                let _ = ACKS.set(Mutex::new(VecDeque::new()));
            }
        }

        let mut message = sample(42, 0);
        message.borrow_deadline = Some(Instant::now() - Duration::from_secs(1));
        queue_front_after_borrow_failure(message);

        assert!(
            QUEUE.get().unwrap().lock().unwrap().is_empty(),
            "超时消息不应继续占用队头"
        );
        let acks = ACKS.get().unwrap().lock().unwrap();
        assert_eq!(acks.len(), 1);
        assert_eq!(acks[0].id, 42);
        assert!(!acks[0].ok);
    }

    #[test]
    fn requeue_front_increments_attempts() {
        let _test_guard = reset_queue();
        let queue = QUEUE.get().unwrap();
        queue.lock().unwrap().push_back(sample(9, 1));

        let first = pop_first_message().unwrap();
        requeue_front(first);
        {
            let guard = queue.lock().unwrap();
            let top = guard.front().unwrap();
            assert_eq!(top.id, 9);
            assert_eq!(top.attempts, 2, "发送失败重试应 attempts+1");
        }
    }

    #[test]
    fn pop_first_preserves_fifo_order() {
        let _test_guard = reset_queue();
        let queue = QUEUE.get().unwrap();
        for i in 0..5u64 {
            queue.lock().unwrap().push_back(sample(i, 0));
        }
        let mut ids = Vec::new();
        while let Some(message) = pop_first_message() {
            ids.push(message.id);
        }
        assert_eq!(ids, vec![0, 1, 2, 3, 4], "队列必须保持 FIFO 顺序");
    }

    #[test]
    fn send_guard_resets_sending_flag() {
        SENDING.store(false, Ordering::SeqCst);
        {
            let _guard = SendGuard;
            SENDING.store(true, Ordering::SeqCst);
            assert!(SENDING.load(Ordering::SeqCst));
        }
        // guard drop 后必须复位，即使内部已手动置 true
        assert!(
            !SENDING.load(Ordering::SeqCst),
            "guard drop 后 SENDING 必须复位"
        );
        SENDING.store(false, Ordering::SeqCst);
    }

    #[test]
    fn batch_limit_is_sane() {
        assert!(BATCH_LIMIT >= 1);
        assert!(MAX_RETRIES >= 1);
        assert!(BATCH_LIMIT >= MAX_RETRIES as usize);
    }
}
