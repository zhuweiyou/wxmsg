# wxhook 开发说明

本文件记录仓库开发细节；用户使用说明见 `README.md`。

## 项目结构

```text
crates/wxhook        SDK 核心库
  src/config.rs      config.toml 结构、默认值、路径解析
  src/inject.rs      注入核心（Run/Attach/Detach）、配置驱动补丁
  src/backend.rs     本机 HTTP 回调服务、消息表、事件日志
  src/session.rs     SDK 入口：Session::start / shutdown
  src/wxhook.dll.json  go:embed 等价的内置默认补丁配置（include_str!）
crates/wxhook-gui    桌面程序（wry WebView + HTML/CSS 界面）
  src/main.rs        窗口、事件循环、IPC 命令分发、注入编排
  src/ui/index.html  界面：Bootstrap 5 CSS + Vue 2（页面内联 new Vue）
  src/ui/vue.min.js  Vue 2.7.16（由 main.rs 用 include_str! 内嵌）
  assets/            图标资源
bin/config.toml       配置样例
bin/wxhook.dll        Hook DLL
bin/wxhook.exe        编译产物（make build / release 包）
```

## 构建与检查

```bash
cargo check --workspace --all-targets
cargo test --workspace
cargo build --release --workspace
make build            # 构建并把 target/release/wxhook.exe 复制到 bin/wxhook.exe
```

仅 Windows 目标 `x86_64-pc-windows-msvc`。

## GUI 前端

- `index.html` 用 Bootstrap 5 CSS + Vue 2：页面内直接 `new Vue({ el: '#app', data, computed, methods })`，
  模板用 `v-if` / `v-for` / `v-model` / `@click`，不直接操作 DOM。
- `main.rs` 把 `__BOOTSTRAP_CSS__`、`__VUE_JS__`、`__INITIAL_STATE__` 三个占位符替换后交给 wry 加载。
- 后端 → 前端：`window.onNative(state)`；前端 → 后端：`window.ipc.postMessage(JSON.stringify({cmd, ...}))`。
  前端每 500ms 发 `sync` 拉状态。

## 运行时流程

- GUI 的 `WebApp::new` 启动后调用 `inject_wxhook()` 自动注入（不再等待手动点击）。
- `inject_wxhook` 在后台线程：有 Weixin 进程时用 `inject::main_weixin_pid()` 找主进程（父进程不是
  Weixin.exe 的那个），调 `inject::attach(pid, &params)` 原地附加注入，不结束、不重启微信；
  没有微信时调 `inject::run_inject(&params)` 挂起创建并注入。
- `kill_weixin`（界面「卸载」按钮）调 `inject::detach(pid, module_base)`：远程 `FreeLibrary` 卸载，
  不结束微信。`WebApp::drop` 也会做一次 detach。失败只记日志，不 `TerminateProcess`。
- 心跳线程 `spawn_heartbeat` 每 1 秒 POST `http://127.0.0.1:{inject.port}/wechat/httpapi`
  `{"type":"getLoginStatus","data":{}}`，超时 500ms。

## 注入核心（crates/wxhook/src/inject.rs）

- `MAP_NAME = Local\DllHook_StartupParams_v1`，`MAP_SIZE = 0x10010`。
- 共享内存：`+0x00 DWORD 0x314B4844 ("DHK1")`、`+0x04 DWORD version=1`、`+0x08 DWORD JSON 长度`、
  `+0x0C DWORD 非 0 标志`、`+0x10 JSON + NUL`。映射句柄不释放。
- `run_inject`：`CreateProcessW(CREATE_SUSPENDED)` → 写共享内存 → `VirtualAllocEx` +
  `WriteProcessMemory`（UTF-16 DLL 路径）→ `CreateRemoteThread(LoadLibraryW)` 等 15s、
  `GetExitCodeThread != 0` → `VirtualFreeEx` → `ResumeThread` → 补丁。
- `attach`：对已运行进程做同样的写共享内存 + `CreateRemoteThread(LoadLibraryW)`（不 CreateProcess）。
  `detach`：`CreateRemoteThread(FreeLibrary)`；module base 由 `find_module_base(pid, "wxhook.dll")` 取。
- 每步返回 `InjectResult { pid, log, module_base }`。

## 补丁配置（crates/wxhook/src/wxhook.dll.json）

- 用 `include_str!("wxhook.dll.json")` 编进二进制；外置查找顺序：dll 同目录 `<dll名>.json` →
  exe 目录/patches → `$WXHOOK_HOME/patches`；找不到用内嵌。
- `PatchDef`: `module_match { name_contains, path_contains, min_size, max_size }`；
  `patches[] { name, rva, expect, write }`。
- 当前值：`name_contains: "wxhook"`，min_size 16777216，max_size 67108864；仅
  `license`: rva `0xD2A90`，expect `40 53 48 81 EC`，write `B0 01 C3`。`gate` 不写。
- `wxhook.dll` 11407360 字节，SHA256 `C9529305C1E8E2B9F11FDEC730C9DABDA9D8E17DD665689E08CAC23A226F7449`。

## 配置与回调

- `AppConfig`: `host`（默认 127.0.0.1）、`port`（9999）、`token`、`callbacks`、`inject`。
  `InjectConfig.port` 默认 8888。`CallbackConfig.enabled` 默认 true。
- `config::bin_root` / `default_path` / `resolve_dll_path` 负责路径：`WXHOOK_HOME`、当前目录
  `bin/`、exe 同级。`default_config_path` 优先 `WXHOOK_CONFIG`。
- `backend::HttpServer::start(cfg.to_http_config())`：`GET /health`、`POST /wxhook/callback`（兼容
  `/callback`）；收到 recvMsg 走 `to_message_record` / `render_message_log`，其他事件 `render_event_log`。
- 消息回调：`build_callback_url` = 本机 `http://{host}:{port}/wxhook/callback` + 启用 `[[callbacks]]`
  地址（逗号拼接，写进 Hook 启动参数 `callBackUrl`，由 Hook 直接推送）。
