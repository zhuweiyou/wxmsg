# appmsg / 引用回复发送逆向交接

> **状态说明（当前仓库）**：`send_xml` / `send_refer_text` 的假实现已从代码、demo 与 HTTP 接口中移除；本文仅作为后续真实实现的逆向资料保留，下面提到的文件、接口与命令均为移除前的历史状态。

> 4.2.0.53 的开源参考与参数构造调研见 [xml-appmsg-send-research.md](xml-appmsg-send-research.md)。

> 目标：在 `wxmsg` 内实现
> - `send_xml(to_wxid, xml)`
> - `send_refer_text(message, self_wxid, to_wxid, text)`
>
> 目标微信：PC 微信 **4.2.0.53 x64**（`Weixin.dll`）。
> 本文记录已经验证的事实、失败路径、关键地址和下一步，供其他 agent 接手。

---

## 1. 当前仓库状态

当前仓库**不包含** `send_xml` / `send_refer_text` 实现，以下内容均为历史逆向记录，
仅用于后续实现真实 appmsg 时参考。

历史记录中的旧仓库路径为 `C:\work\wx-channel-test\wxmsg`，旧提交为
`0844406`。相关假实现和 demo 已在本仓库移除。

历史实现曾包含 `KIND_SEND_XML` / `SendXmlMessage`、`send_xml` / `send_refer_text`、
`OUT_XML` / `send_xml_one`，以及 `wxmsg-xml` / `wxmsg-reply` 两个 demo。
结论：`send_xml_one` 用文本消息对象塞 appmsg XML，`DoSend` 返回
`status0=0x00`，不可用。不要继续在这条路上猜字段。

---

## 2. 已验证可用的发送链（文本/图片/视频）

在 `crates/wxmsg-hook/src/lib.rs`：

```text
GetCoroCtx (RVA 0x211A0)
  -> GetMsgSvc (RVA 0x355620)
  -> GetMsgCtx (RVA 0x7023D0)
  -> DoSend (RVA 0x1773830)
```

- 关键 RVA：
  - `GetCoroCtx`：`0x211A0`
  - `GetMsgSvc`：`0x355620`
  - `GetMsgCtx`：`0x7023D0`
  - `DoSend`：`0x1773830`
  - 文本消息构造：`0x775600`
  - 图片构造：`0x1A0D3E0`
  - 视频构造：`0x1A0E7F0`
- 文本对象：`iface+0xB0`=wxid，`iface+0x758`=std::string 内容，`iface+0x118=1`，`iface+0x11C=0`。
- 图片对象：`iface+0x9C=1`、`iface+0x118=3`、`iface+0x11C=0`，路径是 `iface+0x120` 的 UTF-16 `std::wstring`。
- 视频对象：`iface+0x9C=1`、`iface+0x118=43`、`iface+0x11C=0`，路径同 `iface+0x120`。
- 文本/图片/视频实测可用；视频已收到。

---

## 3. 已拿到的真实引用回复 XML

用户手动引用回复 `hello` → `world` 后，从微信内存抓到完整 outgoing XML：

```xml
<msg><appmsg appid="" sdkver="0"><title>world</title><des></des><action></action><type>57</type><showtype>0</showtype><soundtype>0</soundtype><mediatagname></mediatagname><messageext></messageext><messageaction></messageaction><content></content><contentattr>0</contentattr><url></url><lowurl></lowurl><dataurl></dataurl><lowdataurl></lowdataurl><songalbumurl></songalbumurl><songlyric></songlyric><template_id></template_id><appattach><totallen>0</totallen><attachid></attachid><emoticonmd5></emoticonmd5><fileext></fileext><aeskey></aeskey></appattach><extinfo></extinfo><sourceusername></sourceusername><sourcedisplayname></sourcedisplayname><thumburl></thumburl><md5></md5><statextstr></statextstr><refermsg><content>hello</content><createtime>1795771056</createtime><displayname></displayname><fromusr>wxid_u3678r4hvlok12</fromusr><svrid>7492272944855784329</svrid><msgsource>&lt;msgsource&gt;&lt;alnode&gt;&lt;fr&gt;1&lt;/fr&gt;&lt;/alnode&gt;&lt;/msgsource&gt;</msgsource><type>1</type><chatusr>wxid_u3678r4hvlok12</chatusr></refermsg></appmsg><fromusername>wxid_u3678r4hvlok12</fromusername><appinfo><version>0</version><appname></appname><isforceupdate>0</isforceupdate></appinfo></msg>
```

- `<msg>` 外层是存在的，**不要去掉**。
- `fromusername` = 当前登录 wxid。
- `refermsg` 字段顺序/内容：`content`、`createtime`、`displayname`、`fromusr`、`svrid`、`msgsource`、`type`、`chatusr`。
- 私聊/文件传输助手：`fromusr` 和 `chatusr` 都是发送者 wxid。
- 群聊：真实样本里 `fromusr` 是群 id（`xxx@chatroom`），`chatusr` 是群成员 wxid。
- 小程序卡片真实 XML 也抓到过，样本在 `target/sample_card.xml`（gitignored）；关键字段：
  - `<type>33</type>`
  - `<sourceusername>gh_xxx@app</sourceusername>`
  - `<weappinfo><username>gh_xxx@app</username><appid>wx...</appid><pagepath>...</pagepath><appservicetype>0</appservicetype></weappinfo>`
  - 缩略图在 `cdnthumburl/cdnthumbmd5/cdnthumbaeskey/aeskey`。

---

## 4. DoSend 对 appmsg 不工作（已排除）

历史 `wxmsg-xml` 测试结果（该工具已移除）：

| 内容 | 结果 |
|---|---|
| `<appmsg>...</appmsg>` 片段 | `status0=0x00` |
| `<msg><fromusername>...</fromusername><appmsg>...</appmsg></msg>` | `status0=0x00` |
| 抓到的那条真实完整引用 XML | `status0=0x00` |
| `f118=57 / f11c=0` 变体 | `status0=0x00` |
| `f9c=0 + f118=49/f11c=57` 变体 | `status0=0x00` |

结论：**appmsg 不是 DoSend 通道**，问题不在 XML 外层、fromusername、target 或这几个字段。

真实手动引用回复时，内存里出现 `/cgi-bin/micromsg-bin/sendappmsg` 请求，说明 appmsg 走 CGI。

---

## 5. 微信原生 appmsg CGI 路径（4.2.0.53）

### 5.1 描述符

静态镜像基址 `0x180000000` 下，`.rdata`：

```text
0x1897F27C0: 函数指针 0x183A0BFD0
0x1897F27C8: "/cgi-bin/micromsg-bin/sendappmsg"
```

即：

- 描述符：`0x1897F27C0`
- URL 字符串：`0x1897F27C8`
- 处理函数 RVA：`0x3A0BFD0`

### 5.2 相关函数

| 功能 | RVA | 备注 |
|---|---|---|
| sendappmsg handler | `0x3A0BFD0` | 接收 request/response 对象，构造 URL 对象后调用 `0x180688270` |
| appmsg send wrapper | `0x3A0BEE0` | 通过 `.rdata` 描述符 `0x1897F27B8` 引用，不是直接 call |
| appmsg callback | `0x3A0C5F0` | 接收消息对象和 XML/上下文，调用 `0x3A0C850` |
| request copy | `0x3A0C220` | 从源对象复制请求字段，被 wrapper 调用 |
| request init | `0x3A0C100` | 初始化请求/类型结构 |
| request ctor | `0x3A0C3D0` | 复制字符串字段 |
| send XML request | `0x3A0C850` | 由 callback 调用 |
| 通用 CGI | `0x180688270` | handler 内部调用 |
| 另一个 URL 构造点 | `0x3A0BD05` / `0x3A0C084` | 静态反汇编里只有 SIMD 载入 URL，不是简单发送入口 |

- `0x3A0C5F0` 的调用参数（真实引用回复捕获）：
  - `rcx` = 消息/上下文对象
  - `rdx=0`、`r8=0`
  - `r9` = XML/字段子对象
  - `arg5/arg6` = 上下文字段
- 该函数内部用 `0x3A0C100`、`0x185C78590` 构造请求，再调用 `0x3A0C850`。
- 直接用 raw XML 调这些函数**没有找到简单入口**；参数是 C++ 对象/请求结构，不是 `(wxid, xml)`。

### 5.3 真实 outgoing 请求样本

Frida 轻量抓取（`target/reply_light/`，gitignored）里有：

- `appmsg_request_copy_arg1_0x179b8044578.bin`
  - 包含 `/cgi-bin/micromsg-bin/sendappmsg`
  - clientMsgId 形如 `filehelper_1795771059_245_xwechat_2`
  - 可读字段：`svrid`、`content=hello`、`fromusr`、`displayname`、`msgsource`、`type`、`createtime`、`chatusr`
  - 说明真实 appmsg 请求是 **protobuf/CGI 结构**，不是把 XML 原样塞给 DoSend。
- `appmsg_callback_a_arg0_0x179b86efab0.bin` 等是消息/会话列表对象，不是简单 XML。

---

## 6. 千寻脱壳文件与 Hook

### 6.1 文件位置

`C:\Users\zhuweiyou\Downloads\千寻微信框架Pro 2.0.8.2\千寻微信框架Pro 2.0.8.2\`

- `work/hook_dump.dll`：**64 位脱壳 Hook，31MB，节区完整，可反汇编**
- `work/QxWeChatApi.unpacked.dll`：32 位 API 层，导出 `Api_SendXml`、`Api_SendReferText` 等
- `work/千寻微信框架Pro.unpacked.exe`：脱壳主程序
- `work/build/bin/DaenWxHook4.2.0.53.dll`：头部节区为空（只有 `.vmp1` 有内容），**不能直接加载**
- `bin/DaenWxHook4.2.0.53.dll`：11MB 原始版本，暂未直接使用

`hook_dump.dll` 的 PE 镜像基址：`0x7FFA73330000`。

### 6.2 API 表（.rdata）

API 名/处理函数表（键值相邻）：

| API | handler VA | handler RVA |
|---|---|---|
| sendXml | `0x7FFA7337B140` | `0x4B140` |
| sendReferText | `0x7FFA7337E7E0` | `0x4E7E0` |
| sendApplet | `0x7FFA73377390` | `0x47390` |
| sendShareUrl | `0x7FFA7337F1D0` | `0x4F1D0` |
| sendCard | `0x7FFA7337C180` | `0x4C180` |

参数名/字符串（在 `.rdata`）：

```text
sendXml
sendReferText
sendApplet
sendShareUrl
sendCard
data.wxid
data.xml
data.msgId
data.title
data.content
data.type
data.compatible
```

### 6.3 sendReferText 的发送调用

`sendReferText` handler 尾部（VA）：

```text
0x7FFA7337EC9E  call 0x7FFA7336C7B0
0x7FFA7337ECD4  call 0x7FFA733F9CB0
0x7FFA7337ECE2  call 0x7FFA73365270
0x7FFA7337EE9A  call 0x7FFA73366DD0
0x7FFA7337EECA  call 0x7FFA73376D20
```

最后这次 `0x73376D20` 参数大致为：

```text
rcx = handler arg1（输出/上下文）
rdx = &wxid/目标字段
r8  = &XML/消息字段
r9  = &msgId/上下文字段
stack: 0x39, 0x8000, &context
```

继续调用：

```text
0x73376D20 -> 0x733EE6A0
0x733EE6A0 -> 0x733EDF40, 0x733EE3B0, 0x733EE450
```

- `0x733EE6A0` RVA `0xBE6A0`
- `0x733EDF40` RVA `0xBDF40`
- `0x733EE3B0` RVA `0xBE3B0`
- 这些都是 Hook 内部发送/请求引擎，不是直接一个微信 `SendXml` 函数。
- `hook_dump.dll` 导入了 `ws2_32.dll / winhttp.dll / wininet.dll`，说明它很可能有自己的网络/请求层，不能只复制 handler。

### 6.4 sendXml 的发送调用

`sendXml` handler（RVA `0x4B140`）会解析 `data.wxid`、`data.xml`，然后调用：

```text
0x73383BF0 -> 0x733F1510
```

- `0x73383BF0`：RVA `0x53BF0`（参数/字段解析）
- `0x733F1510`：RVA `0xC1510`（XML/字段构建，之前误以为 VMProtect；实际在 `.text`，可读）
- `0x73383BF0` 内部没有直接外部 call；真实 send 仍在其后的发送引擎/异步任务里。

### 6.5 关键突破：Hook 里保存的微信函数指针

`hook_dump.dll` 的 `.data` 中保存了 dump 时微信的函数指针。通过：

```text
hook .data + 0xA7D0 = 0x7FFA574F5600
已知微信文本构造 RVA = 0x775600
=> dump 时微信基址 = 0x7FFA56D80000
```

由此可把所有 Hook 中的微信指针换算成 RVA：

| Hook 位置 | 指针值 | 微信 RVA | 推断 |
|---|---|---|---|
| `.data+0xA7A0` | `0x7FFA56DA11A0` | `0x211A0` | GetCoroCtx |
| `.data+0xA7A8` | `0x7FFA570D5620` | `0x355620` | GetMsgSvc |
| `.data+0xA7B0` | `0x7FFA574823D0` | `0x7023D0` | GetMsgCtx |
| `.data+0xA7D0` | `0x7FFA574F5600` | `0x775600` | 文本消息构造 |
| `.data+0xA7F0` | `0x7FFA586EDA50` | `0x196DA50` | 微信发送包装函数 |
| `.data+0xA800` | `0x7FFA56DA11A0` | `0x211A0` | GetCoroCtx |
| `.data+0x949CC0` | `0x7FFA585096ED` | `0x17896ED` | DoAddMsg |

`0x196DA50` 反汇编确认：

```text
GetCoroCtx (0x211A0)
  -> GetMsgSvc (0x355620)
  -> GetMsgCtx (0x7023D0)
  -> DoSend (0x1773830)
```

所以 `0x196DA50` 是一个 **微信发送包装函数**，Hook 自己也在用它。它的入参/对象布局非常关键，值得下一个 agent 优先还原。

`.data+0xA1F8` 起还有一组微信函数指针（dump 时基址换算）：

| Hook 位置 | 微信 RVA |
|---|---|
| `.data+0xA1F8` | `0x5A6C5F0` |
| `.data+0xA208` | `0x5A40B80` |
| `.data+0xA210` | `0x5A402F0` |
| `.data+0xA218` | `0x5A41270` |
| `.data+0xA220` | `0x5A41900` |
| `.data+0xA228` | `0x5A41870` |
| `.data+0xA230` | `0x5A41690` |
| `.data+0xA238` | `0x5A41380` |

这些很可能是千寻使用的微信服务/Cgi/网络函数，尚未逐个确认。下一步应优先反汇编这些 RVA，确认哪个是 appmsg/Cgi 发送。

---

## 7. 参考项目价值

- `aixed/WeChat-Hook`（4.1.10.27）仍是最有价值的**结构参考**：
  - `MESSAGE_STRUCT_VTABLE = 0x76BD388`
  - `MESSAGE_STRUCT_VTABLE2 = 0x76BD338`
  - `MESSAGE_PARAM_VTABLE = 0x76BCF38`
  - `FORWARD_XML_CALL = 0x1CF3D20`
  - `ForwardXmlMessage` 会构造消息对象 + XML 字段结构，再调用 forward。
  - 但它只支持图片/视频/emoji，且地址是 4.1.10.27，**不能直接用于 4.2.0.53**。
- 旧 `SendArticle/SendCard/SendFile` 是 3.x 32 位代码，只能参考 XML/结构。
- `NtChat` 文档：`/send_xml` 参数 `to_wxid`、`xml`、`app_type`；`sendReferText` 语义与本文 XML 一致。
- `WeChatFerry` / `ComWeChatRobot` 有 `SendXml` 代码，但版本/偏移不同，不能直接套。

---

## 8. 测试与调试资产

当前仓库保留的 Frida 工具只有：

- `tools/frida/capture_dosend.js`
- `tools/frida/capture_node.js`

抓包输出目录 `tools/frida/captures/` 已在 `.gitignore` 中忽略。历史文档中提到的
`target/sample_card.xml`、`reply_light/` 等样本属于旧仓库，不在当前仓库内。

### 注意事项

- **不要**再做递归遍历对象的 Frida hook：曾在 `DoSend/sendappmsg` 里递归遍历指针，导致微信 UI 卡死，需要重启微信。
- 轻量抓取只做固定大小 dump，不要遍历。
- Frida hook 过 `DoSend` 后先停止 Frida，再注入 wxmsg；否则可能报 `unsupported Weixin.dll: DoSend`。
- 当前测试微信主进程会变；Frida 脚本里的 PID 需要重新获取。
- 所有 RVA 只对 **4.2.0.53** 有效，重启后 ASLR 基址会变；用 `RVA` 而不是绝对 VA。

---

## 9. 建议下一步（按优先级）

### 方案 A：还原 Hook 的微信发送包装函数

1. 反汇编微信 `0x196DA50`（Hook `.data+0xA7F0` 指向），确认它的输入对象布局。
2. 反汇编 `.data+0xA1F8` 那组微信函数 RVA，找 `SendCgi`/appmsg 发送。
3. 用 Hook 的 `sendReferText` 参数构造对象，调用对应微信函数；把成功路径移植到 `wxmsg_hook`。
4. 实现 `send_xml` 与 `send_refer_text`，复用同一底层。

### 方案 B：继续走微信原生 `sendappmsg`

1. 解析 `target/reply_light/appmsg_request_copy_arg1_*.bin` 的 protobuf/CGI 字段。
2. 找到能接受 request body 的微信 Cgi 发送函数（优先看 `.data+0xA1F8` 那组 RVA）。
3. 构造请求并调用；不要再用 DoSend 猜字段。

### 方案 C：把千寻 Hook 作为运行时依赖

- `hook_dump.dll` 是完整实现，但 31MB、含 VM 段和微信会话状态；直接端口化成本很高。
- 如果允许依赖，可在运行时调用千寻的 `sendXml/sendReferText` API（QxWeChatApi/宿主），但这不是纯 wxmsg 自研。

---

## 10. 原 API 名称（已移除）

已经按千寻命名把接口改为：

```rust
pub fn send_xml(wxid: &str, xml: &str) -> Result<SendTicket>;
pub fn send_refer_text(
    message: &Message,
    self_wxid: &str,
    to_wxid: &str,
    text: &str,
) -> Result<SendTicket>;
```

`send_xml` 注释已注明：4.2.0.53 appmsg 未接通，调用会返回 `status0=0x00`。

---

## 11. 历史复现命令（工具已移除）

当前仓库没有 `wxmsg-xml.exe` / `wxmsg-reply.exe`。如需复现，应先按本文真实
appmsg 发送路径实现，再补充对应测试工具。

测试微信进程：

```powershell
Get-Process Weixin | Sort-Object WorkingSet64 -Descending | Select-Object Id,WorkingSet64
```

---

## 12. 一句话总结

XML 格式和真实样本已经确认；`DoSend` 明确不支持 appmsg；微信原生入口是 `sendappmsg` CGI（`0x3A0BFD0` 描述符 handler），千寻 Hook 的完整实现集中在 `hook_dump.dll` 的 `sendXml`/`sendReferText` handler 和其内部请求/网络引擎。下一步的关键不是 XML，而是把 Hook 中保存的微信函数指针（尤其是 `.data+0xA1F8` 那组）和 `0x196DA50` 发送包装函数还原成可调用路径。
