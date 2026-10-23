# 插件与协议适配 SDK

## 静态模块：仿照 NGINX filter chain

完整、会参与编译检查的示例在 `src/core/examples/custom_plugin.rs`：

```sh
# 终端一
cargo run --locked --example mock_upstream
# 终端二
cargo run --locked --example custom_plugin -- src/core/examples/plugin.toml
```

随后对 `/v1/chat/completions` 发送 README 中的请求，文本会变为大写。

### 注册与生命周期

1. `Registry::builtins()` 安装编译启用的内置协议（默认三个）；`Registry::default()` 配合 `register_adapter(Arc::new(restai::protocol::openai::Adapter))` 可显式只装配一个。
2. 实现 `Module`：提供唯一 `name()` 与 `create()` 工厂，调用 `register_module(Arc::new(...))` 注册。
3. 路由配置 `filters = ["first", "second"]` 明确启用与顺序。
4. 每请求调用工厂生成独立 `Filter`；同一请求的钩子顺序执行，无需为自身的增量状态上锁。
5. 响应 body 结束/失败/取消后，`on_finish` 逆序调用。不能阻塞、panic，不能把 SSE 状态存在全局静态变量中。

| 钩子 | 时机 |
| --- | --- |
| `on_request(ctx, &mut Value)` | 客户端 JSON 读取后、跨协议转换前；可以拒绝请求或改写 |
| `on_response(ctx, &mut Value)` | 普通响应转换为客户端 JSON 后 |
| `on_event(ctx, Event) -> Vec<Event>` | 转成客户端协议的完整 SSE 事件；可以丢弃/替换/扩展 |
| `on_billing(ctx, BillingInput)` | 转换前的原始上游 JSON/完整 SSE，提取部分累计计费快照；需显式声明 needs_billing |
| `on_finish(&ctx)` | RAII 生命周期结束；观察终态 |

`RequestContext` 提供 request id、路由、客户端 model、显式 phase、起始时间、每请求 metadata 和 billing 快照。`on_request` 时 model 尚待解析，按需读取 JSON 字段。`on_finish` 无返回值，也不能产生额外 body；需要结束阶段消息的高级扩展应自定义 StreamEncoder。

装载 SSE filter 会启用增量 SSE 解析，即使两边协议相同；这会规范化换行和未知 SSE 字段，不再保证 wire byte-exact。模块必须自己判断协议事件，例如 OpenAI 的 `choices: []` usage chunk 和 `[DONE]`。输出扩展受限，但插件本身是可信原生代码，不是隔离沙箱。

## WebSocket 过滤器（Rust / JS）

`openai-responses-ws`、`openai-realtime`、`gemini-live` 及已支持的 OpenAI↔Gemini 实时转换都复用 `Registry::register_module` / 路由 `filters`。为防误用，WS 路由上的每个模块必须显式支持 WS，否则配置拒绝。HTTP/JSON/SSE hooks 不在 WS 上隐式调用。

```rust,ignore
impl restai::plugin::Filter for MyFilter {
    fn needs_websocket(&self) -> bool { true }
    fn on_ws_open(&mut self, ctx: &mut restai::plugin::RequestContext,
        session: &restai::plugin::WebSocketSession) -> restai::Result<()> {
        // session: client_protocol/upstream_protocol/model，无认证信息
        Ok(())
    }
    fn on_ws_message(&mut self, ctx: &mut restai::plugin::RequestContext,
        direction: restai::plugin::WebSocketDirection, message: serde_json::Value)
        -> restai::Result<Vec<serde_json::Value>> { Ok(vec![message]) }
    fn on_ws_close(&mut self, ctx: &restai::plugin::RequestContext)
        -> restai::Result<()> { Ok(()) }
}
```

异步实现声明 asynchronous，并覆盖对应 `on_ws_*_async`。open 在上游连接/下游 101 前按顺序执行，message 按顺序处理完整 JSON，可 drop/replace/expand；close 接受后结束时逆序 best-effort 执行，整个链超时 100ms，不能保证取消/握手失败时运行。on_finish 由 RAII 逆序执行，即使任务被取消也会清理持有资源；原生代码仍为受信任模块，不能阻塞线程。

Client 方向在转换前，Upstream 方向在可信用量读取后、转换前。上游计费证据不来自可变 ctx.billing 或脚本；跨协议控制/usage 帧须保持一进一出且完全相同，以免假造终态或丢失 setup。输出最多 64 个 JSON 对象且聚合字节受 max_event_bytes 限制。三种协议的每连接状态独立，Responses 不与语音协议互转。协议、财务与取消边界见 [websocket.md](websocket.md)，JS 签名见 [javascript.md](javascript.md)。

## 自定义协议

实现公开 `ProtocolAdapter`：

- `request_metadata(&Value, path) -> RequestMetadata`：默认读取 model/stream，可覆盖以适配自定义结构
- `decode_request(Value) -> GenerateRequest`
- `encode_request(&GenerateRequest) -> Value`
- `decode_response(Value) -> Completion`
- `encode_response(&Completion) -> Value`
- `stream_decoder(limit) -> Box<dyn StreamDecoder>`
- `stream_encoder(model, include_usage, limit) -> Box<dyn StreamEncoder>`

通过 `Registry::register_adapter` 注册唯一名称，在路由 `client_protocol/upstream_protocol` 中引用。配置加载与 registry validation 分离。Rust 自定义协议/过滤器需要注册到自定义启动入口；JS 协议/过滤器可由内置 CLI 的 [[javascript]] 配置安装。

StreamDecoder 每次接收完整 `sse::Event`，产生标准 `Delta`；`finish()` 验证 EOF，`is_complete()` 可在收到原生终止标记后请求提前释放上游。StreamEncoder 持有独立请求状态，不能跨连接复用。必须限制工具参数/元数据累积，正确区分 Finish 与 End，不得默默吞掉未知语义。

当前 HTTP/聊天适配器使用固定 POST JSON 上游（独立 WS transport 见上节），未知协议默认采用 Bearer 鉴权。HTTP method 仍固定为 POST；原生适配器现在可通过配置阶段的 `upstream_urls(url, model)`、`upstream_headers(key)` 扩展 stream/non-stream URL 和鉴权头，使用 `validate_client_path` / `path_metadata` 声明 URL 路由元数据，`error_body` 定义脱敏错误 envelope。默认实现保持固定 URL + Bearer 的旧行为，既有实现不必新增方法。未来可以引入版本化 WASM host ABI；当前没有承诺不稳定 Rust dylib ABI。

协议转换原则是“显式支持的公共子集 + 明确报错 + 同协议透传兜底”，不是声称不同厂商协议无损等价。

## 性能能力声明（兼容默认行为）

`Filter` 增加 `needs_request_json()`、`needs_response_json()`、`needs_sse_events()`，默认均为 true 以兼容已有钩子实现。只做 SSE 改写的模块应令 `needs_request_json()` 返回 false；只观察结束状态的模块可三项都返回 false，从而不意外关闭透明快路径。相应钩子在返回 false 时不会调用。

ProtocolAdapter 增加可覆盖的 `decode_request_buffer` / `decode_response_buffer`；默认包装旧 Value 接口，内置实现用 simd-json tape 借用读取。StreamDecoder 增加 `transcode` / `transcode_into`，StreamEncoder 增加借用 text/arguments 及 into 方法；默认包装原 Delta API，已有实现仍可编译，内置实现使用融合路径并避免中间 owned String。

插件如需自行解析 JSON，建议使用 `restai::json::from_slice` 或 `with_bytes/with_tape`；有权获得唯一可变输入时用 `from_mut_slice`。simd-json 会原地解转义，绝不能把被修改过的 JSON slab 当作原始 wire 直接转发。读取 borrowed view 之后必须在回调内完成消费，或显式复制需要跨生命周期的字段。


## JavaScript 与异步扩展

已实现 QuickJS JS 协议、异步 fetch、on_billing 和内置 njs 风格标准库子集（精确 API/权限见 javascript-standard-library.md），完整配置/协议模型/生命周期说明见 javascript.md；示例为 src/core/examples/custom_protocol.js、src/core/examples/javascript.toml，Rust 私有协议示例为 src/core/examples/custom_protocol.rs。

同步 Rust 方法保持默认兼容。原生实现需要异步 I/O 时声明 asynchronous() 并覆盖对应 *_async（返回 BoxFuture）；现有同步方法仍可不变。外部 SDK 使用者必须检查 asynchronous() 或调用异步 companion，不能用同步 filter_events 调用 JS 插件。JS 同步入口明确报错，不会静默绕过过滤逻辑。

原生 on_finish 仍同步、逆序、RAII 调用，不应发送阻塞网络请求。on_billing 是上游数据观察钩子，不是 exactly-once 结算。billing-only SSE 路径保留原字节，区别于会规范化 SSE 的 on_event。


宿主 JSON/标准协议复用接口、raw 输入、流式 codec/append、批量 API 及 context/计费订阅见 [javascript-host.md](javascript-host.md)，完整私有 envelope 示例为 src/core/examples/host_protocol.js。原生 Filter 可选 batch_sse/on_events_async，StreamEncoder 可覆盖 encode_many_async；默认实现兼容旧逐事件/delta 路径，并增量限制累计输出。


## 内置协议按需引入

见 README“协议模块”。独立入口为 `protocol::openai::Adapter`、`protocol::anthropic::Adapter`、`protocol::gemini::Adapter`，对应同名的 `protocol-*` Cargo feature。模块均为无状态 descriptor，状态由 `stream_decoder` / `stream_encoder` 每请求创建；不可在 registry 中共享可变流状态。`BuiltinAdapter` 仅为旧 SDK 的兼容分发层，registry 默认直接注册具体模块。

`--no-default-features` 是零内置协议核心；仅禁 JS 但保留三协议要用 `--no-default-features --features protocols`。JS 本身不隐式启用任何标准协议，`restai:protocol` 访问未编译协议时立即报错。`Registry::default()` 只控制装配，不会从已经启用的 Cargo feature 中删除代码；要裁剪二进制还需设置 features。
