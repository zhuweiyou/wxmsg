# wxhook

Windows 微信 4.2.0.53 的 Hook 工具，提供桌面程序与 Rust SDK 两种使用方式。

## 目录

```text
crates/wxhook        SDK 核心库（配置、注入、回调服务）
crates/wxhook-gui    桌面程序
data/config.toml     配置样例
data/hooks/          Hook DLL 与补丁配置
```

## 构建

```powershell
cargo build --release --workspace
cargo test --workspace
```

生成 `target/release/wxhook-gui.exe`；Hook DLL 等资源在 `data/hooks/`。

## 桌面程序

运行 `wxhook-gui.exe`。配置读取顺序：`WXHOOK_CONFIG` → 当前目录 `data/config.toml` → exe 同级 `data/config.toml` → exe 同级 `config.toml`。

启动后自动注入：微信已在运行则直接注入，不关闭、不重启微信；没有微信则自动启动并注入。
关闭窗口时卸载 Hook，微信保持运行。界面提供注入参数、消息回调、消息列表与运行日志。

## Rust SDK

```toml
[dependencies]
wxhook = { path = "crates/wxhook" }
```

```rust
use std::path::Path;

fn main() -> Result<(), String> {
    let session = wxhook::Session::start(Path::new("data/config.toml"))?;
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
