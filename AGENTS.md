# wxmsg 开发说明

本文件记录仓库开发细节；用户使用说明见 `README.md`。

## 项目结构

```text
crates/wxmsg-proto  宿主 <-> Hook DLL 的命名管道帧协议
crates/wxmsg        核心库：inject / on_msg / off_msg / send_text / send_image / send_video / unload
crates/wxmsg-hook   注入到 Weixin.exe 的 Hook DLL（cdylib）
crates/wxmsg-demo   开发示例程序（文本、监听、图片、视频）
crates/wxmsg-http   JSON HTTP 服务库（由 GUI 启动，不再提供独立 CLI）
crates/wxmsg-gui    GUI 发布程序（wry WebView + Bootstrap）
```

## 构建与检查

```bash
cargo check --workspace --all-targets --target x86_64-pc-windows-msvc
cargo test -p wxmsg-proto
cargo test -p wxmsg-gui
cargo build --release -p wxmsg-gui -p wxmsg-hook
```

本机 macOS 可以编译并运行 GUI 查看界面：

```bash
cargo run -p wxmsg-gui
```

macOS 上 `wxmsg-gui` 使用 `src/backend.rs` 的预览后端：GUI 正常打开，但注入、卸载、监听会返回“当前平台仅用于查看 GUI”错误，这是预期行为。Windows 目标才使用真实的 `wxmsg-http` 后端。

## GUI（wxmsg-gui）

- 使用 `wry` + `tao` 作为 WebView 外壳，界面为 `crates/wxmsg-gui/src/ui/index.html` + 官方 Bootstrap 5.3.9 CSS（`src/ui/bootstrap.min.css`）。
- 配置文件模块：`crates/wxmsg-gui/src/config.rs`，配置文件为程序同目录的 `config.toml`（当前目录已有该文件时优先使用当前目录；`WXMSG_CONFIG` 可覆盖路径）。
- 配置字段：
  ```toml
  host = "127.0.0.1"
  port = 9999
  token = ""
  auto_inject = false

  [[callbacks]]
  url = "http://127.0.0.1:8080/msg"
  enabled = true
  ```
- 旧版单字符串 `callback_url` 会在读取时自动迁移为 `callbacks` 中的一条启用记录。
- GUI 提供的功能：启动/停止 HTTP 服务、注入、卸载、监听/取消监听、最近 100 条消息表格。
- GUI 不发送消息；发送由业务方收到回调后反向调用 HTTP API。
- 配置修改后立即写回文件，用户手动编辑文件后下次启动生效。

## wxmsg-http

`wxmsg-http` 只接收运行时 `Config`，不负责配置文件读写。调用方（GUI）通过 `HttpServer::start(config)` 启动，并通过 `HttpServer::service()` 获取 `Service` 控制句柄。

```rust
pub struct Config {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub callback_urls: Vec<String>,
}
```

接口：

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/health` | 服务信息与注入状态 |
| POST | `/inject` | 注入 Hook 并自动开始监听；重复注入 409 |
| POST | `/unload` | 卸载 Hook |
| POST | `/listen` | 开始监听消息 |
| POST | `/unlisten` | 取消监听消息 |
| POST | `/send_text` | 发送文本 |
| POST | `/send_image` | 发送本地图片 |
| POST | `/send_video` | 发送本地视频 |
| GET | `/status` | 注入、监听、回调地址、队列状态 |

响应格式统一为：

```json
{"ok":true,"data":null}
{"ok":false,"error":"错误信息"}
```

### 消息分发

- 注入后固定 1 个 message pump 线程。
- 每条消息写入最近的 1000 条内存消息表（GUI 展示最近 100 条）。
- 每个启用的回调地址各自拥有独立容量 4096 的 `CallbackQueue` 和独立 worker 线程；一个地址 POST 失败、重试或队列满不会影响其他地址。
- 每个回调地址独立重试 2 次（200ms/500ms），fire-and-forget。
- 消息记录和回调队列都不落盘。

### 配置校验与状态

- `HttpServer::start` 会校验每个回调地址，只支持 `http://`。
- 回调 URL 支持 IPv6，实际连接地址和 Host 头会带方括号。
- 状态与底层 `wxmsg::is_connected()` 联动；DLL 管道断开时 `/status` 不再假报注入中，`/unload` 会清理本地会话。
- 方法不允许返回 405；请求体超限返回 JSON 413。

## 核心库

- 命名管道：`_send`（宿主 -> DLL）和 `_recv`（DLL -> 宿主），名字由 DLL 文件名中的随机 token 推导。
- `send_text` 立即返回 `SendTicket`，DLL 在微信协程线程执行 `DoSend` 后回 ACK。
- `on_msg` 每个订阅有独立有界队列，慢订阅只影响自己；`off_msg` 取消订阅。
- `is_connected()` 暴露当前 Hook 管道连接状态，供 GUI/HTTP 状态判断。
- `unload()` 先等待已发消息 ACK（最多 2 秒），再发送 STOP，DLL 恢复原始字节并卸载。

Hook 细节见 `docs/appmsg-send-port.md` 和 `docs/frida-message-capture.md`。

send_xml / 引用回复 / 小程序卡片的开源参考与参数构造见 `docs/xml-appmsg-send-research.md`。

## 已移除的假实现

`send_xml` 和 `send_refer_text` 在 4.2.0.53 上并没有接通 appmsg 发送通道，已从 `wxmsg`、`wxmsg-proto`、`wxmsg-hook`、demo 和 HTTP 接口中移除。`docs/appmsg-send-port.md` 仅作为后续实现真实 appmsg 的逆向资料保留。

## 发布

GitHub Actions workflow：`.github/workflows/release.yml`，仅支持手动填表触发。

- 输入 `version`（格式 `vX.Y.Z`）和 `description`（Release 说明）。
- Windows runner 构建 `wxmsg-gui.exe` 和 `wxmsg_hook.dll`。
- 两个文件打包成 `wxmsg-windows.zip`。
- 创建并推送 tag，然后创建 GitHub Release 并上传 zip。
