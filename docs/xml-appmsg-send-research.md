# send_xml / 引用回复 / 小程序卡片 调研（2026-11-29）

> 目标：微信 4.2.0.53 x64（`Weixin.dll`）。当前只做资料沉淀，不包含实现。
>
> 结论先说：没有找到**完全公开、明确标注 4.2.0.53、且同时实现 sendXml / 引用回复 / 小程序卡片**的源码；但有两份非常好的分段参考：
> 1. `RulerCor/WeRC`：开源，明确支持 4.2.0.53 的**原生引用回复**（Quotes），可直接参考其原生对象构造和调用链；
> 2. `mosheng20205/WechatHook4.1.10.27`：4.1.10.27 的 **sendappmsg CGI / XML 转发**完整实现，参数构造和任务提交方式可移植到 4.2.0.53，只需重新定位 hook 点。
>
> 小程序卡片的 XML 模板则可参考旧版 `chatgpt-on-wechat-win` 的 `app_card.py`，它是模板层面的（不是 4.2.0.53 hook 源码）。

## 1. 参考项目清单

| 项目 | 版本/状态 | 能参考什么 | URL |
| --- | --- | --- | --- |
| `RulerCor/WeRC` | 开源，README 明确支持 4.2.0.53 | 原生引用回复（`native_quote.rs`、`native/helper/native/quote_send.h`、`native/message-bridge/quote.inc`）；消息卡片只做解析展示，不做发送 | https://github.com/RulerCor/WeRC |
| `mosheng20205/WechatHook4.1.10.27` | 开源，4.1.10.27 | `sendappmsg` CGI 的真正 XML 发送：`src/wx_send.cpp` 的 `SendAppMsg`、`src/ForwardXMLMsg.cpp`、`docs/SEND_XML_NOTES_4.1.10.27.md`；含 protobuf、task vtable、holder 和 manager 偏移 | https://github.com/mosheng20205/WechatHook4.1.10.27 |
| `aixed/WeChat-Hook` | 开源，4.1.10.27 | 旧 `ForwardXMLMsg` / `wx_send_xml.cpp`，属于 native 对象拼装路径，只适合做旧实现对照，不建议直接复刻 | https://github.com/aixed/WeChat-Hook |
| `Sapphire291/hook-wechat4.1.15-qq-chatbot` | 开源，4.1.15 | 旧 `wx_send_xml.cpp` / `ForwardXMLMsg.cpp`，同样偏 native 对象路径 | https://github.com/Sapphire291/hook-wechat4.1.15-qq-chatbot |
| `daenmax/qxpro-doc` / 千寻文档 | 文档，明确 4.2.0.53 | `sendXml`、`sendReferText` 的接口语义和参数名；不是源码 | https://github.com/daenmax/qxpro-doc |
| `Tishon1532/chatgpt-on-wechat-win` | 旧版微信 | `plugins/lcard/app_card.py` 里的小程序卡片 XML 模板（`type=33`） | https://github.com/Tishon1532/chatgpt-on-wechat-win |
| `yincongcyincong/wechat_chatter` | macOS 4.x | `frida/reply.js` 的引用回复 XML/protobuf 字段参考；不是 Windows ABI | https://github.com/yincongcyincong/wechat_chatter |
| `raychancn/weixin-hook-python` | 仓库 README 声称支持 4.2.0.53 | 功能列表包含 xml / 小程序，但仓库只有 README，没有开源源码，无法作为代码参考 | https://github.com/raychancn/weixin-hook-python |

## 2. sendappmsg / XML 的协议参数（4.1.10.27 已验证）

参考 `mosheng20205/WechatHook4.1.10.27` 的 `docs/SEND_XML_NOTES_4.1.10.27.md` 和 `src/wx_send.cpp`。

### 2.1 CGI 入口

```text
/cgi-bin/micromsg-bin/sendappmsg
CGI type = 222
```

真实发送不是 `DoSend`，而是构造 `SendAppMsgRequest` 的 CGI task，交给微信网络 manager 下发。

### 2.2 Protobuf wire 格式

```text
AppMsg:
  1  = fromusername       (string, 必须是真实 wxid_xxx)
  3  = 0                  (varint)
  4  = tousername         (string)
  5  = type               (varint，默认 5；链接/文章类)
  6  = xml                (string，完整 appmsg XML)
  7  = timestamp          (varint，秒)
  8  = clientmsgid        (string)
  12 = msgsource          (string)

BaseRequest:
  1 = ""                  (string)
  2 = 0                   (varint)
  3 = "Windows"           (string)
  4 = 0                   (varint)
  5 = "Windows"           (string)
  6 = 0                   (varint)

SendAppMsgReq:
  1 = BaseRequest         (bytes)
  2 = AppMsg              (bytes)
```

- `fromusername` 必须是真实内部 wxid，不能使用昵称/别名，否则服务端返回 `ret = -2`。
- `clientmsgid` 参考实现：`"{GetTickCount64}{ThreadId}"`。
- `msgsource` 参考实现：`<msgsource><bizflag>0</bizflag></msgsource>`。
- `AppMsg.type` 与 XML 内 `<type>` 不是同一个字段：参考实现默认外层 `AppMsg.type = 5`；小程序 XML 内是 `<type>33</type>`。4.2.0.53 需用真实发送抓包确认外层值。

### 2.3 4.1.10.27 的 hook/提交点（仅作定位经验）

`include/global.h` 中的已验证偏移：

| 符号 | RVA | 用途 |
| --- | ---: | --- |
| `appmsg_submit` | `0x36AF120` | sendappmsg 提交原语，硬编码 endpoint/cgi type 222 |
| `appmsg_task_ctor` | `0x36AF460` | CGI task 构造 |
| `appmsg_holder_write` | `0x5DA760` | 向输出 holder 写 protobuf 字节 |
| `appmsg_holder_size` | `0x5DA7D0` | 读响应 holder 大小 |
| `appmsg_holder_data` | `0x5DA7A0` | 读响应 holder 数据指针 |

task_info 布局（4.1.10.27）：

```text
task_info+0x00  = 0xDE
task_info+0x0C  = 1
task_info+0x10  = cgi type (222)
task_info+0x14  = 0
task_info+0x18  = endpoint 指针
task_info+0x28  = endpoint 长度 (32)
task_info+0x30  = endpoint capacity (47)
task_info+0x38  = 1
```

task vtable 6 槽：

```text
[0] dtor      -> no-op（task 故意泄漏）
[1] serialize -> 写自序列化 protobuf 到 holder
[2] response  -> 读响应 holder，解析 BaseResponse.ret
[3] getinner  -> 返回 task+240
[4] dummy
[5] literal 1
```

`manager->vtable[5]`（偏移 `+0x28`）下发；`task+0x208` 放 callback holder。

> 这些 RVA 只对 4.1.10.27 有效；4.2.0.53 需要重新定位同类函数。但 task 的**参数构造顺序**、protobuf 字段、holder 三件套思路可以复用。

## 3. 引用回复

### 3.1 方案 A：WeRC 原生引用对象（4.2.0.53 首选参考）

`RulerCor/WeRC` 明确支持 4.2.0.53，且 Quotes 功能已启用：

- `crates/wechat-win/src/native_quote.rs`：Rust 侧 `dispatch_quote`，把 `server_id`、原文、回复文本编码成 native 协议包。
- `native/helper/native/quote_send.h`：Windows helper 侧的 `quote_on_task`，展示完整调用链。
- `native/message-bridge/quote.inc`：另一套 profile 的引用对象构造实现。
- `crates/wechat-win/src/native_profiles.rs`：4.2.0.53 的精确构建档案为 `layout: 14`，`Quotes` 已启用；Weixin.dll SHA256 为 `ac6b174d98ee1b69e95c99a7a39c3197c8c167b7c6d32f5b72c7a7659c104825`。

`quote_send.h` 展示的核心步骤（4.2.x 版本需要重新确认 RVA）：

```text
GetContext (RVA 0x47220)
  -> GetProviderService (RVA 0x36C740)
  -> GetQuoteManager (RVA 0x6F4D90)
  -> Query original message by server_id (RVA 0x1804CC0 / 0x17C5260，按版本)
  -> Describe source object (RVA 0xAA1910 / 0xA58DD0，按版本)
  -> ConstructQuote (RVA 0x3AB6AA0 / 0x3995970，按版本)
  -> send_text_on_task
```

关键对象校验：

- 原消息对象 vtable：`0x8D9F958`
- source 对象 vtable：`0x9074F18` / `0x8D9E9A8`（按版本）
- quote 对象 vtable：`0x8E53588`
- quote 对象 `+0x118` 必须从 `((57 << 32) | 1)` 调整为 `((57 << 32) | 49)` 后提交
- quote 对象 `+0x300` = 原消息 `server_id`
- quote 对象 `+0xB0` = 目标会话
- quote 对象 `+0x758` = 回复正文

这条路径需要先有原消息进入微信本地消息索引，按 `server_id` 查询；比直接拼 appmsg XML 更符合 4.2.0.53 的原生行为。

### 3.2 方案 B：appmsg XML `type=57` 走 sendappmsg

如果 4.2.0.53 的 CGI task 能复用，可以走 `send_xml` 的同一底层，XML 结构参考 `docs/appmsg-send-port.md` 中已抓到的真实引用回复样本：

```xml
<msg>
  <appmsg appid="" sdkver="0">
    <title>{reply_text}</title>
    <des></des><action></action>
    <type>57</type>
    <showtype>0</showtype>
    <content></content>
    <refermsg>
      <content>{original_content}</content>
      <createtime>{original_timestamp}</createtime>
      <displayname></displayname>
      <fromusr>{original_from}</fromusr>
      <svrid>{original_msg_id}</svrid>
      <msgsource>&lt;msgsource&gt;&lt;alnode&gt;&lt;fr&gt;1&lt;/fr&gt;&lt;/alnode&gt;&lt;/msgsource&gt;</msgsource>
      <type>{original_type}</type>
      <chatusr>{original_from}</chatusr>
    </refermsg>
  </appmsg>
  <fromusername>{self_wxid}</fromusername>
</msg>
```

字段约束：

- `fromusername` = 当前登录的 `self_wxid`。
- `refermsg.content` = 被引用消息正文；`svrid` = 被引用消息 `msg_id`；`createtime` = 原消息时间戳。
- 私聊 `fromusr/chatusr` 用发送者 wxid；群聊 `fromusr` 用群 id（`xxx@chatroom`），`chatusr` 用群成员 wxid（见 `docs/appmsg-send-port.md`）。
- 该 XML 是否被 4.2.0.53 的 `sendappmsg` 接受必须实测；不能回到 `DoSend` 的假路径。

## 4. 小程序卡片

### 4.1 XML 模板

参考 `Tishon1532/chatgpt-on-wechat-win` 的 `plugins/lcard/app_card.py`（旧版微信，但字段结构有参考价值）：

```xml
<msg>
  <appmsg appid="" sdkver="0">
    <title>{title}</title>
    <des><![CDATA[{description}]]></des>
    <action>view</action>
    <type>33</type>
    <showtype>0</showtype>
    <content><![CDATA[]]></content>
    <url><![CDATA[{url}]]></url>
    <dataurl></dataurl>
    <lowurl><![CDATA[]]></lowurl>
    <lowdataurl></lowdataurl>
    <thumburl><![CDATA[{thumb_url}]]></thumburl>
    <messageaction></messageaction>
    <md5></md5>
    <extinfo></extinfo>
    <sourceusername><![CDATA[{gh_id}@app]]></sourceusername>
    <sourcedisplayname><![CDATA[{source_display_name}]]></sourcedisplayname>
    <appattach>
      <totallen>0</totallen>
      <attachid></attachid>
      <emoticonmd5></emoticonmd5>
      <fileext></fileext>
      <cdnthumburl></cdnthumburl>
      <aeskey></aeskey>
      <cdnthumbaeskey></cdnthumbaeskey>
      <encryver></encryver>
      <cdnthumblength></cdnthumblength>
      <cdnthumbheight></cdnthumbheight>
      <cdnthumbwidth></cdnthumbwidth>
    </appattach>
    <weappinfo>
      <pagepath><![CDATA[{pagepath}]]></pagepath>
      <username><![CDATA[{gh_id}@app]]></username>
      <appid><![CDATA[{appid}]]></appid>
      <version>{version}</version>
      <type>2</type>
      <appservicetype>0</appservicetype>
    </weappinfo>
    <websearch />
  </appmsg>
  <appinfo>
    <version>1</version>
    <appname>Window wechat</appname>
  </appinfo>
</msg>
```

参数表：

| 字段 | 说明 |
| --- | --- |
| `title` / `des` | 卡片标题、描述 |
| `type` | 小程序卡片固定 `33` |
| `url` | `https://mp.weixin.qq.com/mp/waerrpage?appid={appid}...` 形式 |
| `sourceusername` / `weappinfo.username` | 小程序原始 id，通常 `gh_xxx@app` |
| `weappinfo.appid` | 小程序 appid（`wx...`） |
| `weappinfo.pagepath` | 小程序页面路径 |
| `appattach.cdnthumburl` / `cdnthumbaeskey` / `cdnthumbmd5` | 缩略图，最小模板可先留空，若客户端不展示再补 |
| `weappinfo.version` / `type` | 参考实现 `version=896`、`type=2`，不同小程序可不同 |

发送时复用 `sendappmsg` 的 `SendAppMsgReq`，外层 `AppMsg.type` 先按参考实现默认 `5`，XML 内 `<type>33</type>`。

### 4.2 最小验证顺序

1. 先用文件传输助手发最小卡片（title/des/type/sourceusername/appid/pagepath）。
2. 若不显示：补 `appattach` 缩略图字段和 `weappinfo` 的 `version/type/appservicetype`。
3. 用真实小程序分享卡片抓一条完整 XML 做对照，逐个字段补齐。

## 5. 4.2.0.53 上待找的 hook 点

### 5.1 sendappmsg CGI 路径（send_xml / 小程序卡片）

1. 在 `Weixin.dll` 的 `.rdata` 搜索字符串 `/cgi-bin/micromsg-bin/sendappmsg`。
2. 找到引用它的描述符/handler（4.1.10.27 是 `0x36AF120` 附近的 submit primitive）。
3. 在 submit primitive 上做只读 Frida 观察，捕获 `network manager` 和 task 结构。
4. 参考 `mosheng` 的 task ctor / holder 三件套定位方式，重新确认：
   - task ctor：cgi type 222、endpoint、inner request、response holder
   - task vtable 6 槽
   - manager vtable[5] 下发
5. 先用一个自建 `SendAppMsgReq` 请求发文件传输助手，确认 `ret=0` 后再接 UI。

### 5.2 原生引用回复路径（推荐优先）

1. 以 `RulerCor/WeRC` 的 `native_profiles.rs` 中 4.2.0.53 `layout: 14` 档案为版本锚点（Weixin.dll SHA256 已给出）。
2. 对照 `native/helper/native/quote_send.h` / `native/message-bridge/quote.inc` 的调用顺序和对象校验。
3. 在 4.2.0.53 上重新定位以下函数（4.2.x 不同小版本地址可能变化）：
   - GetContext / GetProviderService / GetQuoteManager
   - Query original message by server_id
   - Describe source
   - ConstructQuote
   - send_text_on_task
4. 先只读验证 quote 对象的 `vtable+0x118/+0x300/+0xB0/+0x758` 字段，再调用发送。
5. 这条路径需要原消息已进入微信本地消息索引；GUI 监听到消息后，记录 `msg_id` 作为 `server_id` 备用。

## 6. 建议实现顺序

1. **先做 sendappmsg CGI 探测工具**（只读 Frida / 任务构造记录），确认 4.2.0.53 的 submit/task/holder 位置。
2. 实现 `send_xml`（先发到文件传输助手，验证 `ret=0`）。
3. 用同一底层实现小程序卡片 XML（最小模板 → 补缩略图）。
4. 引用回复优先采用 WeRC 的原生 quote 路径；如果 4.2.0.53 上调用链不可用，再退回 appmsg `type=57` XML。
5. 每一步保留 `status0` / CGI `ret` 和原始响应日志，避免再次出现 DoSend 假成功。

## 7. 备注

- `aixed/WeChat-Hook` 和 `Sapphire291` 的 `wx_send_xml.cpp` 属于旧 native 对象拼装路径；`mosheng` 的笔记明确记录过该路径在异步网络线程序列化时崩溃，不建议作为主线。
- `WeRC` 的消息卡片代码只用于**接收展示解析**，不能作为发送实现；引用回复才是可参考的发送代码。
- 千寻 Pro / `daenmax/qxpro-doc` 的 `sendXml`/`sendReferText` 可作为接口行为参考，但没有公开源码。

## 8. 4.2.0.53 实际还原记录（2026-11-30）

以下是直接从 `hook_dump.dll`（千寻 Pro `2.0.8.2` / `DaenWxHook 4.2.0.53` dump）还原出的发送链，地址均相对 `Weixin.dll`：

### 8.1 `appmsg_send` 到通用 CGI

```text
appmsg_send（hook_dump RVA 0xBE6A0）
  -> 构造 AppMsg / BaseRequest / SendAppMsgRequest protobuf
  -> 调用 cgi_send（hook_dump RVA 0xC3C50）
```

`cgi_send` 的任务构造顺序（hook 内部实现，4.2.0.53）：

```text
task = WxNew(0x140)
task_info = WxNew(0x50)（填 cgi id 0xDE、endpoint、len=32、cap=47）
TaskCtor(task, task_info)（Weixin.dll RVA 0x70C34E0）
task 的 16 槽 vtable 覆盖为：
  [0] 0x73364620（dtor，mov rax,rcx; ret）
  [1] 0x733F3470（serialize）
  [2] 0x733F3090（response）
  [3..15] 0x733AADE0（千寻内部公共槽）
task + 0x98 = task + 0xA8，task + 0xA8 = callback vtable（6 槽，
  0x733F4AD0 / 0x73334B00 / 0x73352BD0 各两份）
NetMgr = *(*)(Weixin.dll + 0xBB6B788) + 0x2C8
manager->vtable[0x28](manager, task) 下发
```

补充核对结果：

- `0x733AADE0` 就是 `mov eax,1; ret`，所以 task vtable `[3..15]` 是返回 1 的公共槽。
- `0x73364620` 是 `mov rax,rcx; ret`，即无操作析构。
- callback vtable 的 `0x73334B00` 是 `xor al,al; ret`（返回 0），`0x73352BD0` 是 `ret 0`。
- `0x733AA550(task, base, path)` 内部依次调用 `base+0xD3D8B0` 和 `base+0xD3DC50(context, [task+8], path)`，属于 task 的 URL/上下文设置；不是 PB 写入。
- `0x733F3470`（serialize 槽）从 hook 的 pending 表按 task 指针取预序列化字节，直接写 holder 结构：`[holder] -> buffer`，`buffer+0x0C/0x14` 写长度；不是调用 `holder_write`。

注意：以上是 **hook_dump 4.2.0.53** 的布局，不能套用 mosheng 4.1.10.27 的“6 槽 vtable + task+208 cbHolder”布局。

### 8.2 4.2.0.53 关键 RVA

| 符号 | RVA |
|---|---:|
| `WxNew` | `0x776931C` |
| `TaskCtor`（appmsg task） | `0x70C34E0` |
| `holder_write`（4.1.10.27 旧值，**4.2.0.53 不适用**） | `0x68F910` |
| `holder_size`（4.1.10.27 旧值，**4.2.0.53 不适用**） | `0x68F980` |
| `holder_data`（4.1.10.27 旧值，**4.2.0.53 不适用**） | `0x68F950` |
| NetMgr 全局指针槽 | `Weixin.dll + 0xBB6B788` |
| NetMgr 字段 | `+0x2C8` |
| NetMgr 下发槽 | `vtable + 0x28` |
| `SendAppMsgRequest` vtable（真实对象样例） | `0x9BC87A8`（rdata 附近） |

### 8.3 真实 `SendAppMsgRequest` 的 protobuf 结构（从真实引用回复抓取）

外层：

```text
field 1 = BaseRequest（68 字节，含 UIN / DeviceId / 设备类型等会话字段）
field 2 = AppMsg
field 5 = 空字符串
field 9 = 0
field 10 = 0
field 11 = 2
```

AppMsg：

```text
field 1  = fromusername（真实 wxid_xxx）
field 2  = 空字符串
field 3  = 0
field 4  = tousername
field 5  = type（引用回复为 57；小程序卡片 XML 内 type 为 33，外层值需实测）
field 6  = XML（只放 <appmsg>...</appmsg>，不要再套 <msg>）
field 7  = timestamp（秒）
field 8  = clientmsgid
field 10 = 1
field 12 = <msgsource><bizflag>0</bizflag></msgsource>
field 13/14/15 = 空字符串
```

BaseRequest 不能使用简化版（否则服务器 `ret=-2`）；必须使用当前登录会话的真实 BaseRequest 字节。hook_dump 内部有 `BaseRequest` 缓存，需在运行时从微信自己的请求缓存或首次真实 CGI 请求中捕获。

## 9. REA/Ghidra 反编译结果（hook_dump 4.2.0.53）

用 `rea decompile` 对 `hook_dump.dll` 的 `.text` 切片做 Ghidra 反编译，结果保存在 `target/refs/slices/`（gitignored）：

- `cgi_send_pe2.c`：`0x733F3C50` 通用 CGI 下发
- `appmsg_send.c`：`0x733EE6A0` 文本/XML appmsg 发送
- `appmsg_build.c`：`0x733EDF40` AppMsg protobuf 构造
- `task_serialize.c`：`0x733F3470` task serialize 槽
- `task_response.c`：`0x733F3090` task response 槽

已确认的 `cgi_send` 伪代码流程：

```text
task      = WxNew(0x140)
task_info = WxNew(0x50)
TaskCtor(task, task_info)
task->vtable = &DAT_7ffa73dfcef0      // 16 槽
task+0x98 = task+0xA8
task+0xA8 = &DAT_7ffa73dfcf70         // callback vtable
task+0xB0..+0xF0 = 0
task->prepare_context(task, base, path)   // 0x733AA550
manager->dispatch(manager, task, &status) // 0x733A5B70 -> vtable[0x28]
```

`0x733AA550` 的伪代码只有三行：

```text
context = (*(base+0xD3D8B0))()
if context != 0:
    (*(base+0xD3DC50))(context, *(u32*)(task+8), path)
```

callback vtable 的 `0x733F4AD0` 伪代码确认是复制构造：复制 0x50 字节，并把 dst 的
vtable 写回 `0x73DFCF70`；不是析构。

`task_info` 的真实字段（伪代码）：

```text
+0x00 u32 = cgi_type (0xDE)
+0x0C u32 = 1
+0x10 u32 = cgi_type
+0x14 u32 = 0
+0x18 ptr = endpoint string
+0x28 u64 = endpoint length (32)
+0x30 u64 = 0x2F (47)
+0x38 u8  = 0
```

`appmsg_send` 的真实顺序：

```text
0x733EDF40 -> 构造 AppMsg protobuf
0x733EE3B0 -> 与 BaseRequest 包装为 SendAppMsgRequest
0x733F3C50 -> cgi_send(0xDE, "/cgi-bin/micromsg-bin/sendappmsg", request, 15000)
```

`task_serialize` 的真实 holder 写法：

```text
buffer = *holder
if buffer:
  buffer->data (offset 0) = allocated_copy
  buffer->len  (offset 0x0C) = n
  buffer->cap  (offset 0x14) = n
```

这确认了不能走原生 task serialize，必须在 vtable slot[1] 用我们自己的实现写 holder。


