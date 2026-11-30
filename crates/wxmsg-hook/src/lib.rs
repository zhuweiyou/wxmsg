//! 注入到 Weixin.exe 的 Hook DLL（命名管道版）。
//!
//! 发送：INT3 截获 GetCoroCtx，在微信协程线程上走
//! GetCoroCtx -> GetMsgSvc -> GetMsgCtx -> DoSend。
//! 接收：INT3 截获 DoAddMsg，从 RSI 指向的消息上下文读取发送人/内容。
//!
//! 与宿主通过两个命名管道通信（名字由 DLL 文件名里的 token 推导），
//! 不写任何消息文件。收到 stop 帧后恢复原始字节、移除 VEH 并自行卸载。

#![allow(non_snake_case)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{c_char, c_int, c_void, OsString};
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

mod sqlite;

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

struct Message {
    id: u64,
    kind: u8,
    wxid: Vec<u8>,
    payload: Vec<u8>,
    attempts: u8,
}

static HINST: AtomicUsize = AtomicUsize::new(0);
static BASE: AtomicUsize = AtomicUsize::new(0);
static SEND_TARGET: AtomicUsize = AtomicUsize::new(0);
static SEND_ORIG: AtomicU32 = AtomicU32::new(0);
static RECV_TARGET: AtomicUsize = AtomicUsize::new(0);
static RECV_ORIG: AtomicU32 = AtomicU32::new(0);
static SQL_PREPARE_TARGET: AtomicUsize = AtomicUsize::new(0);
static SQL_PREPARE_ORIG: AtomicU32 = AtomicU32::new(0);
static SQL_BREAK_HITS: AtomicUsize = AtomicUsize::new(0);
static SQL_API_TABLE: AtomicUsize = AtomicUsize::new(0);
static SQL_PREPARE_V1_ORIG: AtomicUsize = AtomicUsize::new(0);
static SQL_PREPARE_V2_ORIG: AtomicUsize = AtomicUsize::new(0);
static SQL_PREPARE_V3_ORIG: AtomicUsize = AtomicUsize::new(0);
static SQL_STEP_ORIG: AtomicUsize = AtomicUsize::new(0);
static SQL_DB_HANDLE_FN: AtomicUsize = AtomicUsize::new(0);
static SQL_OPEN_TARGET: AtomicUsize = AtomicUsize::new(0);
static SQL_OPEN_ORIG: AtomicU32 = AtomicU32::new(0);
static SQL_OPEN_RETURN_TARGET: AtomicUsize = AtomicUsize::new(0);
static SQL_OPEN_RETURN_ORIG: AtomicU32 = AtomicU32::new(0);
static SQL_OPEN_DB_PTR: AtomicUsize = AtomicUsize::new(0);
static SQL_CONTACT_HANDLE: AtomicUsize = AtomicUsize::new(0);
static SQL_DB_HANDLES: OnceLock<Mutex<Vec<usize>>> = OnceLock::new();
static CONTACT_CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
static RESULT_PIPE: AtomicUsize = AtomicUsize::new(0);
static QUERY_REQUEST: OnceLock<Mutex<Option<proto::QueryDbMessage>>> = OnceLock::new();
static STATUS0: AtomicU32 = AtomicU32::new(0);
static IMGCTOR_OK: AtomicBool = AtomicBool::new(false);
static VIDCTOR_OK: AtomicBool = AtomicBool::new(false);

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
    let _ = QUERY_REQUEST.set(Mutex::new(None));
    let _ = SQL_DB_HANDLES.set(Mutex::new(Vec::new()));
    let _ = CONTACT_CACHE.set(Mutex::new(HashMap::new()));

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
    // 4.2.0.53 的 SQLite API 表 hook 尚未在隔离环境通过安全验证；
    // 默认关闭，避免错误函数指针导致微信崩溃。
    // install_sqlite_table_hooks(base);
    // 4.2.0.53 的 SQLite prepare 断点在主微信实测会导致 BEX64；
    // 永久默认关闭，后续只在隔离微信实例中验证。
    let sql_target = base + sqlite::SQLITE_PREPARE;
    if false && readable(sql_target as *const u8, 1) {
        let original = *(sql_target as *const u8);
        if write_byte(sql_target, 0xCC) {
            SQL_PREPARE_TARGET.store(sql_target, Ordering::SeqCst);
            SQL_PREPARE_ORIG.store(original as u32, Ordering::SeqCst);
        }
    }
    let open_target = base + sqlite::SQLITE_OPEN_V2;
    // open_v2 句柄捕获代码保留，但默认不启用：必须先有隔离微信实例验证
    // 返回地址断点和 SQLCipher 句柄生命周期。
    if false && readable(open_target as *const u8, 1) {
        let original = *(open_target as *const u8);
        if write_byte(open_target, 0xCC) {
            SQL_OPEN_TARGET.store(open_target, Ordering::SeqCst);
            SQL_OPEN_ORIG.store(original as u32, Ordering::SeqCst);
        }
    }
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

    // SQLite prepare 钩子暂不启用：4.2.0.53 的函数地址尚未通过安全验证，
    // 错误地址会直接把微信打崩。当前查询请求只走只读 open 回退，失败则返回错误。
    RESULT_PIPE.store(recv_pipe as usize, Ordering::SeqCst);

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
    restore_sqlite_table_hooks();
    write_byte(send_target, send_orig);
    write_byte(recv_target, recv_orig);
    let sql_target = SQL_PREPARE_TARGET.load(Ordering::SeqCst);
    if sql_target != 0 {
        write_byte(sql_target, SQL_PREPARE_ORIG.load(Ordering::SeqCst) as u8);
    }
    let open_target = SQL_OPEN_TARGET.load(Ordering::SeqCst);
    if open_target != 0 {
        write_byte(open_target, SQL_OPEN_ORIG.load(Ordering::SeqCst) as u8);
    }
    let open_return = SQL_OPEN_RETURN_TARGET.load(Ordering::SeqCst);
    if open_return != 0 {
        write_byte(open_return, SQL_OPEN_RETURN_ORIG.load(Ordering::SeqCst) as u8);
    }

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
                            });
                        }
                    }
                }
            }
            proto::KIND_QUERY_DB => {
                if let Some(message) = proto::decode_query_db(&payload) {
                    if let Some(request) = QUERY_REQUEST.get() {
                        if let Ok(mut request) = request.lock() {
                            *request = Some(message);
                        }
                    }
                    unsafe {
                        run_pending_query(std::ptr::null_mut(), false);
                    }
                }
            }
            proto::KIND_QUERY_CONTACT => {
                if let Some(message) = proto::decode_contact_query(&payload) {
                    let wxid = String::from_utf8_lossy(&message.wxid).into_owned();
                    let cached = CONTACT_CACHE
                        .get()
                        .and_then(|cache| cache.lock().ok().and_then(|cache| cache.get(&wxid).cloned()));
                    let (ok, json) = match cached {
                        Some(json) => (true, json),
                        None => (
                            false,
                            format!(
                                "{{\"error\":\"contact cache miss\",\"wxid\":\"{}\"}}",
                                json_escape(&wxid)
                            ),
                        ),
                    };
                    let response = proto::ContactResultMessage {
                        id: message.id,
                        ok,
                        json: json.into_bytes(),
                    };
                    if let Some(pipe) = Some(RESULT_PIPE.load(Ordering::SeqCst) as HANDLE) {
                        if !pipe.is_null() {
                            let _ = write_frame(pipe, &proto::encode_contact_result(&response));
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

        let sql_target = SQL_PREPARE_TARGET.load(Ordering::SeqCst);
        if address == sql_target && sql_target != 0 {
            SQL_BREAK_HITS.fetch_add(1, Ordering::SeqCst);
            let db = (*context).Rcx as usize;
            if db != 0 {
                if let Some(handles) = SQL_DB_HANDLES.get() {
                    if let Ok(mut handles) = handles.lock() {
                        if handles.len() < 32 && !handles.contains(&db) {
                            handles.push(db);
                        }
                    }
                }
            }
            let _ = write_byte(sql_target, SQL_PREPARE_ORIG.load(Ordering::SeqCst) as u8);
            if !STOPPING.load(Ordering::SeqCst) {
                run_pending_query(db as *mut c_void, true);
            }
            (*context).EFlags |= 0x100;
            return EXCEPTION_CONTINUE_EXECUTION;
        }

        let open_target = SQL_OPEN_TARGET.load(Ordering::SeqCst);
        if address == open_target && open_target != 0 {
            let _ = write_byte(open_target, SQL_OPEN_ORIG.load(Ordering::SeqCst) as u8);
            let filename = (*context).Rcx as *const u8;
            if !filename.is_null() && readable(filename, 1) {
                let mut length = 0usize;
                while length < 260 && readable(filename.add(length), 1) && *filename.add(length) != 0
                {
                    length += 1;
                }
                if length > 0 {
                    let path = std::slice::from_raw_parts(filename, length);
                    let lower = String::from_utf8_lossy(path).to_ascii_lowercase();
                    if lower.contains("contact.db") || lower.contains("micromsg.db") {
                        let return_address = *((*context).Rsp as *const usize);
                        if return_address != 0 && readable(return_address as *const u8, 1) {
                            let original = *(return_address as *const u8);
                            if write_byte(return_address, 0xCC) {
                                SQL_OPEN_RETURN_TARGET.store(return_address, Ordering::SeqCst);
                                SQL_OPEN_RETURN_ORIG.store(original as u32, Ordering::SeqCst);
                                SQL_OPEN_DB_PTR.store((*context).Rdx as usize, Ordering::SeqCst);
                            }
                        }
                    }
                }
            }
            return EXCEPTION_CONTINUE_EXECUTION;
        }

        let open_return = SQL_OPEN_RETURN_TARGET.load(Ordering::SeqCst);
        if address == open_return && open_return != 0 {
            let _ = write_byte(open_return, SQL_OPEN_RETURN_ORIG.load(Ordering::SeqCst) as u8);
            let db_ptr = SQL_OPEN_DB_PTR.load(Ordering::SeqCst) as *const *mut c_void;
            if !db_ptr.is_null() && readable(db_ptr as *const u8, std::mem::size_of::<usize>()) {
                let db = *db_ptr;
                if !db.is_null() {
                    SQL_CONTACT_HANDLE.store(db as usize, Ordering::SeqCst);
                }
            }
            SQL_OPEN_RETURN_TARGET.store(0, Ordering::SeqCst);
            SQL_OPEN_DB_PTR.store(0, Ordering::SeqCst);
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
            let sql_target = SQL_PREPARE_TARGET.load(Ordering::SeqCst);
            if sql_target != 0
                && unsafe { *(sql_target as *const u8) }
                    == SQL_PREPARE_ORIG.load(Ordering::SeqCst) as u8
            {
                let _ = write_byte(sql_target, 0xCC);
            }
            let open_target = SQL_OPEN_TARGET.load(Ordering::SeqCst);
            if open_target != 0
                && unsafe { *(open_target as *const u8) }
                    == SQL_OPEN_ORIG.load(Ordering::SeqCst) as u8
            {
                let _ = write_byte(open_target, 0xCC);
            }
        }
        return EXCEPTION_CONTINUE_EXECUTION;
    }

    EXCEPTION_CONTINUE_SEARCH
}

unsafe extern "system" fn sqlite_prepare_v3_hook(
    db: *mut c_void,
    sql: *const c_char,
    n_byte: c_int,
    flags: u32,
    stmt: *mut *mut c_void,
    tail: *mut *const c_char,
) -> c_int {
    let original = SQL_PREPARE_V3_ORIG.load(Ordering::SeqCst);
    if original == 0 {
        return 1;
    }
    let f: unsafe extern "system" fn(
        *mut c_void,
        *const c_char,
        c_int,
        u32,
        *mut *mut c_void,
        *mut *const c_char,
    ) -> c_int = std::mem::transmute(original);
    let rc = f(db, sql, n_byte, flags, stmt, tail);
    if !STOPPING.load(Ordering::SeqCst) {
        run_pending_query(db, false);
    }
    rc
}

unsafe extern "system" fn sqlite_prepare_v2_hook(
    db: *mut c_void,
    sql: *const c_char,
    n_byte: c_int,
    stmt: *mut *mut c_void,
    tail: *mut *const c_char,
) -> c_int {
    let original = SQL_PREPARE_V2_ORIG.load(Ordering::SeqCst);
    if original == 0 {
        return 1;
    }
    let f: unsafe extern "system" fn(
        *mut c_void,
        *const c_char,
        c_int,
        *mut *mut c_void,
        *mut *const c_char,
    ) -> c_int = std::mem::transmute(original);
    let rc = f(db, sql, n_byte, stmt, tail);
    if !STOPPING.load(Ordering::SeqCst) {
        run_pending_query(db, false);
    }
    rc
}

unsafe extern "system" fn sqlite_prepare_v1_hook(
    db: *mut c_void,
    sql: *const c_char,
    n_byte: c_int,
    stmt: *mut *mut c_void,
    tail: *mut *const c_char,
) -> c_int {
    let original = SQL_PREPARE_V1_ORIG.load(Ordering::SeqCst);
    if original == 0 {
        return 1;
    }
    let f: unsafe extern "system" fn(
        *mut c_void,
        *const c_char,
        c_int,
        *mut *mut c_void,
        *mut *const c_char,
    ) -> c_int = std::mem::transmute(original);
    let rc = f(db, sql, n_byte, stmt, tail);
    if !STOPPING.load(Ordering::SeqCst) {
        run_pending_query(db, false);
    }
    rc
}

unsafe extern "system" fn sqlite_step_hook(stmt: *mut c_void) -> c_int {
    let original = SQL_STEP_ORIG.load(Ordering::SeqCst);
    if original == 0 {
        return 1;
    }
    let f: unsafe extern "system" fn(*mut c_void) -> c_int = std::mem::transmute(original);
    let rc = f(stmt);
    let db_handle_fn = SQL_DB_HANDLE_FN.load(Ordering::SeqCst);
    if db_handle_fn != 0 {
        let get_db: unsafe extern "system" fn(*mut c_void) -> *mut c_void =
            std::mem::transmute(db_handle_fn);
        let db = get_db(stmt);
        if !db.is_null() && !STOPPING.load(Ordering::SeqCst) {
            run_pending_query(db, false);
        }
    }
    rc
}

unsafe fn write_api_entry(table: usize, index: usize, value: usize) -> bool {
    let slot = (table + index * std::mem::size_of::<usize>()) as *mut usize;
    let mut old = 0u32;
    if VirtualProtect(
        slot as *const c_void,
        std::mem::size_of::<usize>(),
        PAGE_READWRITE,
        &mut old,
    ) == 0
    {
        return false;
    }
    *slot = value;
    let mut ignored = 0u32;
    let _ = VirtualProtect(
        slot as *const c_void,
        std::mem::size_of::<usize>(),
        old,
        &mut ignored,
    );
    true
}

unsafe fn install_sqlite_table_hooks(base: usize) {
    let table = base + crate::sqlite::API_ROUTINES_RVA;
    if !readable(table as *const u8, 0x800) {
        return;
    }
    SQL_API_TABLE.store(table, Ordering::SeqCst);

    let entries = [
        (
            crate::sqlite::API_INDEX_PREPARE,
            &SQL_PREPARE_V1_ORIG,
            sqlite_prepare_v1_hook as *const () as usize,
        ),
        (
            crate::sqlite::API_INDEX_PREPARE_V2,
            &SQL_PREPARE_V2_ORIG,
            sqlite_prepare_v2_hook as *const () as usize,
        ),
        (
            crate::sqlite::API_INDEX_PREPARE_V3,
            &SQL_PREPARE_V3_ORIG,
            sqlite_prepare_v3_hook as *const () as usize,
        ),
        (
            crate::sqlite::API_INDEX_STEP,
            &SQL_STEP_ORIG,
            sqlite_step_hook as *const () as usize,
        ),
    ];
    for (index, original_slot, hook) in entries {
        let slot = (table + index * std::mem::size_of::<usize>()) as *const usize;
        let original = *slot;
        if original == 0 {
            continue;
        }
        original_slot.store(original, Ordering::SeqCst);
        if !write_api_entry(table, index, hook) {
            original_slot.store(0, Ordering::SeqCst);
        }
    }
    let db_handle_slot =
        (table + crate::sqlite::API_INDEX_DB_HANDLE * std::mem::size_of::<usize>()) as *const usize;
    SQL_DB_HANDLE_FN.store(*db_handle_slot, Ordering::SeqCst);
}

unsafe fn restore_sqlite_table_hooks() {
    let table = SQL_API_TABLE.load(Ordering::SeqCst);
    if table == 0 {
        return;
    }
    let entries = [
        (crate::sqlite::API_INDEX_PREPARE, SQL_PREPARE_V1_ORIG.load(Ordering::SeqCst)),
        (crate::sqlite::API_INDEX_PREPARE_V2, SQL_PREPARE_V2_ORIG.load(Ordering::SeqCst)),
        (crate::sqlite::API_INDEX_PREPARE_V3, SQL_PREPARE_V3_ORIG.load(Ordering::SeqCst)),
        (crate::sqlite::API_INDEX_STEP, SQL_STEP_ORIG.load(Ordering::SeqCst)),
    ];
    for (index, original) in entries {
        if original != 0 {
            let _ = write_api_entry(table, index, original);
        }
    }
    SQL_API_TABLE.store(0, Ordering::SeqCst);
}

unsafe fn run_pending_query(db: *mut c_void, from_veh: bool) {
    let sql_target = SQL_PREPARE_TARGET.load(Ordering::SeqCst);
    let sql_orig = SQL_PREPARE_ORIG.load(Ordering::SeqCst) as u8;
    if sql_target != 0 && *(sql_target as *const u8) == 0xCC {
        let _ = write_byte(sql_target, sql_orig);
    }
    let result = run_pending_query_inner(db);
    if !from_veh && sql_target != 0 {
        let _ = write_byte(sql_target, 0xCC);
    }
    let _ = result;
}

unsafe fn run_pending_query_inner(db: *mut c_void) -> bool {
    let Some(request) = QUERY_REQUEST
        .get()
        .and_then(|request| request.lock().ok().and_then(|request| request.clone()))
    else {
        return false;
    };
    let base = BASE.load(Ordering::SeqCst);
    let Some(api) = crate::sqlite::SqliteApi::from_base(base) else {
        return false;
    };
    let mut active_db = db;
    if active_db.is_null() {
        let captured = SQL_CONTACT_HANDLE.load(Ordering::SeqCst);
        if captured != 0 {
            active_db = captured as *mut c_void;
        }
    }
    let probe_sql =
        "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('contact','chat_room')";
    let mut open_error = String::new();
    let mut probe_error = String::new();
    let mut probe = if active_db.is_null() {
        Err("null db".to_string())
    } else {
        match api.query(active_db, probe_sql) {
            Ok(rows) => Ok(rows),
            Err(error) => {
                probe_error = error;
                Err("probe failed".to_string())
            }
        }
    };
    if probe.as_ref().map(|rows| rows.is_empty()).unwrap_or(true) {
        let handles = SQL_DB_HANDLES
            .get()
            .and_then(|handles| handles.lock().ok().map(|handles| handles.clone()))
            .unwrap_or_default();
        for handle in handles {
            if handle == 0 || handle == active_db as usize {
                continue;
            }
            if let Ok(rows) = api.query(handle as *mut c_void, probe_sql) {
                if !rows.is_empty() {
                    active_db = handle as *mut c_void;
                    probe = Ok(rows);
                    break;
                }
            }
        }
    }
    let probe = match probe {
        Ok(rows) if !rows.is_empty() => rows,
        _ => {
            if let Some(request_slot) = QUERY_REQUEST.get() {
                if let Ok(mut request_slot) = request_slot.lock() {
                    let _ = request_slot.take();
                }
            }
            let detail = if !open_error.is_empty() {
                open_error
            } else if !probe_error.is_empty() {
                probe_error
            } else {
                "no contact/chat_room sqlite handle available".to_string()
            };
            let detail = format!(
                "{} (prepare_hits={}, prepare_target={:#x})",
                detail,
                SQL_BREAK_HITS.load(Ordering::SeqCst),
                SQL_PREPARE_TARGET.load(Ordering::SeqCst)
            );
            let response = proto::QueryDbResult {
                id: request.id,
                ok: false,
                json: format!("{{\"error\":\"{}\"}}", json_escape(&detail)).into_bytes(),
            };
            let pipe = RESULT_PIPE.load(Ordering::SeqCst) as HANDLE;
            if !pipe.is_null() {
                let _ = write_frame(pipe, &proto::encode_query_result(&response));
            }
            return false;
        }
    };
    drop(probe);
    let sql = String::from_utf8_lossy(&request.sql).into_owned();
    let result = api.query(active_db, &sql);
    let (ok, json) = match result {
        Ok(rows) => (true, rows_to_json(&rows)),
        Err(error) => (false, format!("{{\"error\":\"{}\"}}", json_escape(&error))),
    };
    if let Some(request_slot) = QUERY_REQUEST.get() {
        if let Ok(mut request_slot) = request_slot.lock() {
            let _ = request_slot.take();
        }
    }
    let response = proto::QueryDbResult {
        id: request.id,
        ok,
        json: json.into_bytes(),
    };
    let pipe = RESULT_PIPE.load(Ordering::SeqCst) as HANDLE;
    if !pipe.is_null() {
        let _ = write_frame(pipe, &proto::encode_query_result(&response));
    }
    true
}

fn find_contact_db() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("WXMSG_CONTACT_DB") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let home = std::env::var_os("USERPROFILE")?;
    let root = PathBuf::from(home).join("xwechat_files");
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let candidate = entry.path().join("db_storage").join("contact").join("contact.db");
        if !candidate.is_file() {
            continue;
        }
        let modified = std::fs::metadata(&candidate)
            .and_then(|metadata| metadata.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().map(|(time, _)| modified > *time).unwrap_or(true) {
            best = Some((modified, candidate));
        }
    }
    best.map(|(_, path)| path)
}

fn rows_to_json(rows: &[BTreeMap<String, String>]) -> String {
    let mut out = String::from("[");
    for (row_index, row) in rows.iter().enumerate() {
        if row_index > 0 {
            out.push(',');
        }
        out.push('{');
        for (column_index, (name, value)) in row.iter().enumerate() {
            if column_index > 0 {
                out.push(',');
            }
            out.push('"');
            out.push_str(&json_escape(name));
            out.push_str("\":\"");
            out.push_str(&json_escape(value));
            out.push('"');
        }
        out.push('}');
    }
    out.push(']');
    out
}

fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 8);
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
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
