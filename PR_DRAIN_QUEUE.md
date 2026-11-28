# perf(hook): 一次借线程循环排空发送队列

## 背景

`wxmsg-hook` 当前的发送路径是：**每条消息触发一次 `GetCoroCtx` 断点，然后重新走一遍四步链**。

```rust
// 现状（crates/wxmsg-hook/src/lib.rs，VEH 的 send_target 分支）
if address == send_target {
    write_byte(send_target, orig);
    if !SENDING.swap(true) {
        let message = queue.pop_front();      // 只取一条
        if let Some(message) = message {
            send_one(base, &message);         // send_one 内部重新 GetCoroCtx/GetMsgSvc/GetMsgCtx
        }
        SENDING.store(false);
    }
}
```

```rust
// send_object 内部（现状）
p_coro(&mut coro);        // GetCoroCtx
p_svc(coro.p, &mut svc);  // GetMsgSvc
p_msg(svc.p, &mut ctx);   // GetMsgCtx
p_send(ctx.p, status, &mut vec, 1);  // DoSend
```

**问题**：发 N 条消息 → 触发 N 次断点 → 走 N 次四步链。
`GetCoroCtx` 每秒被微信调用数千次，每次触发都要进 VEH、还原字节、单步、重挂；高频发送时这部分开销随队列长度线性增长。

## 改动

**一次借线程、ctx 只取一次，然后循环排空队列（单批上限 64 条）。**

```rust
// 改后（VEH 的 send_target 分支）
if !STOPPING.load(Ordering::SeqCst) && !SENDING.swap(true, Ordering::SeqCst) {
    let base = BASE.load(Ordering::SeqCst);
    let ctx = borrow_ctx(base);            // ★ 只借一次
    if let Some(ctx) = ctx {
        for _ in 0..64 {                   // ★ 循环排空
            let Some(message) = pop_front() else { break };
            let ok = send_one_with_ctx(base, ctx, &message);  // ★ 复用 ctx
            // ... ack / 重试
        }
    }
    SENDING.store(false, Ordering::SeqCst);
}
```

### 具体重构

| 改动 | 说明 |
|---|---|
| 新增 `borrow_ctx(base)` | 四步链前三步（`GetCoroCtx` → `GetMsgSvc` → `GetMsgCtx`），返回 `Option<*mut c_void>` |
| 新增 `send_object_with_ctx(base, ctx, ...)` | 四步链第四步（`DoSend`），用传入的 ctx |
| 新增 `send_one_with_ctx` / `send_text_with_ctx` / `send_image_with_ctx` / `send_video_with_ctx` | 各类型的「用已有 ctx 发送」版本 |
| 移除 `send_text_one` / `send_image_one` / `send_video_one` / `send_object` | 拆分后无调用者 |
| 失败重试时 `break` 退出当前批 | 避免同一批内反复重试同一条消息 |

**行为不变**：单条发送的语义、字段偏移、`status0` 判定、ACK 格式、重试次数（3 次）全部保持原样。

## 效果

| 场景 | 改前 | 改后 |
|---|---|---|
| 发 1 条 | 1 次断点 + 1 次四步链 | 1 次断点 + 1 次四步链（相同）|
| 发 10 条 | **10 次断点 + 10 次四步链** | **1~10 次断点 + 1~10 次四步链**（取决于消息到达时机）|
| 发 100 条积压 | 100 次断点 + 100 次四步链 | **2 次断点 + 2 次四步链**（64 + 36）|

**关键收益**：积压场景下，四步链调用次数从 O(N) 降到 O(N/64)。

## 安全性

| 项 | 说明 |
|---|---|
| **ctx 生命周期** | ctx 在同一个 VEH 回调内使用完毕，不跨线程、不跨断点，**不缓存到全局**（缓存会导致崩溃）|
| **单批上限** | 64 条，避免长时间占用微信协程线程导致 UI 卡顿 |
| **防重入** | 保留 `SENDING` 原子标志 |
| **异常安全** | 保留 `catch_unwind`，单条失败不影响后续 |
| **失败重试** | 保留原逻辑（`attempts < 3`），但改为退出当前批，下个断点再试 |

## 测试建议

1. `cargo check --workspace --all-targets --target x86_64-pc-windows-msvc`
2. 单条发送：`send_text("filehelper", "hello")` → 确认收到
3. 批量发送：连续 `send_text` 20 条 → 确认全部收到、顺序正确
4. 图片/视频：各发 1 条 → 确认收到
5. 观察日志：确认一次断点内处理多条消息

## 未验证

- 本机无 Rust 工具链（`cargo` 不在 PATH），**未做本地编译验证**，仅做了括号平衡和函数引用检查
- 建议 CI 或本地跑一次 `cargo check` 后再合入

## 相关

- 该优化对齐 DaenWxHook 的「一次借线程、ctx 拿一次、循环排空队列」四步驱动做法
- `docs/appmsg-send-port.md` 第 2 节记录的四步链 RVA 未改动
