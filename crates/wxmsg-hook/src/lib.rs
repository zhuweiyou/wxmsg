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
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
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
const R_WXNEW: usize = 0x776931C;
const R_TASKCTOR: usize = 0x70C34E0;
const R_NETMGR_GLOBAL: usize = 0xBB6B788;
const NETMGR_OFFSET: usize = 0x2C8;
const TASK_SIZE: usize = 0x200;
const TASK_PB_PTR_OFF: usize = 0x180;
const TASK_PB_LEN_OFF: usize = 0x188;
const XML_ENDPOINT: &[u8] = b"/cgi-bin/micromsg-bin/sendappmsg";
/// 4.2.0.53 当前登录会话的 BaseRequest 模板（从真实 sendappmsg 请求抓取）。
/// 首次实现先固定该模板；后续改为从微信运行时缓存动态获取。
const BASE_REQUEST_TEMPLATE: &[u8] = &[
    0x0a, 0x01, 0x00, 0x10, 0xb2, 0xfb, 0xdb, 0xfa, 0x06, 0x1a, 0x10, 0x57, 0x35, 0x36, 0x34,
    0x61, 0x33, 0x34, 0x32, 0x37, 0x38, 0x64, 0x62, 0x65, 0x33, 0x33, 0x66, 0x20, 0xb5, 0xc0,
    0xd0, 0x92, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01, 0x2a, 0x1a, 0x55, 0x6e, 0x69, 0x66, 0x69,
    0x65, 0x64, 0x50, 0x43, 0x57, 0x69, 0x6e, 0x64, 0x6f, 0x77, 0x73, 0x20, 0x31, 0x31, 0x20,
    0x78, 0x38, 0x36, 0x5f, 0x36, 0x34, 0x00,
];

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
const EXPECT_TASKCTOR: &[u8] = &[0x55, 0x56, 0x48, 0x83, 0xEC, 0x48, 0x48, 0x8D];

const OUT_TEXT: u8 = 0;
const OUT_IMAGE: u8 = 1;
const OUT_VIDEO: u8 = 2;
const OUT_XML: u8 = 3;

struct Message {
    id: u64,
    kind: u8,
    wxid: Vec<u8>,
    from_wxid: Vec<u8>,
    payload: Vec<u8>,
    attempts: u8,
}

static HINST: AtomicUsize = AtomicUsize::new(0);
static BASE: AtomicUsize = AtomicUsize::new(0);
static SEND_TARGET: AtomicUsize = AtomicUsize::new(0);
static SEND_ORIG: AtomicU32 = AtomicU32::new(0);
static RECV_TARGET: AtomicUsize = AtomicUsize::new(0);
static RECV_ORIG: AtomicU32 = AtomicU32::new(0);
static BASE_TARGET: AtomicUsize = AtomicUsize::new(0);
static BASE_ORIG: AtomicU32 = AtomicU32::new(0);
static BASE_REQUEST: OnceLock<Mutex<Vec<u8>>> = OnceLock::new();
static STATUS0: AtomicU32 = AtomicU32::new(0);
static IMGCTOR_OK: AtomicBool = AtomicBool::new(false);
static VIDCTOR_OK: AtomicBool = AtomicBool::new(false);
static TASKCTOR_OK: AtomicBool = AtomicBool::new(false);
static XML_TASK_ACTIVE: AtomicBool = AtomicBool::new(false);
static XML_RESPONSE_DONE: AtomicBool = AtomicBool::new(false);
static XML_RESPONSE_RET: AtomicI32 = AtomicI32::new(i32::MIN);
static XML_CALLBACK_VTABLE: AtomicUsize = AtomicUsize::new(0);

static VEH_ACTIVE: AtomicU32 = AtomicU32::new(0);
static SENDING: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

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
    let _ = BASE_REQUEST.set(Mutex::new(Vec::new()));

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

    let task_ctor = base + R_TASKCTOR;
    let task_ok = readable(task_ctor as *const u8, EXPECT_TASKCTOR.len())
        && std::slice::from_raw_parts(task_ctor as *const u8, EXPECT_TASKCTOR.len())
            == EXPECT_TASKCTOR;
    TASKCTOR_OK.store(task_ok, Ordering::SeqCst);

    // 4.2.0.53 的 holder 写入路径尚未可靠定位；暂时不使用
    // mosheng 4.1.10.27 的 0x68F910 地址，避免误 hook 到其他函数。
    // BaseRequest 当前使用真实抓包模板。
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
    let base_target = BASE_TARGET.load(Ordering::SeqCst);
    if base_target != 0 {
        write_byte(base_target, BASE_ORIG.load(Ordering::SeqCst) as u8);
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    while (VEH_ACTIVE.load(Ordering::SeqCst) > 0 || SENDING.load(Ordering::SeqCst))
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    write_byte(send_target, send_orig);
    write_byte(recv_target, recv_orig);
    let base_target = BASE_TARGET.load(Ordering::SeqCst);
    if base_target != 0 {
        write_byte(base_target, BASE_ORIG.load(Ordering::SeqCst) as u8);
    }
    flush_inbox(recv_pipe);
    flush_acks(recv_pipe);
    std::thread::sleep(Duration::from_millis(50));
    RemoveVectoredExceptionHandler(veh);
    let _ = write_frame(recv_pipe, &proto::encode_stopped());
    let _ = CloseHandle(recv_pipe);
    let _ = CloseHandle(send_pipe);
    if XML_TASK_ACTIVE.load(Ordering::SeqCst) {
        // 发过 XML 后 task 的 vtable 仍指向本 DLL；宿主进程退出或请求
        // unload 时不能卸载 DLL，否则微信网络线程会跳进已释放代码。
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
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
                                from_wxid: Vec::new(),
                                payload: message.content,
                                attempts: 0,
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
                                from_wxid: Vec::new(),
                                payload: message.path,
                                attempts: 0,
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
                                from_wxid: Vec::new(),
                                payload: message.path,
                                attempts: 0,
                            });
                        }
                    }
                }
            }
            proto::KIND_SEND_XML => {
                if let Some(message) = proto::decode_send_xml(&payload) {
                    if let Some(queue) = QUEUE.get() {
                        if let Ok(mut queue) = queue.lock() {
                            queue.push_back(Message {
                                id: message.id,
                                kind: OUT_XML,
                                wxid: message.wxid,
                                from_wxid: message.from_wxid,
                                payload: message.xml,
                                attempts: 0,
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
                let message = QUEUE
                    .get()
                    .and_then(|queue| queue.lock().ok().and_then(|mut queue| queue.pop_front()));
                if let Some(message) = message {
                    let base = BASE.load(Ordering::SeqCst);
                    let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        send_one(base, &message)
                    }))
                    .unwrap_or(false);
                    let status0 = STATUS0.load(Ordering::SeqCst) as u8;
                    if ok {
                        push_ack(proto::AckMessage {
                            id: message.id,
                            ok: true,
                            status0,
                        });
                    } else if message.attempts < 3 {
                        if let Some(queue) = QUEUE.get() {
                            if let Ok(mut queue) = queue.lock() {
                                queue.push_front(Message {
                                    attempts: message.attempts + 1,
                                    ..message
                                });
                            }
                        }
                    } else {
                        push_ack(proto::AckMessage {
                            id: message.id,
                            ok: false,
                            status0,
                        });
                    }
                }
                SENDING.store(false, Ordering::SeqCst);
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

        let base_target = BASE_TARGET.load(Ordering::SeqCst);
        if address == base_target && base_target != 0 {
            let _ = write_byte(base_target, BASE_ORIG.load(Ordering::SeqCst) as u8);
            if !STOPPING.load(Ordering::SeqCst) {
                let data = (*context).Rdx as *const u8;
                let length = (*context).R8 as usize;
                if readable(data, length) && length >= 16 && length <= 512 && *data == 0x0A {
                    let field_len = *data.add(1) as usize;
                    if field_len >= 12 && field_len + 2 <= length {
                        let bytes = std::slice::from_raw_parts(data.add(2), field_len).to_vec();
                        if let Some(buffer) = BASE_REQUEST.get() {
                            if let Ok(mut buffer) = buffer.lock() {
                                *buffer = bytes;
                            }
                        }
                        BASE_TARGET.store(0, Ordering::SeqCst);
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
            let base_target = BASE_TARGET.load(Ordering::SeqCst);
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
            if base_target != 0
                && unsafe { *(base_target as *const u8) } == BASE_ORIG.load(Ordering::SeqCst) as u8
            {
                let _ = write_byte(base_target, 0xCC);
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

unsafe fn send_one(base: usize, message: &Message) -> bool {
    match message.kind {
        OUT_TEXT => send_text_one(base, &message.wxid, &message.payload),
        OUT_IMAGE => send_image_one(base, &message.wxid, &message.payload),
        OUT_VIDEO => send_video_one(base, &message.wxid, &message.payload),
        OUT_XML => send_xml_one(base, &message.wxid, &message.from_wxid, &message.payload),
        _ => false,
    }
}

unsafe extern "system" fn xml_task_dtor(task: *mut c_void, _a2: usize, _a3: usize) -> *mut c_void {
    task
}

unsafe extern "system" fn xml_task_serialize(
    task: *mut c_void,
    holder: *mut c_void,
    _a3: usize,
    ok: *mut u8,
    _a5: usize,
) -> u8 {
    if !ok.is_null() {
        *ok = 0;
    }
    if task.is_null() || holder.is_null() {
        return 0;
    }
    let header = task as *mut u8;
    let data = *(header.add(TASK_PB_PTR_OFF) as *const *const u8);
    let length = *(header.add(TASK_PB_LEN_OFF) as *const usize);
    if data.is_null() || length == 0 || length > 4 * 1024 * 1024 {
        return 0;
    }
    let base = BASE.load(Ordering::SeqCst);
    if base == 0 {
        return 0;
    }
    // 按 hook_dump 的 task_serialize 语义：用微信分配器复制 payload，
    // 再直接写入 holder->buffer 的 data/len/cap。
    let wx_new: unsafe extern "system" fn(usize) -> *mut u8 = std::mem::transmute(base + R_WXNEW);
    let copy = wx_new(length + 1);
    if copy.is_null() {
        return 0;
    }
    std::ptr::copy_nonoverlapping(data, copy, length);
    *copy.add(length) = 0;
    let buffer = *(holder as *const *mut u8);
    if buffer.is_null() {
        return 0;
    }
    *(buffer as *mut *mut u8) = copy;
    *(buffer.add(0xC) as *mut u32) = length as u32;
    *(buffer.add(0x14) as *mut u32) = length as u32;
    if !ok.is_null() {
        *ok = 1;
    }
    1
}

unsafe extern "system" fn xml_task_response(_task: *mut c_void, holder: *mut c_void) -> u8 {
    let mut ret = i32::MIN;
    if !holder.is_null() {
        let buffer = *(holder as *const *mut u8);
        if !buffer.is_null() {
            let data = *(buffer as *const *mut u8);
            let size = *(buffer.add(0xC) as *const u32) as usize;
            if !data.is_null() && size > 0 && size <= 1_000_000 {
                ret = parse_base_response_ret(data, size);
            }
        }
    }
    XML_RESPONSE_RET.store(ret, Ordering::SeqCst);
    XML_RESPONSE_DONE.store(true, Ordering::SeqCst);
    1
}

unsafe fn parse_base_response_ret(data: *const u8, len: usize) -> i32 {
    if len < 2 || *data != 0x0A {
        return i32::MIN;
    }
    let body_len = *data.add(1) as usize;
    if body_len == 0 || body_len + 2 > len {
        return i32::MIN;
    }
    let body = data.add(2);
    if *body != 0x08 {
        return i32::MIN;
    }
    let mut value: u64 = 0;
    let mut shift = 0u32;
    let mut index = 1usize;
    while index < body_len {
        let byte = *body.add(index);
        value |= ((byte & 0x7F) as u64) << shift;
        if byte & 0x80 == 0 {
            return value as i32;
        }
        shift += 7;
        index += 1;
    }
    i32::MIN
}

unsafe extern "system" fn xml_task_dummy(
    _a1: *mut c_void,
    _a2: usize,
    _a3: usize,
    _a4: usize,
) -> u64 {
    1
}

unsafe extern "system" fn xml_callback_copy(
    src: *mut u8,
    dst: *mut u8,
    _a3: usize,
    _a4: usize,
) -> *mut u8 {
    if dst.is_null() {
        return dst;
    }
    if !src.is_null() && src != dst {
        std::ptr::copy_nonoverlapping(src, dst, 0x50);
    }
    let vtable = XML_CALLBACK_VTABLE.load(Ordering::SeqCst);
    if vtable != 0 {
        *(dst as *mut usize) = vtable;
    }
    dst
}

unsafe extern "system" fn xml_callback_false(
    _a1: *mut c_void,
    _a2: usize,
    _a3: usize,
    _a4: usize,
) -> u8 {
    0
}

unsafe extern "system" fn xml_callback_noop(
    _a1: *mut c_void,
    _a2: usize,
    _a3: usize,
    _a4: usize,
) -> u8 {
    0
}

fn pb_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(((value & 0x7F) as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn pb_tag(out: &mut Vec<u8>, field: u32, wire: u32) {
    pb_varint(out, ((field as u64) << 3) | wire as u64);
}

fn pb_string(out: &mut Vec<u8>, field: u32, value: &[u8]) {
    pb_tag(out, field, 2);
    pb_varint(out, value.len() as u64);
    out.extend_from_slice(value);
}

fn pb_varint_field(out: &mut Vec<u8>, field: u32, value: u64) {
    pb_tag(out, field, 0);
    pb_varint(out, value);
}

fn appmsg_xml_type(xml: &[u8]) -> u32 {
    let text = String::from_utf8_lossy(xml);
    let Some(start) = text.find("<type>") else {
        return 5;
    };
    let rest = &text[start + 6..];
    let Some(end) = rest.find("</type>") else {
        return 5;
    };
    rest[..end].trim().parse().unwrap_or(5)
}

fn normalize_appmsg_xml(xml: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(xml);
    let Some(start) = text.find("<appmsg") else {
        return xml.to_vec();
    };
    let Some(end) = text.rfind("</appmsg>") else {
        return xml.to_vec();
    };
    text[start..end + "</appmsg>".len()].as_bytes().to_vec()
}

fn build_appmsg_pb(
    from_wxid: &[u8],
    to_wxid: &[u8],
    xml: &[u8],
    app_type: u32,
    base_request: &[u8],
) -> Vec<u8> {
    let xml = normalize_appmsg_xml(xml);
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let thread_id = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    let client_msg_id = format!("{timestamp}{thread_id}");

    let mut appmsg = Vec::new();
    pb_string(&mut appmsg, 1, from_wxid);
    pb_string(&mut appmsg, 2, b"");
    pb_varint_field(&mut appmsg, 3, 0);
    pb_string(&mut appmsg, 4, to_wxid);
    pb_varint_field(&mut appmsg, 5, app_type as u64);
    pb_string(&mut appmsg, 6, &xml);
    pb_varint_field(&mut appmsg, 7, timestamp);
    pb_string(&mut appmsg, 8, client_msg_id.as_bytes());
    pb_varint_field(&mut appmsg, 10, 1);
    pb_string(
        &mut appmsg,
        12,
        b"<msgsource><bizflag>0</bizflag></msgsource>",
    );
    pb_string(&mut appmsg, 13, b"");
    pb_string(&mut appmsg, 14, b"");
    pb_string(&mut appmsg, 15, b"");

    let mut request = Vec::new();
    pb_string(&mut request, 1, base_request);
    pb_string(&mut request, 2, &appmsg);
    pb_string(&mut request, 5, b"");
    pb_varint_field(&mut request, 9, 0);
    pb_varint_field(&mut request, 10, 0);
    pb_varint_field(&mut request, 11, 2);
    request
}

unsafe fn send_xml_one(base: usize, wxid: &[u8], from_wxid: &[u8], xml: &[u8]) -> bool {
    if !TASKCTOR_OK.load(Ordering::SeqCst)
        || wxid.is_empty()
        || from_wxid.is_empty()
        || xml.is_empty()
    {
        return false;
    }
    let base_request = BASE_REQUEST
        .get()
        .and_then(|buffer| buffer.lock().ok().map(|buffer| buffer.clone()))
        .filter(|buffer| buffer.len() >= 12)
        .unwrap_or_else(|| BASE_REQUEST_TEMPLATE.to_vec());
    let request = build_appmsg_pb(from_wxid, wxid, xml, appmsg_xml_type(xml), &base_request);
    if request.is_empty() || request.len() > 4 * 1024 * 1024 {
        return false;
    }

    let request_copy = VirtualAlloc(
        std::ptr::null(),
        request.len(),
        MEM_COMMIT | MEM_RESERVE,
        PAGE_READWRITE,
    ) as *mut u8;
    if request_copy.is_null() {
        return false;
    }
    std::ptr::copy_nonoverlapping(request.as_ptr(), request_copy, request.len());

    let wx_new: unsafe extern "system" fn(usize) -> *mut u8 = std::mem::transmute(base + R_WXNEW);
    let task = wx_new(TASK_SIZE);
    if task.is_null() {
        return false;
    }
    std::ptr::write_bytes(task, 0, TASK_SIZE);

    let task_info = wx_new(0x50);
    if task_info.is_null() {
        return false;
    }
    std::ptr::write_bytes(task_info, 0, 0x50);

    let endpoint = VirtualAlloc(
        std::ptr::null(),
        0x40,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_READWRITE,
    ) as *mut u8;
    if endpoint.is_null() {
        return false;
    }
    std::ptr::copy_nonoverlapping(XML_ENDPOINT.as_ptr(), endpoint, XML_ENDPOINT.len());
    *endpoint.add(XML_ENDPOINT.len()) = 0;

    *task_info = 0xDE;
    *(task_info.add(0x0C) as *mut u32) = 1;
    *(task_info.add(0x10) as *mut u32) = 0xDE;
    *(task_info.add(0x14) as *mut u32) = 0;
    *(task_info.add(0x18) as *mut *mut u8) = endpoint;
    *(task_info.add(0x28) as *mut u64) = XML_ENDPOINT.len() as u64;
    *(task_info.add(0x30) as *mut u64) = 0x2F;
    *(task_info.add(0x38) as *mut u8) = 0;

    let task_ctor: unsafe extern "system" fn(*mut u8, *mut u8) =
        std::mem::transmute(base + R_TASKCTOR);
    task_ctor(task, task_info);

    // 以千寻 4.2.0.53 hook_dump 的 cgi_send 为准（不是 4.1.10.27 的布局）：
    // task+0x98 -> task+0xA8 的 callback holder，task vtable 共 16 槽。
    *(task.add(0x98) as *mut *mut u8) = task.add(0xA8);
    let callback_vtable = VirtualAlloc(
        std::ptr::null(),
        0x30,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_READWRITE,
    ) as *mut usize;
    if callback_vtable.is_null() {
        STATUS0.store(0xE8, Ordering::SeqCst);
        return false;
    }
    for index in 0..6 {
        let target = match index {
            0 | 1 => xml_callback_copy as *const () as usize,
            2 | 3 => xml_callback_false as *const () as usize,
            _ => xml_callback_noop as *const () as usize,
        };
        *callback_vtable.add(index) = target;
    }
    XML_CALLBACK_VTABLE.store(callback_vtable as usize, Ordering::SeqCst);
    *(task.add(0xA8) as *mut usize) = callback_vtable as usize;

    *(task.add(TASK_PB_PTR_OFF) as *mut *mut u8) = request_copy;
    *(task.add(TASK_PB_LEN_OFF) as *mut usize) = request.len();

    // 千寻 task vtable：0=dtor, 1=serialize, 2=response, 3..15=dummy
    let vtable = VirtualAlloc(
        std::ptr::null(),
        0x80,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_READWRITE,
    ) as *mut usize;
    if vtable.is_null() {
        STATUS0.store(0xE1, Ordering::SeqCst);
        return false;
    }
    for index in 0..16 {
        *vtable.add(index) = xml_task_dummy as *const () as usize;
    }
    *vtable = xml_task_dtor as *const () as usize;
    *vtable.add(1) = xml_task_serialize as *const () as usize;
    *vtable.add(2) = xml_task_response as *const () as usize;
    *(task as *mut usize) = vtable as usize;

    // 对应千寻 cgi_send 的 0x733AA550：
    // context = base+0xD3D8B0(); set_path(context, [task+8], path)
    let get_context: unsafe extern "system" fn() -> *mut u8 =
        std::mem::transmute(base + 0xD3D8B0);
    let context = get_context();
    if !context.is_null() {
        let set_path: unsafe extern "system" fn(*mut u8, u32, *mut u8) =
            std::mem::transmute(base + 0xD3DC50);
        set_path(context, *(task.add(8) as *const u32), endpoint);
    }

    let global = *((base + R_NETMGR_GLOBAL) as *const *mut u8);
    if global.is_null() || !readable(global, 0x400) {
        STATUS0.store(0xE4, Ordering::SeqCst);
        return false;
    }
    let manager = *(global.add(NETMGR_OFFSET) as *const *mut u8);
    if manager.is_null() || !readable(manager, 0x40) {
        STATUS0.store(0xE5, Ordering::SeqCst);
        return false;
    }
    let manager_vtable = *(manager as *const *mut usize);
    if manager_vtable.is_null() || !readable(manager_vtable as *const u8, 0x40) {
        STATUS0.store(0xE6, Ordering::SeqCst);
        return false;
    }
    let dispatch = *((manager_vtable as *const u8).add(0x28) as *const usize);
    if dispatch == 0 {
        STATUS0.store(0xE7, Ordering::SeqCst);
        return false;
    }
    let dispatch_fn: unsafe extern "system" fn(*mut u8, *mut u8) -> usize =
        std::mem::transmute(dispatch);
    XML_TASK_ACTIVE.store(true, Ordering::SeqCst);
    XML_RESPONSE_DONE.store(false, Ordering::SeqCst);
    XML_RESPONSE_RET.store(i32::MIN, Ordering::SeqCst);
    dispatch_fn(manager, task);

    let deadline = Instant::now() + Duration::from_secs(5);
    while !XML_RESPONSE_DONE.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    if XML_RESPONSE_DONE.load(Ordering::SeqCst) {
        let ret = XML_RESPONSE_RET.load(Ordering::SeqCst);
        STATUS0.store((ret as u8) as u32, Ordering::SeqCst);
    } else {
        STATUS0.store(0xFF, Ordering::SeqCst);
    }
    true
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

unsafe fn send_text_one(base: usize, wxid: &[u8], content: &[u8]) -> bool {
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

    send_object(base, obj, iface, status)
}

unsafe fn send_video_one(base: usize, wxid: &[u8], path: &[u8]) -> bool {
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

    send_object(base, obj, iface, status)
}

unsafe fn send_image_one(base: usize, wxid: &[u8], path: &[u8]) -> bool {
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

    send_object(base, obj, iface, status)
}

unsafe fn send_object(base: usize, obj: *mut u8, iface: *mut u8, status: *mut u8) -> bool {
    let mut elem = [Sp {
        p: iface as *mut c_void,
        ctrl: obj as *mut c_void,
    }];
    let mut vec = SendVec {
        begin: elem.as_mut_ptr(),
        end: elem.as_mut_ptr().add(1),
    };

    let mut coro = Pair {
        p: std::ptr::null_mut(),
        c: std::ptr::null_mut(),
    };
    let p_coro: unsafe extern "system" fn(*mut Pair) = std::mem::transmute(base + R_CORO);
    p_coro(&mut coro);
    if coro.p.is_null() {
        return false;
    }

    let mut svc = Pair {
        p: std::ptr::null_mut(),
        c: std::ptr::null_mut(),
    };
    let p_svc: unsafe extern "system" fn(*mut c_void, *mut Pair) =
        std::mem::transmute(base + R_SVC);
    p_svc(coro.p, &mut svc);
    if svc.p.is_null() {
        return false;
    }

    let mut ctx = Pair {
        p: std::ptr::null_mut(),
        c: std::ptr::null_mut(),
    };
    let p_msg: unsafe extern "system" fn(*mut c_void, *mut Pair) =
        std::mem::transmute(base + R_MSGCTX);
    p_msg(svc.p, &mut ctx);
    if ctx.p.is_null() {
        return false;
    }

    let p_send: unsafe extern "system" fn(*mut c_void, *mut u8, *mut SendVec, u8) =
        std::mem::transmute(base + R_SEND);
    p_send(ctx.p, status, &mut vec, 1);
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
