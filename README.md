# wxhook

Windows 微信 4.2.0.53 的 Hook 工具，提供桌面程序与 Rust SDK 两种使用方式。

## 目录

```text
crates/wxhook        SDK 核心库（配置、注入、回调服务）
crates/wxhook-gui    桌面程序
bin/config.toml      配置样例
bin/wxhook.dll       Hook DLL
```

## 构建

```powershell
make build
cargo test --workspace
```

`make build` 生成 `bin/wxhook.exe`；`bin/` 目录同时包含 `config.toml` 和 `wxhook.dll`，整个目录一起打包。

## 桌面程序

运行 `bin\wxhook.exe`。配置读取顺序：`WXHOOK_CONFIG` → 当前目录 `bin\config.toml` → exe 同级 `config.toml`。

启动后在界面点击「注入」按钮：微信已在运行则直接注入，不关闭、不重启微信；没有微信则自动启动并注入。
关闭窗口时自动卸载 Hook，微信保持运行。界面采用横向 Tab 面板，提供概览、消息、注入参数、消息回调、服务配置与运行日志。

## Rust SDK

```toml
[dependencies]
wxhook = { path = "crates/wxhook" }
```

```rust
use std::path::Path;

fn main() -> Result<(), String> {
    let session = wxhook::Session::start(Path::new("bin/config.toml"))?;
    println!("pid={}", session.pid);
    let service = session.service().expect("服务已启动");
    for line in service.take_events() {
        println!("{line}");
    }
    session.shutdown()?;
    Ok(())
}
```

## config.toml

| 字段 | 说明 |
|---|---|
| `host` / `port` | 本机回调接收服务监听地址，默认 `127.0.0.1:9999` |
| `token` | 预留 |
| `[[callbacks]]` `url` / `enabled` | 额外回调地址；`enabled` 缺省 true |
| `[inject].dll` | Hook DLL 文件名 |
| `[inject].weixin_path` | Weixin.exe 路径 |
| `[inject].port` | Hook HTTP API 端口（≥1024） |
| 其余 `[inject]` 布尔项 | `decrypt_img` / `auto_login` / `resend` / `http_mode` / `group_member_event` / `revoke_msg_event` / `hook_silk` / `handle_quoted_msg` |
