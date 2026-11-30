# 联系人 / 群 / 群成员资料逆向记录

> 目标：获取联系人列表、群列表、联系人或群资料、群成员列表；重点是 wxid、昵称、群昵称、头像 URL。

## 1. hook_dump 4.2.0.53 中现成的 handler

千寻 `hook_dump.dll` 的 API 表里已经存在以下入口（RVA 基于 hook_dump 静态基址 `0x7ffa73330000`）：

| API | handler RVA | 说明 |
|---|---:|---|
| `getSelfInfo` | `0x73374390` | 自己的资料 |
| `getFriendList` | `0x73387D80` | 好友列表 |
| `getGroupList` | `0x73387DA0` | 群列表 |
| `queryObj` | `0x73389040` | 按 wxid 查联系人资料 |
| `queryGroup` | `0x73387DC0` | 按群 ID 查群资料 |
| `getMemberList` | `0x7338ED40` | 按群 ID 查群成员列表 |
| `getMemberNick` | `0x7338F9B0` | 查某成员在群里的群昵称 |

`getFriendList` / `getGroupList` 只是薄封装，核心是 `0x73386CE0`：

```text
getFriendList -> 0x73386CE0(out, req, 0)
getGroupList  -> 0x73386CE0(out, req, 1)
```

`0x73386CE0` 内部使用 `getFriendList` / `getGroupList` 字符串和联系人对象字段做 JSON 输出。

## 2. 输出字段

hook_dump 中可直接看到的资料字段（位于 `.rdata` 0x146e00 附近）：

```text
wxid
wxNum
nick
remark
nickBrief
nickWhole
remarkBrief
remarkWhole
enBrief
enWhole
v3
v4
sign
country
province
city
momentsBackgroudImgUrl
avatarMinUrl
avatarMaxUrl
sex
groupMemberNum
groupManger
groupMangerNum
groupMangerList
```

群成员相关：

- `getMemberList` 输出数组，元素含 `{"wxid": ...}`
- `getMemberNick` 输出 `{"wxid": ..., "groupNick": ...}`

因此“传群 ID 拿群成员列表，再按 wxid 拿头像/昵称/群昵称”在 hook_dump 中确实有现成 handler。

## 3. 参考工程里已经可用的实现

`target/refs/WechatHook4.1.10.27/src/GetSelfProfile.cpp` 有一整套现成 HTTP API：

- `POST /GetContacts`：分页获取联系人快照
- `POST /GetContact`：按 `wxid` 查单个联系人
- `POST /GetSelfProfile`：自己的资料

它的抓取方式不是直接读数据库文件，而是：

```text
RunSqlQueryOnSqliteThread("MicroMsg.db", "SELECT * FROM Contact", ...)
```

也就是把只读 SQL 投递到微信自己的 SQLite 工作线程执行，避免 HTTP 线程直接碰 SQLite 连接。

它从 Contact 行读取：

```text
UserName / username / wxid
Alias
NickName
Remark
BigHeadImgUrl
SmallHeadImgUrl
Sex
Province / City
Signature
```

对应到 hook_dump 字段就是 `avatarMaxUrl` / `avatarMinUrl`、`nick`、`remark`、`sign` 等。

## 4. 群成员资料的可行路线

hook_dump 的 `getMemberList` / `getMemberNick` 证明微信内部存在“按群 ID 取成员、按 room+wxid 取群昵称”的对象方法。它对应的具体内部 native 调用还需要继续还原：

- `0x73392DE0`：getMemberList 主取数路径
- `0x73392B80`：输入参数/群 ID 解析
- `0x73391C80`：成员列表回退/补充路径
- `0x73392AA0`：成员昵称查询（`getNick`）

从 hook_dump 的字符串可以确认它输出的群成员记录带 `groupNick`，且群资料记录带 `groupMemberNum`、`groupMangerList` 等字段。

`WechatHook4.1.10.27` 的 `GetSelfProfile.cpp` 只覆盖 Contact 表，不包含群成员列表；但它证明了 SQLite 线程查询路线可用于联系人/自己资料。如果 4.2.0.53 的 `contact.db` 中存在 ChatRoom / ChatRoomMember 表，可以直接用同一 `RunSqlQueryOnSqliteThread` 路线查群成员；否则需要走 hook_dump 的 native handler 路线。

## 5. 建议的 Rust API 设计

```text
GET  /contacts?offset=&limit=
GET  /contact?wxid=
GET  /groups?offset=&limit=
GET  /group?room=
GET  /group/members?room=
GET  /group/member?room=&wxid=
GET  /self/profile
```

字段统一：

```json
{
  "wxid": "wxid_xxx",
  "nick": "...",
  "remark": "...",
  "groupNick": "...",
  "avatarMinUrl": "https://...",
  "avatarMaxUrl": "https://...",
  "sex": 0
}
```

实现优先级：

1. 先用 `GetSelfProfile.cpp` 的 SQLite Contact 路线做 `/contacts`、`/contact`、`/self/profile`；
2. 群列表和群资料优先复用 hook_dump 的 `getGroupList` / `queryGroup` 字段；
3. 群成员列表按 hook_dump `getMemberList` 的 native 路径还原，或先查 `contact.db` 的 ChatRoom 相关表验证；
4. `getMemberNick` 直接对应群昵称接口，优先做成独立 `/group/member`。

## 6. 当前结论

- 千寻 hook_dump 里**有现成的** `getMemberList`、`getMemberNick`、`queryObj`、`queryGroup`，可直接作为行为参考。
- `WechatHook4.1.10.27` 里**有现成的** `GetContacts` / `GetContact` / `GetSelfProfile` SQLite 实现，但只覆盖联系人，不覆盖群成员。
- 所以“给群 ID 拿群成员列表”优先逆向 hook_dump 的 `0x7338ED40`；“按 wxid 拿头像昵称”可以直接复用 Contact 表 SQLite 路线；“群昵称”对应 `0x7338F9B0`。

## 7. 接口收敛

按项目约定不使用子路由，统一使用下划线命名：

`	ext
GET /get_self_profile
GET /get_contacts
GET /get_contact?wxid=...
GET /get_group_members?room_wxid=...
`

测试群：50346611094@chatroom。

## 8. 4.2.0.53 SQLite API 偏移（hook_dump 反汇编）

hook_dump 的 DB hook 初始化代码确认了 Weixin.dll 4.2.0.53 的 SQLite 函数偏移：

`	ext
sqlite3_open_v2   base + 0x35C8B60
sqlite3_prepare   base + 0x5A6C5F0
sqlite3_step      base + 0x5A402F0
sqlite3_column_count base + 0x5A41270
sqlite3_column_name  base + 0x5A41900
sqlite3_column_type  base + 0x5A41870
sqlite3_column_text  base + 0x5A41690
sqlite3_column_bytes base + 0x5A41380
`

这些是 4.2.0.53 的 Weixin.dll 偏移，不是 4.1.10.27 的旧值。
