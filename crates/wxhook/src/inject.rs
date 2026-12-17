//! wxhook 注入核心（GUI 内置，无外部 exe 依赖）
//!
//! 注入流程（复刻官方 `Wxhook微信注入器x64`）：
//!   1. CreateProcessW(Weixin.exe, CREATE_SUSPENDED)      挂起创建微信
//!   2. CreateFileMappingW("Local\DllHook_StartupParams_v1") + MapViewOfFile
//!       写启动参数 JSON（DHK1 魔数头 + 完整 JSON，port 必填）
//!   3. VirtualAllocEx + WriteProcessMemory(UTF-16)        写 hook DLL 路径
//!   4. CreateRemoteThread(LoadLibraryW, dllPath)          远程线程加载
//!   5. ResumeThread                                       正式启动微信
//!   6. [patch] 授权补丁（配置驱动：patches\<dll名>.json，换 DLL 只需加配置）

use std::ffi::c_void;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, WAIT_OBJECT_0};
use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, Process32FirstW, Process32NextW,
    MODULEENTRY32W, PROCESSENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE,
    MEM_RESERVE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, CreateRemoteThread, GetExitCodeThread, OpenProcess, ResumeThread,
    TerminateProcess, WaitForSingleObject, CREATE_SUSPENDED, PROCESS_CREATE_THREAD,
    PROCESS_INFORMATION, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ,
    PROCESS_VM_WRITE, STARTUPINFOW,
};

/// wxhook 约定读取的共享内存映射名（从官方注入器挖出）
const MAP_NAME: &str = "Local\\DllHook_StartupParams_v1";
/// Hook 侧 MapViewOfFile 按 0x10010 (64KB+16) 请求，映射必须 >= 该值，否则映射失败 → E100
const MAP_SIZE: usize = 0x10010;

pub struct InjectParams {
    pub dll_path: String,
    pub exe_path: String,
    /// config 子对象 JSON（如 {"port":"8888","callBackUrl":...}）
    pub config_json: String,
    /// 注入后打授权补丁（gate/license）
    pub patch: bool,
}

pub struct InjectResult {
    /// 微信进程 pid（GUI 后续展示用）
    #[allow(dead_code)]
    pub pid: u32,
    pub log: String,
    /// 已加载 Hook 模块的基址（HMODULE），退出时 FreeLibrary 用
    pub module_base: u64,
}

// ==================== 授权补丁（配置驱动） ====================

pub mod patch {
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr;

    use serde::Deserialize;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, Process32FirstW, Process32NextW,
        MODULEENTRY32W, PROCESSENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Memory::{VirtualProtectEx, PAGE_EXECUTE_READWRITE};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ,
        PROCESS_VM_WRITE,
    };

    const EMBEDDED_PATCH_DEF: &str = include_str!("wxhook.dll.json");

    // ---- 配置结构（对应 patches/<dll名>.json） ----

    /// 单个补丁点：在 hook 模块 base+RVA 处，期望 expect 命中则写入 write
    #[derive(Clone, Debug, Deserialize)]
    pub struct PatchPointDef {
        pub name: String,
        /// RVA，字符串形式支持 "0x3D210" 或十进制 "250384"
        pub rva: String,
        /// 期望字节，空格/逗号分隔 hex，如 "48 89 5C 24"；留空则不校验
        #[serde(default)]
        pub expect: String,
        /// 写入字节，如 "B0 01 C3"
        pub write: String,
    }

    /// 模块匹配条件：name_contains 命中，或 path_contains+尺寸区间命中，即算找到 hook。
    /// 满足「任意」条件即可（互不叠加）。
    #[derive(Clone, Debug, Deserialize, Default)]
    pub struct ModuleMatchDef {
        /// 模块名包含此子串（不区分大小写），如 "wxhookwxhook"
        #[serde(default)]
        pub name_contains: String,
        /// 模块路径包含此子串（不区分大小写），如 "hooks"
        #[serde(default)]
        pub path_contains: String,
        /// 模块大小下限（字节，不含，即 size > min_size）
        #[serde(default)]
        pub min_size: Option<u64>,
        /// 模块大小上限（字节，不含，即 size < max_size）
        #[serde(default)]
        pub max_size: Option<u64>,
    }

    /// 一个 DLL 的完整补丁定义（来自 patches/<dll名>.json）
    #[derive(Clone, Debug, Deserialize)]
    pub struct PatchDef {
        #[serde(default)]
        pub module_match: ModuleMatchDef,
        pub patches: Vec<PatchPointDef>,
    }

    // ---- bytes / rva 解析 ----

    /// 解析 hex 字节串："48 89 5C 24" / "48895C24" / "0x48,0x89" 均可
    fn parse_bytes(s: &str) -> Option<Vec<u8>> {
        let clean: String = s
            .chars()
            .filter(|c| !c.is_whitespace() && *c != ',')
            .collect();
        let clean: String = clean.split("0x").collect::<Vec<_>>().join("");
        if clean.len() % 2 != 0 || clean.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(clean.len() / 2);
        for i in (0..clean.len()).step_by(2) {
            out.push(u8::from_str_radix(&clean[i..i + 2], 16).ok()?);
        }
        Some(out)
    }

    fn parse_rva(s: &str) -> Option<u64> {
        let t = s.trim();
        if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
            u64::from_str_radix(h, 16).ok()
        } else {
            t.parse::<u64>().ok()
        }
    }

    // ---- 配置文件加载（json+dll 配对驱动，每次实时读文件 = 天然热更新） ----

    /// 按 DLL 文件名找补丁配置。查找顺序：
    ///   1. 同目录 `<dll目录>/<dll文件名>.json`
    ///   2. `<exe目录>/patches/<dll文件名>.json`
    ///   3. `<exe目录>/data/patches/<dll文件名>.json`
    ///   4. `$WXHOOK_HOME/patches/<dll文件名>.json`
    /// - 找到：实时读文件解析（每次注入重新读，改 json 立即生效）
    /// - 没找到或解析失败：返回 None，跳过授权补丁
    pub fn load_patch_def(dll_path: &str) -> Option<(PatchDef, String)> {
        let dll = Path::new(dll_path);
        let name = dll.file_name()?.to_string_lossy().to_string();

        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Some(parent) = dll.parent() {
            candidates.push(parent.join(format!("{name}.json")));
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("patches").join(format!("{name}.json")));
                candidates.push(
                    dir.join("data")
                        .join("patches")
                        .join(format!("{name}.json")),
                );
            }
        }
        if let Some(home) = std::env::var_os("WXHOOK_HOME") {
            candidates.push(
                Path::new(&home)
                    .join("patches")
                    .join(format!("{name}.json")),
            );
        }

        for cfg_path in candidates {
            if !cfg_path.exists() {
                continue;
            }
            match std::fs::read_to_string(&cfg_path) {
                Ok(text) => match serde_json::from_str::<PatchDef>(&text) {
                    Ok(def) => return Some((def, format!("配置文件: {}", cfg_path.display()))),
                    Err(_e) => return None, // 解析失败：跳过授权
                },
                Err(_) => return None, // 读取失败：跳过授权
            }
        }
        // 没找到外置 json：用 go:embed 的默认补丁（同一份数据，编进二进制）
        if let Ok(def) = serde_json::from_str::<PatchDef>(EMBEDDED_PATCH_DEF) {
            return Some((def, "embedded:wxhook.dll.json".to_string()));
        }
        None
    }

    // ---- 进程/模块枚举 ----

    fn wstr(u: &[u16]) -> String {
        let s: Vec<u16> = u.iter().take_while(|&&c| c != 0).copied().collect();
        String::from_utf16_lossy(&s)
    }

    fn weixin_pids() -> Vec<u32> {
        let mut pids = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return pids;
            }
            let mut pe: PROCESSENTRY32W = std::mem::zeroed();
            pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut pe) != 0 {
                loop {
                    let name = wstr(&pe.szExeFile);
                    if name.eq_ignore_ascii_case("Weixin.exe") {
                        pids.push(pe.th32ProcessID);
                    }
                    if Process32NextW(snap, &mut pe) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
        pids
    }

    /// 按 module_match 配置找 hook 模块
    fn find_hook_module(pid: u32, mm: &ModuleMatchDef) -> Option<(u64, u64, String, String)> {
        let snap =
            unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) };
        if snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut me: MODULEENTRY32W = unsafe { std::mem::zeroed() };
        me.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
        let mut found = None;
        unsafe {
            if Module32FirstW(snap, &mut me) != 0 {
                loop {
                    let module = wstr(&me.szModule).to_lowercase();
                    let path = wstr(&me.szExePath).to_lowercase();
                    let size = me.modBaseSize as u64;
                    let mut reason = String::new();

                    if !mm.name_contains.is_empty()
                        && module.contains(&mm.name_contains.to_lowercase())
                    {
                        reason = format!("name '{}'", mm.name_contains);
                    } else if !mm.path_contains.is_empty()
                        && path.contains(&mm.path_contains.to_lowercase())
                    {
                        let size_ok = mm.min_size.map_or(true, |m| size > m)
                            && mm.max_size.map_or(true, |m| size < m);
                        if size_ok {
                            reason = format!(
                                "path '{}' size={}MB",
                                mm.path_contains,
                                size / 1024 / 1024
                            );
                        }
                    }

                    if !reason.is_empty() {
                        found =
                            Some((me.modBaseAddr as u64, me.modBaseSize as u64, module, reason));
                        break;
                    }
                    if Module32NextW(snap, &mut me) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
        found
    }

    // ---- 补丁执行 ----

    unsafe fn patch_addr(
        hproc: *mut c_void,
        addr: u64,
        expect: Option<&[u8]>,
        newb: &[u8],
        label: &str,
    ) -> Result<(), String> {
        let mut buf = [0u8; 16];
        if let Some(exp) = expect {
            let mut read = 0usize;
            let ok = ReadProcessMemory(
                hproc,
                addr as *const c_void,
                buf.as_mut_ptr() as *mut c_void,
                exp.len(),
                &mut read,
            );
            if ok == 0 || read < exp.len() {
                return Err(format!("{}: 读取失败 err=0x{:08X}", label, GetLastError()));
            }
            if &buf[..exp.len()] != exp {
                return Err(format!(
                    "{}: 特征不匹配 @0x{:X} (期望 {:02X?}, 实际 {:02X?})",
                    label,
                    addr,
                    exp,
                    &buf[..exp.len()]
                ));
            }
        }
        let mut old = 0u32;
        let okp = VirtualProtectEx(
            hproc,
            addr as *const c_void,
            newb.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        );
        if okp == 0 {
            return Err(format!(
                "{}: VirtualProtectEx 失败 err=0x{:08X}",
                label,
                GetLastError()
            ));
        }
        let mut written = 0usize;
        let okw = WriteProcessMemory(
            hproc,
            addr as *const c_void,
            newb.as_ptr() as *const c_void,
            newb.len(),
            &mut written,
        );
        if okw == 0 || written != newb.len() {
            return Err(format!(
                "{}: WriteProcessMemory 失败 err=0x{:08X}",
                label,
                GetLastError()
            ));
        }
        let _ = VirtualProtectEx(hproc, addr as *const c_void, newb.len(), old, &mut 0u32);
        // 回读验证
        let mut check = [0u8; 8];
        let mut rd2 = 0usize;
        ReadProcessMemory(
            hproc,
            addr as *const c_void,
            check.as_mut_ptr() as *mut c_void,
            newb.len(),
            &mut rd2,
        );
        if &check[..newb.len()] == newb {
            Ok(())
        } else {
            Err(format!(
                "{}: 回读验证失败 (实际 {:02X?})",
                label,
                &check[..newb.len()]
            ))
        }
    }

    /// 按配置对全部 Weixin 进程打补丁。返回成功补丁的进程数。
    pub fn patch_all_weixin(log: &mut String, def: &PatchDef) -> usize {
        let pids = weixin_pids();
        let mut patched = 0usize;
        for pid in pids {
            let Some((base, size, module, reason)) = find_hook_module(pid, &def.module_match)
            else {
                continue;
            };
            log.push_str(&format!(
                "[授权] pid={pid} 找到 hook: {module} base=0x{base:X} size={}MB (match: {reason})\n",
                size / 1024 / 1024
            ));

            let hproc = unsafe {
                OpenProcess(
                    PROCESS_VM_OPERATION
                        | PROCESS_VM_WRITE
                        | PROCESS_VM_READ
                        | PROCESS_QUERY_INFORMATION,
                    0,
                    pid,
                )
            };
            if hproc == ptr::null_mut() {
                log.push_str(&format!("[授权] pid={pid} 打开进程失败\n"));
                continue;
            }
            let mut ok_all = true;
            let mut done = 0usize;
            for pp in &def.patches {
                let Some(rva) = parse_rva(&pp.rva) else {
                    log.push_str(&format!("[授权] {} RVA 无效 '{}'\n", pp.name, pp.rva));
                    ok_all = false;
                    continue;
                };
                let expect = if pp.expect.trim().is_empty() {
                    None
                } else {
                    match parse_bytes(&pp.expect) {
                        Some(b) => Some(b),
                        None => {
                            log.push_str(&format!(
                                "[授权] {} expect 无效 '{}'\n",
                                pp.name, pp.expect
                            ));
                            ok_all = false;
                            continue;
                        }
                    }
                };
                let Some(newb) = parse_bytes(&pp.write) else {
                    log.push_str(&format!("[授权] {} write 无效 '{}'\n", pp.name, pp.write));
                    ok_all = false;
                    continue;
                };
                match unsafe { patch_addr(hproc, base + rva, expect.as_deref(), &newb, &pp.name) } {
                    Ok(()) => {
                        log.push_str(&format!("[授权] [OK] {} @0x{:X}\n", pp.name, base + rva));
                        done += 1;
                    }
                    Err(e) => {
                        log.push_str(&format!("[授权] {} 失败: {e}\n", pp.name));
                        ok_all = false;
                    }
                }
            }
            unsafe { CloseHandle(hproc) };
            if ok_all {
                log.push_str(&format!(
                    "[授权] pid={pid} 已打 {done}/{} 个补丁\n",
                    def.patches.len()
                ));
                patched += 1;
            }
        }
        patched
    }
}

// ==================== 注入核心 ====================

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn last_err(what: &str) -> String {
    format!("{}: error=0x{:08X}", what, unsafe { GetLastError() })
}

/// 1) 挂起创建微信
unsafe fn create_weixin_suspended(exe: &str) -> Result<PROCESS_INFORMATION, String> {
    let mut si: STARTUPINFOW = std::mem::zeroed();
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = std::mem::zeroed();

    let wide_exe = to_wide(exe);
    let cmdline = format!("\"{}\"", exe);
    let wide_cmd = to_wide(&cmdline);

    let ok = CreateProcessW(
        wide_exe.as_ptr(),
        wide_cmd.as_ptr() as *mut u16,
        ptr::null(),
        ptr::null(),
        0,
        CREATE_SUSPENDED,
        ptr::null(),
        ptr::null(),
        &si,
        &mut pi,
    );
    if ok == 0 {
        return Err(last_err("CreateProcessW"));
    }
    Ok(pi)
}

/// 2) 写启动参数到共享内存映射（DHK1 魔数头 + JSON）
///
/// 布局（从 wxhook 反汇编还原）：
///   +0x00  DWORD  magic = 0x314B4844 ("DHK1")
///   +0x04  DWORD  version = 1
///   +0x08  DWORD  json 字节长度 (1..0xFFFF)
///   +0x0C  DWORD  非 0 标志（hook 校验 != 0）
///   +0x10  BYTE[] JSON 数据 + NUL
unsafe fn write_startup_params(json: &str) -> Result<(), String> {
    let bytes = json.as_bytes();
    if bytes.is_empty() || bytes.len() > 0xFFFF {
        return Err(format!("config JSON 长度非法: {}", bytes.len()));
    }
    let total = 16 + bytes.len() + 1;
    if total > MAP_SIZE {
        return Err("config JSON 超过共享内存容量".into());
    }

    let wide_name = to_wide(MAP_NAME);
    let hmap = CreateFileMappingW(
        ptr::null_mut(),
        ptr::null(),
        PAGE_READWRITE,
        0,
        MAP_SIZE as u32,
        wide_name.as_ptr(),
    );
    if hmap.is_null() {
        return Err(last_err("CreateFileMappingW"));
    }
    let base = MapViewOfFile(hmap, 0x0002 /* FILE_MAP_WRITE */, 0, 0, MAP_SIZE);
    if base.Value == ptr::null_mut() {
        CloseHandle(hmap);
        return Err(last_err("MapViewOfFile"));
    }
    let p = base.Value as *mut u8;
    *(p as *mut u32) = 0x314B4844; // "DHK1"
    *((p as *mut u32).add(1)) = 1; // version
    *((p as *mut u32).add(2)) = bytes.len() as u32; // json 长度
    *((p as *mut u32).add(3)) = 1; // 非 0 标志
    ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(16), bytes.len());
    *(p.add(16 + bytes.len())) = 0;
    // hmap / base 保持不释放：Hook DllMain 读取期间映射必须存活
    Ok(())
}

/// 3) 在微信进程分配内存并写入 DLL 路径（UTF-16！远程线程执行 LoadLibraryW）
unsafe fn write_dll_path(hproc: *mut c_void, dll: &str) -> Result<*mut c_void, String> {
    let wide: Vec<u16> = dll.encode_utf16().chain(std::iter::once(0)).collect();
    let len_bytes = wide.len() * 2;
    let mem = VirtualAllocEx(
        hproc,
        ptr::null(),
        len_bytes,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_READWRITE,
    );
    if mem.is_null() {
        return Err(last_err("VirtualAllocEx"));
    }
    let mut written = 0usize;
    let ok = WriteProcessMemory(
        hproc,
        mem,
        wide.as_ptr() as *const c_void,
        len_bytes,
        &mut written,
    );
    if ok == 0 || written != len_bytes {
        return Err(last_err("WriteProcessMemory"));
    }
    Ok(mem)
}

/// 4) 远程线程调用 LoadLibraryW 加载 hook DLL
unsafe fn inject_loadlibrary(hproc: *mut c_void, remote_mem: *mut c_void) -> Result<(), String> {
    let k32 = GetModuleHandleW(to_wide("kernel32.dll").as_ptr());
    if k32.is_null() {
        return Err("GetModuleHandleW(kernel32.dll) 失败".into());
    }
    let loadlib = GetProcAddress(k32, b"LoadLibraryW\0".as_ptr() as *const u8);
    let Some(raw) = loadlib else {
        return Err("GetProcAddress(LoadLibraryW) 失败".into());
    };
    let start: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(raw);
    let tid = CreateRemoteThread(
        hproc,
        ptr::null(),
        0,
        Some(start),
        remote_mem,
        0,
        ptr::null_mut(),
    );
    if tid.is_null() {
        return Err(last_err("CreateRemoteThread"));
    }
    // 等 LoadLibraryW 返回（最多 15s）
    let wr = WaitForSingleObject(tid, 15000);
    // 读线程退出码 = LoadLibraryW 返回的 HMODULE（0 = 加载失败）
    let mut exit_code: u32 = 0;
    GetExitCodeThread(tid, &mut exit_code);
    CloseHandle(tid);
    if exit_code == 0 {
        return Err(format!(
            "Hook DLL 加载失败（HMODULE=0，err=0x{:08X}）",
            GetLastError()
        ));
    }
    if wr != WAIT_OBJECT_0 {
        return Err("等待注入线程超时".into());
    }
    Ok(())
}

/// 5) 恢复微信主线程
unsafe fn resume(pi: &PROCESS_INFORMATION) {
    ResumeThread(pi.hThread);
}

/// 完整注入流程（GUI 直接调用）
pub fn run_inject(params: &InjectParams) -> Result<InjectResult, String> {
    let mut log = String::new();
    let msg = |log: &mut String, line: &str| {
        log.push_str(line);
        log.push('\n');
    };

    // 1. 挂起创建微信
    let pi = unsafe { create_weixin_suspended(&params.exe_path) }
        .map_err(|e| format!("创建微信失败: {e}"))?;
    msg(
        &mut log,
        &format!("[注入] 微信进程已创建(挂起) pid={}", pi.dwProcessId),
    );

    // 2. 写启动参数（port 必填）
    let config_payload = if params.config_json.trim().is_empty() {
        "{\"port\":\"8888\"}".to_string()
    } else {
        params.config_json.clone()
    };
    if let Err(e) = unsafe { write_startup_params(&config_payload) } {
        unsafe { TerminateProcess(pi.hProcess, 1) };
        return Err(format!("写共享内存参数失败: {e}"));
    }
    msg(
        &mut log,
        &format!(
            "[注入] 启动参数已写入 (DHK1 头 + {} 字节 JSON)",
            config_payload.len()
        ),
    );

    // 3. 写 DLL 路径
    let remote_mem = unsafe { write_dll_path(pi.hProcess, &params.dll_path) }.map_err(|e| {
        unsafe { TerminateProcess(pi.hProcess, 1) };
        format!("写 DLL 路径失败: {e}")
    })?;

    // 4. 远程线程加载
    unsafe { inject_loadlibrary(pi.hProcess, remote_mem) }.map_err(|e| {
        unsafe { TerminateProcess(pi.hProcess, 1) };
        format!("注入失败: {e}")
    })?;
    msg(&mut log, "[注入] LoadLibraryW 完成，Hook DLL 已加载");
    unsafe { VirtualFreeEx(pi.hProcess, remote_mem, 0, MEM_RELEASE) };

    // 5. 恢复线程
    unsafe { resume(&pi) };
    msg(&mut log, "[注入] 微信主线程已恢复");

    let pid = pi.dwProcessId;

    // 6. 可选授权补丁（json+dll 配对驱动，每次实时读文件）
    if params.patch {
        match patch::load_patch_def(&params.dll_path) {
            Some((def, _source)) => {
                let patched = patch::patch_all_weixin(&mut log, &def);
                if patched == 0 {
                    msg(&mut log, "[授权] 未匹配到 Hook 模块，跳过");
                }
            }
            None => {
                msg(&mut log, "[授权] 无配套 json，跳过");
            }
        }
    }

    unsafe {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    let module_name = std::path::Path::new(&params.dll_path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    Ok(InjectResult {
        pid,
        log,
        module_base: find_module_base(pid, &module_name),
    })
}

fn wide_to_string(u: &[u16]) -> String {
    let s: Vec<u16> = u.iter().take_while(|&&c| c != 0).copied().collect();
    String::from_utf16_lossy(&s)
}

/// 所有 Weixin.exe 进程的 pid。
pub fn weixin_pids() -> Vec<u32> {
    let mut pids = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return pids;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                if wide_to_string(&pe.szExeFile).eq_ignore_ascii_case("Weixin.exe") {
                    pids.push(pe.th32ProcessID);
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    pids
}

/// 找微信主进程：父进程名不是 Weixin.exe 的那个（排除 --type=... 子进程）。
pub fn main_weixin_pid() -> Option<u32> {
    let mut entries: Vec<(u32, u32, String)> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return None;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                entries.push((
                    pe.th32ProcessID,
                    pe.th32ParentProcessID,
                    wide_to_string(&pe.szExeFile),
                ));
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    for (pid, parent, name) in &entries {
        if !name.eq_ignore_ascii_case("Weixin.exe") {
            continue;
        }
        let parent_is_weixin = entries
            .iter()
            .any(|(p, _, n)| p == parent && n.eq_ignore_ascii_case("Weixin.exe"));
        if !parent_is_weixin {
            return Some(*pid);
        }
    }
    None
}

/// 在目标进程的模块列表里按文件名找模块基址（HMODULE）。
pub fn find_module_base(pid: u32, file_name: &str) -> u64 {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
        if snap == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return 0;
        }
        let mut me: MODULEENTRY32W = std::mem::zeroed();
        me.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
        if Module32FirstW(snap, &mut me) != 0 {
            loop {
                if wide_to_string(&me.szModule).eq_ignore_ascii_case(file_name) {
                    let base = me.modBaseAddr as usize as u64;
                    CloseHandle(snap);
                    return base;
                }
                if Module32NextW(snap, &mut me) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    0
}

/// 对已运行的 Weixin 主进程原地附加注入（不结束、不重启微信）。
pub fn attach(pid: u32, params: &InjectParams) -> Result<InjectResult, String> {
    let mut log = String::new();
    let msg = |log: &mut String, line: &str| {
        log.push_str(line);
        log.push('\n');
    };
    if params.config_json.trim().is_empty() {
        return Err("config JSON 为空".to_string());
    }
    let hproc = unsafe {
        OpenProcess(
            PROCESS_CREATE_THREAD
                | PROCESS_QUERY_INFORMATION
                | PROCESS_VM_OPERATION
                | PROCESS_VM_WRITE
                | PROCESS_VM_READ,
            0,
            pid,
        )
    };
    if hproc.is_null() {
        return Err(format!(
            "打开微信进程 {pid} 失败: {}",
            last_err("OpenProcess")
        ));
    }
    msg(
        &mut log,
        &format!("[注入] 附加到已运行的微信进程 pid={pid}"),
    );

    if let Err(e) = unsafe { write_startup_params(&params.config_json) } {
        unsafe { CloseHandle(hproc) };
        return Err(format!("写共享内存参数失败: {e}"));
    }
    msg(
        &mut log,
        &format!(
            "[注入] 启动参数已写入 (DHK1 头 + {} 字节 JSON)",
            params.config_json.len()
        ),
    );
    let remote_mem = match unsafe { write_dll_path(hproc, &params.dll_path) } {
        Ok(p) => p,
        Err(e) => {
            unsafe { CloseHandle(hproc) };
            return Err(format!("写 DLL 路径失败: {e}"));
        }
    };
    if let Err(e) = unsafe { inject_loadlibrary(hproc, remote_mem) } {
        unsafe { CloseHandle(hproc) };
        return Err(format!("注入失败: {e}"));
    }
    msg(&mut log, "[注入] LoadLibraryW 完成，Hook DLL 已加载");
    unsafe { VirtualFreeEx(hproc, remote_mem, 0, MEM_RELEASE) };
    if params.patch {
        match patch::load_patch_def(&params.dll_path) {
            Some((def, _source)) => {
                let patched = patch::patch_all_weixin(&mut log, &def);
                if patched == 0 {
                    msg(&mut log, "[授权] 未匹配到 Hook 模块，跳过");
                }
            }
            None => msg(&mut log, "[授权] 无配套 json，跳过"),
        }
    }
    let module_name = std::path::Path::new(&params.dll_path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let module_base = find_module_base(pid, &module_name);
    unsafe { CloseHandle(hproc) };
    Ok(InjectResult {
        pid,
        log,
        module_base,
    })
}

/// 远程 FreeLibrary 卸载 Hook DLL（不结束微信进程）。
pub fn detach(pid: u32, module_base: u64) -> Result<(), String> {
    if pid == 0 || module_base == 0 {
        return Err("无效的 pid/moduleBase".to_string());
    }
    let hproc = unsafe {
        OpenProcess(
            PROCESS_CREATE_THREAD
                | PROCESS_QUERY_INFORMATION
                | PROCESS_VM_OPERATION
                | PROCESS_VM_READ
                | PROCESS_VM_WRITE,
            0,
            pid,
        )
    };
    if hproc.is_null() {
        return Err(last_err("OpenProcess"));
    }
    let k32 = unsafe { GetModuleHandleW(to_wide("kernel32.dll").as_ptr()) };
    if k32.is_null() {
        unsafe { CloseHandle(hproc) };
        return Err("GetModuleHandleW(kernel32.dll) 失败".into());
    }
    let free_library = unsafe { GetProcAddress(k32, b"FreeLibrary\0".as_ptr() as *const u8) };
    let Some(raw) = free_library else {
        unsafe { CloseHandle(hproc) };
        return Err("GetProcAddress(FreeLibrary) 失败".into());
    };
    let start: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe { std::mem::transmute(raw) };
    let thread = unsafe {
        CreateRemoteThread(
            hproc,
            ptr::null(),
            0,
            Some(start),
            module_base as usize as *const c_void,
            0,
            ptr::null_mut(),
        )
    };
    if thread.is_null() {
        unsafe { CloseHandle(hproc) };
        return Err(last_err("CreateRemoteThread(FreeLibrary)"));
    }
    let wait = unsafe { WaitForSingleObject(thread, 15000) };
    let mut exit_code: u32 = 0;
    unsafe { GetExitCodeThread(thread, &mut exit_code) };
    unsafe { CloseHandle(thread) };
    unsafe { CloseHandle(hproc) };
    if wait != WAIT_OBJECT_0 {
        return Err("等待卸载线程超时".into());
    }
    if exit_code == 0 {
        return Err("FreeLibrary 返回失败".into());
    }
    Ok(())
}
