# JavaScript 自定义协议、fetch 与计费 SDK（v1）

内置 njs 风格标准库（Buffer、crypto/WebCrypto、编码、querystring、xml、zlib、受限 fs/process）的精确兼容范围与授权示例见 [javascript-standard-library.md](javascript-standard-library.md)。

宿主 SIMD JSON/标准协议/SSE codec、raw 模式、批量 API 与 state 规则见 [javascript-host.md](javascript-host.md)。

## 1. 边界与启用方式

核心 Rust 只内置 OpenAI Chat Completions、Anthropic Messages、Gemini；私有协议由用户实现 JS `protocol` 或 Rust `ProtocolAdapter`，两者都可用作 `client_protocol` / `upstream_protocol`。JS 自定义协议的 transport 仍是 POST JSON + HTTP SSE，不包含任意 gRPC/WebSocket/自定义二进制 framing。另行实现的 [原生 WebSocket 会话](websocket.md) 支持显式 WS filters，但不经过 JS 聊天 protocol codec 或 SSE hooks。内置协议可按 Cargo feature 独立裁剪；原生适配器可在路由准备阶段提供 URL/鉴权头，JS 配置仍采用固定上游。

默认 feature `javascript` 嵌入 QuickJS-NG 0.15.1（rquickjs 0.12.2，含本地原生惰性数据属性补丁）。不需要 Node.js。纯原生构建：

```sh
cargo build --locked --no-default-features --features protocols
# 测试此二进制时跳过 JS 场景：
python3 scripts/smoke.py --skip-js
```

CLI 支持 `-s reload` 重新读取 TOML/JS 并原子发布新快照；校验失败保留旧配置，已开始的请求/SSE 使用旧脚本直至结束。JS 相对路径始终基于 TOML 所在目录；旧 SDK `runtime::run` 不自动安装文件重载，文件驱动入口为 `runtime::run_config`。

配置未使用 JS 的路由不创建 VM。纯原生构建遇到非空 JS 配置会明确拒绝，不静默忽略。

```toml
[[javascript]]
name = "private-billing"
path = "private.js"                 # 相对于此 TOML 文件所在目录
protocol = "private"                # 注册导出的 protocol 对象；可省略
filter = true                       # 注册导出的 hooks 对象；默认 false
max_instances = 64                   # 此脚本跨 worker 的活跃 VM 总数；满时 fail-fast
memory_limit = 16777216              # 每 VM 的 QuickJS heap 预算，不是网关 RSS 上限
stack_limit = 262144
max_value_bytes = 1048576            # 单次输入/上下文、输出+状态编码预算
max_interrupts = 100                 # 每钩子引擎中断回调次数；不是 JS 语句的精确数量
timeout_ms = 1000                   # 初始化/排队/钩子的 wall timeout
execution = "isolated"             # 默认：专用有界 JS executor；inline 会阻塞网络 worker
raw_protocol = false                # true：decode_request/decode_response 收原始 JSON 文本
# context_fields = ["request_id", "billing"]  # 可选投影；省略 = 全部
# billing_events = ["message_start", "message_delta"] # 可选 SSE 计费订阅

[javascript.network]
allow_origins = ["https://policy.example.com"]
timeout_ms = 500
max_requests = 16                    # 每 VM 会话，不是整个网关/租户的请求配额
max_concurrent = 4                   # 每 VM 会话，超限不隐式排队
max_request_bytes = 262144
max_response_bytes = 1048576

[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
upstream_protocol = "private"
upstream_url = "https://model.example.com/infer"
filters = ["private-billing"]
```

单个脚本可以只导出协议、只导出钩子，或同时导出两者。安装操作先在临时 registry 校验所有脚本及导出，全部成功后才提交；模块顶层不允许 fetch。CLI `--check` 会编译、执行顶层声明并验证导出，但不会开放网络。

嵌入式 Rust 启动入口必须在 `config.validate` / `runtime::run` 前调用：

```rust,no_run
let mut registry = restai::plugin::Registry::builtins();
restai::javascript::install(&mut registry, &config.javascript, config_directory).await?;
restai::runtime::run(config, registry).await?;
```

## 2. 自定义协议对象

导出命名对象 `protocol`，七个方法都必须存在；方法均可是 `async`：

| 方法 | 输入 → 输出 |
| --- | --- |
| `decode_request(wire, state, context)` | 私有 JSON → `GenerateRequest` |
| `encode_request(request, state, context)` | `GenerateRequest` → 私有 JSON |
| `decode_response(wire, state, context)` | 私有 JSON → `Completion` |
| `encode_response(response, state, context)` | `Completion` → 私有 JSON |
| `decode_event(event, state, context)` | 完整上游 SSE 事件 → `Delta[]` |
| `encode_delta(delta, state, context)` | 标准 `Delta` → SSE 事件数组 |
| `finish(null, state, context)` | EOF 校验 → 最后若干 `Delta`，不能掩盖截断 |

`GenerateRequest` 示例：

```javascript
{
    model: "private-model", stream: true,
    messages: [{role: "user", content: [{type: "text", value: "hello"}]}],
    max_tokens: 128, include_usage: true,
    // 可省略的集合默认空；Option 字段可省略或为 null：
    stop: [], tools: [], temperature: null, top_p: null, tool_choice: null
}
```

标准 canonical 对象的未知字段会被拒绝，不静默丢弃用户扩展语义。私有扩展应由用户明确映射到支持的语义或计费 metadata。

Content 使用 `{type, value}` 标签：`text` / `tool_call` / `tool_result`。工具参数、结果等结构与公开 Rust 类型一致，不能把未知多模态语义静默降级为文本。

`Completion` 包含 `id/model/content/reason/usage`。`reason` 为 `stop/length/tool_calls/content_filter`；`usage` 为 `{input, output}`，计费细分不应强塞进这两个字段。

`Delta` 使用 `{type, value}`：

```javascript
{type: "start", value: {id: "req-1", model: "m", usage: {input: 0, output: 0}}}
{type: "text", value: "hello"}
{type: "tool_start", value: {index: 0, id: "call-1", name: "search"}}
{type: "tool_arguments", value: {index: 0, json: '{"q":'}}
{type: "usage", value: {input: 5, output: 2}}
{type: "finish", value: "stop"}
{type: "end"}
```

SSE 事件对象包含 `event/data/id/retry/data_present/comments`。`data` 是字符串，`data_present` 默认 true，其他元数据可省略。事件分帧、UTF-8、半包由 Rust 处理，JS 不接收任意 TCP/HTTP 分片。`Finish` 与 `End` 必须区分，工具索引状态和截断校验由自定义协议作者维护；返回 End 会使网关提前结束上游读取。

可额外导出 `encode_deltas(deltas, state, context)` 一次编码当前批次，仍保留 encode_delta 作为兼容接口。

每个流式 decoder/encoder 在该请求内保留独立 `state` 和 VM，不跨请求复用。普通请求/响应转换是独立会话，不保证与流式 codec 共享 state。encoder 的 `context` 包含客户端 `model/include_usage`；其他协议转换的 context 当前为空。

完整示例：`src/core/examples/custom_protocol.js`。从 mock 运行：

```sh
cargo run --locked --example mock_upstream
cargo run --locked -- --config src/core/examples/javascript.toml
```

mock 的 `/custom` 不是标准 API，按私有格式返回 JSON/SSE；网关通过 JS 适配后返回 OpenAI 协议。

Rust 实现示例：`src/core/examples/custom_protocol.rs` + `src/core/examples/rust_protocol.toml`，私有 `{payload: ...}` 格式仅定义在示例里，没有进入核心标准协议列表。Rust 旧同步 API 保持可用；需要异步 I/O 的原生适配器可覆盖 `*_async` 方法并声明 `asynchronous() == true`。

## 3. 过滤器与异步 fetch

导出命名对象 `hooks`，按实际函数自动声明解析能力：

```javascript
export const hooks = {
    async on_request(request, state, context) {
        const response = await fetch("https://policy.example.com/check", {
            method: "POST",
            headers: {"content-type": "application/json"},
            body: JSON.stringify({model: request.model, request_id: context.request_id})
        });
        if (!response.ok) throw new Error("policy service failed");
        const policy = await response.json();
        if (!policy.allowed) throw new Error("policy denied");
        state.policy = policy; // 同一请求后续 hooks 可读取，不能启动后台任务
        return request;
    },
    on_response(response, state, context) {
        return response;
    },
    on_event(event, state, context) {
        if (event.data === "[DONE]") return; // undefined/null = 原样保留
        return [event];                     // [] = 丢弃，可扩展为多个事件
    }
};
```

`on_request/on_response` 返回新 JSON；undefined/null 保持原输入。修改对象后必须返回它。`on_event` 的 undefined/null 保留原始 Event（包含 comments/id/retry），数组表示替换/扩展。

可选 `on_events(events, state, context)` 优先处理当前已就绪批次，不等待额外 token；undefined/null 保留整批，[] 丢弃。state 为增量计量的受限 JSON 树，外部对象赋值采用快照复制；codec/Buffer/CryptoKey 等非 JSON 资源放在请求隔离的模块局部变量。详见宿主 SDK 文档。

`context` 提供 `request_id`（十进制字符串，避免 JS 整数精度问题）、`route/client_model/phase/billing/metadata` 的快照，修改快照不会直接改写宿主上下文。每个请求的同一个 filter 实例共享 state；不同 filter 和请求互不共享 VM 或模块全局变量。

v1 没有异步 JS `on_finish`：RAII Drop 无法等待网络。Rust `on_finish` 仍可观察完成/失败/取消后的最终 billing；需要最终投递的宿主应自行提供持久化队列/账务服务，不能依赖未 await 的 fetch。

### 按访问惰性输入桥接

插件输入和 `context` 使用自适应桥接：小输入保留直接 Serde → QuickJS 转换；较大的对象/数组使用 QuickJS 原生 AUTOINIT 数据属性，只在读取属性时创建对应 JS 值，子容器继续按需转换。宿主输入不再包装 JS Proxy，真实 Object/Array 保留键、数组长度、原型、描述符与重复访问身份。覆盖/删除未读自有属性可直接丢弃旧值，无需展开全容器；属性定义/冻结仍遵循普通对象语义，数组缩短不会复活旧元素。state 的独立计量 Proxy 和用户创建的 Proxy 不受此项替换影响。

这不是零拷贝，也不是跳过校验：完整输入与 context 仍在执行 hook 前共用字节预算，并检查深度、安全整数。未访问的非法分支同样拒绝。JS 保存旧输入/上下文后，后续 hook 仍读取独立快照，修改不会写回 Rust；返回 undefined 的原样保留规则不变。

QuickJS 不计量 Rust 回调捕获的内存，因此每 VM 另有一个以 `memory_limit` 为上限的宿主快照保留预算，涵盖 arena 容量及保守的回调开销预留；它与 QuickJS heap 预算分别计量，不是总 RSS 上限。快照随最后一个引用/VM 释放；宿主预算不足时回退到原有、由 QuickJS heap 计量的直接桥接，不绕过 `max_value_bytes`。这是额外的有界宿主内存，不应把配置数值理解为两者合计上限。

收益主要面向“大对象、只读取少数字段”。完整遍历仍有快照、逐属性 metadata/回调及输出分配成本，可能比直接桥接慢；未读输出子树可走共享宿主 visitor，不会宣称所有插件自动变快。当前实现、同批对照与限制见 [javascript-quickjs-native-optimization.md](javascript-quickjs-native-optimization.md)，历史 Proxy 实验见 [javascript-lazy-optimization.md](javascript-lazy-optimization.md)。宿主显式 `json.parse/get` 等 API 不因此自动切换为惰性输入。

### WebSocket hooks

三种内置 WS 协议（Responses WS、OpenAI Realtime、Gemini Live）以及已支持的实时跨厂商转换都可用路由 `filters` 挂载以下钩子；旧 JSON/SSE 钩子不自动作用于 WS。

```javascript
export const hooks = {
    on_ws_open(info, state, context) {
        // info = {client_protocol, upstream_protocol, model}，不含凭据
        state.received = 0;
    },
    async on_ws_message({direction, message}, state, context) {
        // direction = "client" 或 "upstream"；收到该侧的原始厂商 JSON。
        state.received++;
        return [message]; // [] 丢弃；[a,b] 扩展；undefined/null 保留原始对象
    },
    on_ws_close({phase}, state, context) {
        state.phase = phase; // best-effort，不是持久财务完成通知
    }
};
```

WS-only 导出有效；每连接持有同一个 VM/state，不同连接不共享模块全局变量。返回必须为对象数组，最多 64 条且聚合字节不超过网关 max_event_bytes；JS 自身 max_value_bytes/超时/实例数等限制仍独立生效。修改 message 后必须返回数组；undefined 不保留对输入对象的原地修改。

上游 usage 先由可信 Rust meter 读取才调用脚本，脚本改写不能篡改结算。跨协议控制帧（setup/终态/usage 等）须原样保留，不允许通过 drop/expand/inject 改变状态机；违规关闭。客户端过滤后还需通过实际供应商模型/计费策略校验。open 可拒绝 101，close 逆序且整个链最多等待 100ms；异常/取消/进程退出并不保证 close 执行，VM 仍走取消安全清理。WS 不调用 HTTP on_billing，不能把 context.billing 当真实 WS 费用。

离线示例：`src/core/examples/websocket-cross.toml`、`src/core/examples/websocket_filter.js`；范围与取消差异见 [websocket.md](websocket.md)。

### fetch 支持范围

- `fetch(url, {method, headers, body})` 返回 Promise；body 当前只支持字符串，默认 GET。
- Response 提供 `status/ok/url/headers.get(name)/bodyUsed`，以及异步 `text()/json()`，body 只能消费一次。
- 目前是有界缓冲的 UTF-8 text/JSON response，不是完整 WHATWG Fetch；没有 ReadableStream、ArrayBuffer、FormData、AbortController、浏览器 cookie jar。
- HTTP 4xx/5xx 返回 Response，由脚本检查 `ok`；网络错误、超时、配额超限拒绝 Promise。
- 初始模块执行阶段禁止 fetch；所有钩子和协议方法必须 await 自己的异步工作，未完成后台 job 会导致会话失败，不提供 detach/fire-and-forget。

### 网络策略

默认 `allow_origins = []`，不会隐式开放公网。只允许精确的 HTTP(S) origin（scheme、host、有效 port），允许显式配置 loopback 用于内网服务/本地测试。禁重定向、环境代理、userinfo/fragment URL、CONNECT/TRACE、传输控制 header；不自动转发上游 API key 或客户端 Authorization。

`allow_origins` 是 origin allowlist，**不是 DNS/IP 级 SSRF 隔离**：被允许域名解析到内网地址仍会连接；生产部署需可信 DNS 和出站防火墙。脚本是受信任扩展，VM 资源预算不是进程级敌对租户沙箱，也不提供持久化网络投递保证。

## 4. on_billing：原始上游计费信息提取

JS 钩子签名：`on_billing(packet, state, context)`，允许 async/fetch；Rust 钩子为 `Filter::on_billing(ctx, BillingInput)`，声明 `needs_billing() == true`。原生异步实现覆盖 `on_billing_async` 并声明 `asynchronous() == true`。

```javascript
export const hooks = {
    on_billing(packet, state, context) {
        // packet.protocol 是上游协议；source 是 response 或 sse。
        // SSE comment 或供应商终止标记不一定是 JSON，需自己判断。
        if (packet.protocol !== "private" || !packet.data) return;
        const wire = JSON.parse(packet.data);
        if (!wire.meter) return;
        return {
            input_tokens: wire.meter.input,
            output_tokens: wire.meter.output,
            amount: wire.meter.cost, // 例如 "0.0012"，用十进制字符串
            currency: "USD",
            metadata: {provider_request_id: wire.id}
        };
    }
};
```

时序：读取成功响应 JSON/完整上游 SSE → 内置标准 usage 观察 → on_billing → 协议转换 → 下游普通响应/事件钩子。因此，客户端关闭 include_usage 或过滤器删掉 usage 不会抹去已经观察到的账务快照。上游本身不返回的用量不会被凭空补齐；OpenAI 原生 SSE 若未请求 include_usage，可能没有最终 usage。

返回值是**部分累计快照**，不是每事件增量扣费指令。缺失字段保留已有值；重复累计 usage 不相加。内置观察 OpenAI/Anthropic/Gemini 的 input/output/cache 计数，Anthropic input 合并 cache read/creation，并保留细分。

`RequestContext.billing` 保存 `input_tokens/output_tokens/cached_input_tokens/cache_creation_input_tokens/amount/currency/metadata`；未知是 None/null，不是零。amount 使用字符串且不自动定价、扣款。提取数据来自上游，不是经过下游过滤器变换后的响应。

普通响应调用一次；默认 SSE 每个完整上游事件调用一次。配置 billing_events 可显式只订阅指定 event 名称，内置 usage 观察不会因此关闭。它不是“请求结束恰好一次”通知，可能在一次流中多次返回快照。失败/取消时，只保留已经观察到的部分，不捏造成功、最终用量或退款。上游非 2xx 响应目前仍按原脱敏错误路径处理，不读取其 body 做计费提取。

仅声明 billing 的插件会开启有界 SSE 旁路观察，但原 Bytes 照原样发送，不规范化未知字段/换行、不注入心跳；畸形 SSE 或观察错误关闭传输，不混入伪造 SSE error 事件。与此同时开启 on_event 或跨协议转换时，采用正常的转换错误事件策略。

这不是可靠账务结算系统：没有自动重试、落盘、全局去重和 exactly-once 外部扣款。若在 on_billing 中 await fetch 上报，必须自行使用 request_id/供应商事件号作为幂等键，并明确定义累计快照覆盖语义；默认错误会使当前请求/流失败，想降级应由脚本显式 catch。

## 5. 性能与安全范围

- 标准 Rust/Rust stream 继续使用借用融合路径，不为可选 JS 强制构造 Delta/DOM，也不逐 token 装箱原生异步方法。
- billing 默认关闭。启用时先用 SIMD 字节搜索判断是否可能有 usage，只解析必要事件；不可变输入复制到复用 scratch，不修改透传 wire。
- Rust→JS 从 Serde 直接创建 JS 对象，不先构造完整中间 DOM 或检查用 JSON Vec；JS→Rust 直接解码 typed 结果，不做 stringify→parse。宿主 JSON API/fetch response.json 使用 simd-json；自写 JSON.parse 仍为 QuickJS 实现。
- 大型请求／响应 JSON 共享拥有所有权的原始 Rust DOM，按访问生成 JS 属性；未读返回子树可直接从宿主数据解码。首次读取／修改容器即保守取消整棵子树复用；外层用户 Proxy、原型 `toJSON`/getter、输出深度与合并预算仍走正常校验。小输入保持直接桥接；typed SSE/protocol/context 暂不使用这条所有权路径。不是完整零拷贝，详细边界与实测见 [javascript-shared-optimization.md](javascript-shared-optimization.md)。
- context 投影在脚本安装时准备；inline 直接序列化借用视图，isolated 只复制被选中的字段到拥有所有权的快照，不再先建立完整中间 JSON DOM。每次 hook 的 JS context 仍是新快照；模块保留的旧快照不会被后续请求或 hook 原地更新。
- state 留在 VM 并按修改增量计量；`restai:state.append` 仅扫描新文本块。输出和 state 仍有合并预算；不能靠删除校验换性能。
- 默认 isolated 的有界 executor 将 JS/同步宿主 CPU 与网络 reactor 分开；inline 显式牺牲隔离换低调度开销。async 包装不等于 CPU 可抢占。
- 可信进程内 bytecode 的进程累计预算仍为 16 MiB；128 项查找索引可淘汰，活跃脚本代际直接持有已编译产物，因此超过 128 次脚本更换不再仅因索引已满而永久回退编译。安全 Bundle 要求的静态 bytecode 在进程退出前不回收，索引淘汰不会返还 16 MiB 预算；预算耗尽的新脚本仍走源码编译。内部 state/standard/host/lazy/fetch/call bootstrap 合并为一个可信 bytecode 模块；标准库/loader 描述与不可变配置预计算，标准库实现仍惰性加载。每会话仍有独立 runtime/context/global/closure 并执行模块顶层；不加载外部 bytecode，不复用可变 VM；reload 不原地修改活跃 VM。
- 请求专用 filter 完成 on_request 后尽早释放 VM。SSE filter/codec 在整条流内复用，不逐 token 创建 VM。可用 on_events/encode_deltas 减少跨语言调用，context_fields/billing_events 避免不必要的快照/事件处理。
- JS/协议变换仍有对象分配和跨语言复制，默认 isolated 极短热钩子可能因调度变慢；不宣称零拷贝或原生吞吐。实测与模式取舍见 performance.md。
- 每 VM heap/stack、每钩子执行时间和引擎中断预算、输入/输出/状态大小、事件数量、活跃 VM 数均有界；这些不等于硬实时抢占或整个网关 RSS 上限。
- 仅安装内置标准库模块加载器，无任意 OS/文件脚本/动态库 loader；fs 只访问显式授权的预打开普通文件，process.env 只含授权快照。runtime crate 仍禁止 unsafe；本地 vendored QuickJS/rquickjs 补丁新增 C 与底层 unsafe FFI，来源、许可证与维护边界见 `vendor/README.md`。
- Linux/macOS/Windows CI 均配置了默认 JS 与纯 Rust 测试；本次 macOS 结果不代表 Windows 真机执行成功，QuickJS 也需要对应平台 C 工具链。
