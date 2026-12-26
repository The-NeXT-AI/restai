# client_embed：嵌入客户端的转换与计费引擎

`restai-client-embed` 将协议转换、增量 SSE 处理、usage 观察和费用估算放进**客户端进程**。它不是一个缩小的网关，不监听端口、不启动服务，也不替宿主管理 HTTP、密钥或账单结算。

```text
应用 / LLM SDK
  │ 原来的 OpenAI / Anthropic / Gemini 请求
  ▼
宿主适配层（fetch / XMLHttpRequest / Go Transport / 自有 HTTP 客户端）
  │ prepare_request                  ▲ 转换后的 JSON / SSE
  ▼                                  │
client_embed（WASM 或原生 Rust/C ABI） ─┘
  │ 上游请求计划                     ▲ 响应头、分块字节、EOF / cancel
  ▼                                  │
宿主 HTTP 客户端 ────────────────── LLM Provider
                    无网关中转
```

与 `src/embed` 的区别：后者将网关嵌入宿主；本模块只嵌入客户端所需的纯计算能力。三种入口现共用 `src/kernel`；原生网关执行统一在 `src/gateway_runtime`。

## 实现范围

- 支持 `openai`、`openai-responses`、`anthropic`、`gemini`、`gemini-interactions` 五种文本协议，可按 Cargo feature 裁剪。
- `Session` 默认使用[宽松转换](../../docs/protocol-parameter-errors.md#默认宽松转换)，优先映射可用参数，跳过无法表示的可选设置。可设置 `ClientConfig.strict_protocol_conversion = true` 恢复严格校验。网关专有的本地停止词处理、服务端工具和授权检查由使用网关的入口提供。
- 请求转换与固定目标 URL 规划；同协议保留未知 JSON 字段和原始数值文本。
- 非流式 JSON 转换；SSE 增量解析、跨 UTF-8/事件边界转换和背压式交付。
- 在原始上游数据上观察累计 usage，不依赖面向调用者的 usage 可见性。
- 精确十进制费率估算、缓存 token 分类、版本化累计账单快照、有界内存账本。
- WASM 导出及显式 fetch/XHR 适配器；Rust API、C ABI、Go/Swift/Kotlin JNI/.NET 绑定源码。
- 无自动重试、后台任务、HTTP runtime、网关配置、账号鉴权、JS 插件 VM 或自动扣费。

## 构建与验证

从仓库根目录运行（需要 Rust、`wasm32-unknown-unknown` target、Node 和匹配的 wasm-bindgen CLI）：

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.129 --locked
bash src/client_embed/scripts/build.sh
bash src/client_embed/scripts/verify.sh
# 已缓存依赖时可以完全离线构建/验证：
CARGO_NET_OFFLINE=true bash src/client_embed/scripts/verify.sh
```

构建脚本生成 **debug** 构件，适合开发验证：

```text
target/client_embed/web/                  浏览器 ESM + .wasm
target/client_embed/node/                 Node CommonJS glue + .wasm
target/debug/librestai_client_embed_ffi.*  原生动态库 / 静态库
```

生产部署需要宿主为自己的 target 编译、测试、签名和打包。可自行使用 `cargo build --release` 并将对应 release WASM 输入 `wasm-bindgen`；不要把 debug 示例等同于发行包。JS 目录未发布 npm 包，平台绑定也未发布 Maven/NuGet/XCFramework。

验证脚本覆盖格式、共享边界、Clippy、Rust feature 组合、WASM、JS；安装了 Go/Swift 时再运行其本机 smoke。`VERIFY_CROSS=1` 可额外检查已安装的 iOS/Windows Rust target，不代表设备运行成功。

### 可选 release / SIMD 构件

```sh
CLIENT_EMBED_PROFILE=release bash src/client_embed/scripts/build.sh
CLIENT_EMBED_PROFILE=release CLIENT_EMBED_SIMD=1 bash src/client_embed/scripts/build.sh
# SIMD 构件目录：target/client_embed/release/simd/{node,web}
# 用同一组真实 WASM 测试验证选定构件（环境变量用绝对路径）：
RESTAI_WASM_ARTIFACT="$PWD/target/client_embed/release/simd" node --test src/client_embed/tests/js.test.mjs
```

默认构件不额外启用 simd128，SIMD 构件显式 opt-in；由宿主做能力检测并选择构件，不能把 SIMD 版本强行加载到不支持的环境。
这不代表 JS/WASM 传递零拷贝，也不保证 SIMD 对所有 payload 都加速；性能需要按真实数据测量。

## Web / Node.js：显式 fetch 适配器

先加载**与当前 WASM 配套生成**的 glue，再加载适配器。浏览器初始化：

```js
import init, { ClientSession } from "/assets/restai_client_embed.js";
import { createFetch, BillingLedger } from "/assets/client-embed/index.mjs";
await init(); // 同目录 restai_client_embed_bg.wasm，或显式传入 module_or_path

const ledger = new BillingLedger({ maxRecords: 1024 });
const llmFetch = createFetch({
  ClientSession,
  resolve(request) {
    // 必须由宿主明确白名单匹配，不要对任意 URL 全局劫持。
    const url = new URL(request.url);
    if (url.origin !== "https://restai-client.invalid" ||
        url.pathname !== "/v1/chat/completions") return null;
    return {
      config: {
        client_protocol: "openai",
        client_path: "/v1/chat/completions",
        upstream_protocol: "anthropic",
        upstream_url: "https://your-provider.example/v1/messages",
        upstream_model: "your-provider-model",
        // 仅演示费率格式，不是任何厂商的现行价格。
        pricing: { currency: "USD", input_per_million: "2", output_per_million: "8" },
      },
      // 目标凭据由宿主显式注入，不会复制原请求的 Authorization/Cookie。
      headers: () => ({ "x-api-key": getHostManagedCredential() }),
    };
  },
  onBilling(snapshot) { ledger.record(snapshot); /* 可另行持久化 */ },
  onObserverError(error) { console.warn("billing observer", error); },
});

const response = await llmFetch("https://restai-client.invalid/v1/chat/completions", {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify({
    model: "application-alias", max_tokens: 128, stream: true,
    stream_options: { include_usage: true },
    messages: [{ role: "user", content: "hello" }],
  }),
  signal: abortController.signal,
});
// 原有 SDK 可继续消费 response.body 或 response.json()。
```

`getHostManagedCredential()`、`abortController` 是宿主自己的实现。SDK 支持注入 fetch 时，注入 `llmFetch` 即可；适配器不会修改 `globalThis.fetch`。未匹配的 fetch 按原请求透传。

Node.js 使用 `build.sh` 生成的 nodejs 版本，无需浏览器初始化：

```js
import { createRequire } from "node:module";
import { createFetch } from "./src/client_embed/bindings/js/index.mjs";
const { ClientSession } = createRequire(import.meta.url)(
  "./target/client_embed/node/restai_client_embed.js"
);
// 与上例一样创建 createFetch({ ClientSession, resolve, ... })。
```

可执行无网络演示：

```sh
node src/client_embed/examples/node.mjs
# 浏览器演示：用任意静态 HTTP 服务提供仓库根目录，访问
# /src/client_embed/examples/browser.html
```

演示使用本地字面量模拟 provider，不会调用真实 LLM 或产生费用。

### fetch 行为约定

- 映射请求只接受 POST，不接受压缩请求；请求与普通 JSON 响应在配置上限内缓冲。
- SSE 只由下游 `pull()` 推动，无后台 pump 或全流缓存；单次输入/输出仍会发生复制，**不是零拷贝**。
- 同协议 SSE 保留原始字节并观察账单；跨协议 SSE 验证协议状态及终止，截断会报错而不是伪造 DONE。同协议仅校验 SSE framing，`stream_terminated` 单独反映识别到的终止标记；Gemini 通常依赖宿主 EOF。
- 完成标记出现后不再等待网络 EOF，取消/AbortSignal 会释放会话并保留已观察 usage。
- 不重试；映射 fetch 强制 `redirect: "error"`、默认 `credentials: "omit"`。
- 只转发转换后的协议头及宿主显式提供的目标头；不会转发旧 content-length/content-encoding。响应只额外保留 retry-after/x-request-id。
- 上游错误响应转换为脱敏的客户端协议错误。4xx/5xx 状态保留，未被传输层跟随的 3xx 映射成 502。
- `onBilling` 抛错或 Promise 拒绝不会中断请求；回调必须快速返回，持久化失败由宿主处理。

## XMLHttpRequest：显式异步 facade

```js
import { createXMLHttpRequest } from "./bindings/js/index.mjs";
const ClientXHR = createXMLHttpRequest({
  ClientSession,
  XMLHttpRequest: globalThis.XMLHttpRequest, // 实际走宿主原生 XHR
  resolve: resolveOwnedRoute,               // 与 fetch 相同的 Route 结构
  onBilling: snapshot => ledger.record(snapshot),
});
const xhr = new ClientXHR();
xhr.open("POST", "https://restai-client.invalid/v1/chat/completions");
xhr.onprogress = () => consumeTransformedText(xhr.responseText);
xhr.onload = () => console.log(xhr.responseText);
xhr.send(JSON.stringify(requestBody));
```

这是**子集 facade，不是完全兼容原生 XHR 的 subclass/polyfill**：

- 只接受被 resolver 映射的异步 LLM POST；未映射请求请直接使用原生 XHR。
- 支持 text/json/arraybuffer 响应；arraybuffer 是转换后 UTF-8 文本的字节，不是任意二进制透传。
- 不支持同步、document/blob、upload progress、用户名/密码 open、MIME override；不全局替换 XHR。
- 原生 XHR 提供累计的已解码 UTF-16 `responseText`，不是原始传输字节；适配器处理代理对分块并限制文本大小。XHR 原生实现仍可能先缓冲更多数据，无法提供 fetch 的同等级背压保证。
- **原生 XHR 会自动跟随 HTTP 重定向，无法实现 fetch 的 `redirect: "error"`。仅对可信、不会重定向的固定目标使用；需要严格禁止凭据随重定向转发时，使用 fetch 或宿主能够控制 redirect 的 HTTP API。**
- 本实现的 XHR 测试使用真实 WASM + mock native XHR；尚未在实际浏览器中做兼容性认证。

## Rust：最底层可移植 Session

```rust
use restai_client_embed::{ClientConfig, Session};
fn example() -> restai_client_embed::Result<()> {
let mut session = Session::new(ClientConfig {
    upstream_protocol: "anthropic".into(),
    upstream_url: "https://your-provider.example/v1/messages".into(),
    created_at: 123, // 宿主提供 epoch seconds；默认 0，WASM 不读取系统时钟
    request_id: Some("host-unique-id".into()),
    ..Default::default()
})?;
let plan = session.prepare_request(
    br#"{"model":"alias","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#
)?;
// 宿主用 plan.method/url/headers/body 发出请求；密钥由宿主添加。
// session.start_response(status, content_type)?;
// 每个网络块调用 push_response；输出交给原 SDK；EOF 调用 finish。
// 中断用 cancel，网络失败用 fail_response，随后获取 billing。
let _ = plan;
Ok(())
}
```

状态机：

```text
Created → Prepared → Receiving → Completed
   └─────────┴──────────┴──────→ Failed / Cancelled
```

`finish()` 在 Completed 上幂等；其他非法顺序返回错误。单个 Session 对应**一次尝试**，不可在同一个 Session 中重试。若要业务重试，创建新的 request_id 并由宿主关联。

```sh
cargo run --locked -p restai-client-embed --example convert
# 精简构建，仅 OpenAI：
cargo check --locked -p restai-client-embed --no-default-features --features protocol-openai
```

默认启用三种协议。编译能力以共享 kernel 为准（Cargo feature 可由其他入口叠加），实例路由仍由宿主显式配置。禁用的内置协议在创建 Session 时明确拒绝；Rust 宿主也可用同步 `ProtocolAdapter` 注册自己的 adapter。异步/外部 VM 插件不在此模块中运行。

### 默认资源限制

| 配置 | 默认值 |
|---|---:|
| max_request_bytes | 2 MiB |
| max_response_bytes | 8 MiB |
| max_event_bytes | 1 MiB |
| max_chunk_bytes | 256 KiB |
| max_output_batch_bytes | 4 MiB |
| max_stream_bytes | 128 MiB |

字节配置必须在 1..=64 MiB；总流量必须为正。Rust/C 调用者应主动按 max_chunk_bytes 切块，JS helper 会分块。上限约束逻辑数据，不等于整个进程内存配额；跨语言 JSON/字节复制、协议解析对象及宿主 HTTP 库还有额外内存开销。

## Billing：记录与估算，不是可信结算

```json
{
  "request_id": "host-unique-id",
  "upstream_protocol": "anthropic",
  "state": "completed",
  "usage": {
    "input_tokens": "4", "output_tokens": "2", "cached_input_tokens": "1",
    "cache_creation_input_tokens": null, "total_tokens": "6",
    "estimated_amount": "0.0000225", "currency": "USD"
  },
  "usage_observed": true, "stream_terminated": false,
  "authoritative": false, "revision": "4"
}
```

- token 和 revision 是**十进制字符串**，跨 JS/JSON 不损失超过 2^53 的计数精度。
- usage 缺失是 null，不伪造零 token/零费用；取消和失败仍可能有已产生的部分费用，最终 usage 也可能丢失。
- 复用 core 中累计、可合并的 usage 观察逻辑；同一 usage 重发不相加。Anthropic 的输入统计归一化后包含普通输入、cache read 和 cache creation。
- 费率由宿主提供，单位为每百万 token 的货币金额，非负字符串、最多 9 位小数。使用 checked u128 定点运算，不使用浮点钱数；普通输入先扣除缓存 token 后分档估算。未提供缓存费率时使用普通输入费率。
- `estimated_amount` 是展示估算，不考虑阶梯、批处理、税费、优惠或厂商对账差异；未知/不完整 usage 不给出完整费用估算。
- Rust 与 JS `BillingLedger` 按 request_id/revision **覆盖累计快照**，不把每次快照当增量扣款；容量满明确失败，不静默淘汰。宿主必须保证跨进程/持久化范围内的 request_id 唯一，JS adapter 默认生成随机 ID；直接 Rust/C API 的自动 ID 只在当前链接的 kernel 实例内递增；多动态库副本或跨进程场景应由宿主提供全局唯一 ID。
- 账本仅有界内存，宿主负责 IndexedDB/文件/数据库等持久化、上传和重放去重。账本不保存 prompt/response 正文。
- `authoritative` 永远为 false。浏览器/设备能被用户修改，无法承担可信扣费或风控。正式账单仍需服务端/供应商可信记录，不能宣称 exactly-once 扣费。

## C ABI 与其他客户端

`ffi/include/restai_client_embed.h` 定义 ABI v1。`new` 和 `call` 返回 UTF-8 JSON 信封：`{"ok":true,"value":...}` 或 `{"ok":false,"error":"..."}`。

| operation | 输入 | value |
|---|---|---|
| 1 PREPARE | 原始请求 UTF-8 字节 | method/url/headers/body/stream |
| 2 START_RESPONSE | `{"status":200,"content_type":"text/event-stream"}` | status/headers/stream |
| 3 PUSH | 上游响应字节块 | data 字节数值数组 + billing |
| 4 FINISH | 空 | data + billing |
| 5 CANCEL | 空 | billing |
| 6 BILLING | 空 | billing |
| 7 FAIL | 空 | billing |

- new 的 value 包含整数 handle。句柄不是指针，不复用；无效/关闭的 handle 报错。上限 1024 个活动会话，每会话加锁；宿主仍需保持字节顺序。
- 输入内存由调用者持有且整个调用期间有效。返回 buffer 必须使用**同一动态库的** `restai_client_buffer_free` 恰好释放一次，不能用宿主 free。
- close 只释放句柄；需要保存取消账单时先 CANCEL/读取快照再 close。已进行中的调用可能持有内部引用，close 不是强制停止线程。
- 输入限制 64 MiB，绑定也限制输出信封大小为 64 MiB；JSON 字节数组有放大开销，大响应应降低配置上限或使用 Rust/WASM 直接字节 API。
- 普通 Rust panic 在 ABI 边界转换为错误；无效调用者指针、OOM、abort 不能靠 catch_unwind 恢复。

### Go：直接注入 http.Client.Transport

`bindings/go` 提供 cgo Session 与实际的 `http.RoundTripper`：

```go
client := &http.Client{Transport: &clientembed.Transport{
    Base: http.DefaultTransport,
    Resolve: func(r *http.Request) (*clientembed.Route, error) {
        if r.URL.Host != "restai-client.invalid" { return nil, nil }
        return &clientembed.Route{
            ConfigJSON: configJSON,
            Headers: http.Header{"X-Api-Key": []string{hostCredential}},
        }, nil
    },
    OnBilling: func(snapshot json.RawMessage) { /* 异步排队持久化 */ },
}}
```

Base 必须遵守 RoundTripper 约定且不自行跟随重定向/重试。上游 3xx 被规范化为 502，标准 http.Client 不再跟随。流式 Body 按 Read 取数、转换、观察 usage；调用者必须 Close。回调应快速返回，可同时来自不同请求；共享账本需要宿主加锁。

当前 cgo 默认寻找仓库 `target/debug` 的动态库（macOS/Linux）；项目外集成需保留绑定所需头文件、用 CGO_CFLAGS/CGO_LDFLAGS 配置打包路径并设置对应动态库搜索路径，不能只复制一个 go 文件。Go 模块路径为 `restai/clientembed`，本地项目可用 replace 指向 `src/client_embed/bindings/go`。

### Apple：Swift / C

`bindings/swift/RestaiClient.swift` 与 module.modulemap 提供加锁的 `RestaiClientSession`：从 URLSession 的响应回调传入字节，`call(1...7)` 对应上表。`tests/swift_smoke.swift` 是可执行范例。

macOS 可链接本机构建的 dylib；iOS 需用对应 device/simulator target 构建 staticlib，再由宿主生成 XCFramework、module map、签名及 URLSession 生命周期适配。当前未生成 XCFramework，不包含 URLProtocol 的全局拦截器。

### Android：Kotlin + JNI

`bindings/android` 提供 Kotlin Session、Java native 声明、JNI C shim 和 CMake。宿主先为每个 Android ABI 编译 `restai-client-embed-ffi`，用 `RESTAI_CLIENT_LIBRARY` 指定兼容的 `.so` 构建 shim；将两个 `.so` 放入对应 jniLibs 目录，先加载 `restai_client_embed_ffi` 再加载 `restai_client_jni`。

宿主从 OkHttp/HttpURLConnection 的请求和响应块调用 prepare/start/push/finish，`RestaiClient.output(packet)` 将 JSON data 转为 ByteArray。JNI 使用 UTF-8 字节，不使用 modified-UTF8 字符串。当前不提供完整 Gradle/AAR、自动 OkHttp 拦截器或设备打包流程。

### Windows / .NET

`bindings/dotnet/RestaiClient.cs` 与 .csproj 提供 .NET 8 的 P/Invoke、IDisposable、JSON 结果复制与释放。Windows 使用同架构的 `restai_client_embed_ffi.dll`，macOS/Linux 使用对应 native 库并配置加载路径；从 HttpClient 生命周期调用 `Call(1...7)`。宿主负责禁用自动重定向并显式提供凭据。当前不提供 HttpMessageHandler 自动拦截器或 NuGet/RID native 包。

### 本次验证范围

| 路径 | 验证方式 | 不代表 |
|---|---|---|
| Rust + C ABI | macOS 本机单元/集成测试、feature 组合与 Clippy | 所有目标的链接测试 |
| Web/Node WASM | wasm32 编译；Node 执行真实 WASM；加载 web glue | 真实浏览器兼容性测试 |
| fetch/XHR | 真实 WASM + mock HTTP/XHR，含分块、取消和账单 | 对真实厂商的付费 API 测试 |
| Go | macOS cgo、localhost HTTP、race 检查 | Windows cgo 验证 |
| Swift/macOS | 编译并执行转换/billing smoke | iOS 设备测试 |
| iOS、Windows | Rust 目标 cargo check | 链接、签名或设备运行 |
| Android JNI、.NET | 已提供绑定源码 | 缺 JDK/NDK/dotnet，尚未构建/运行 |

## 安全与边界

1. **WASM 不会绕过 CORS、CSP 或浏览器同源策略**；provider 必须允许浏览器来源和所需请求头，否则需要宿主选择能合法访问的传输/服务端路径。
2. **WASM 不是密钥保险箱**：放在浏览器/App 中的长期服务商密钥可被提取。应使用宿主控制的短期凭据、受限令牌或用户自带密钥；不要通过修改 CORS 来“保护”密钥。
3. upstream_url 是宿主可信配置，不从模型请求体选择。嵌入服务端客户端时，仍需宿主防 SSRF/DNS rebinding、访问内网与恶意自定义 header；HTTPS URL 校验不替代完整网络策略。
4. 浏览器直接调用 provider、跨域允许、供应商条款及移动端密钥策略由宿主负责；本模块只处理已交给它的协议字节。
5. 不记录 prompt/response；账单也可能含业务 request_id，需要宿主按隐私策略存储。

## 一份共享内核，不再同步源码副本

`client_embed` 现在直接依赖 `restai-kernel`。codec、usage/billing、费用估算和 Session 只有一份实现，
位于 `src/kernel`；已删除旧同步脚本、manifest 及 portable codec 副本。
CLI/core 和网关 embed 也使用同一个 kernel，并共同依赖 `restai-gateway-runtime` 的唯一 HTTP 执行引擎。

```text
core/CLI ───── gateway-runtime ── kernel
embed ──────── gateway-runtime ── kernel
client_embed ─────────────────── kernel
```

网络、Tokio、QuickJS 和配置/文件生命周期留在 native runtime，不进入 WASM。
原来的 `restai::protocol`、`restai_embed::protocol` 和 `restai_client_embed::protocol` 都是同一个 Rust 类型的 re-export。
底层协议 API 的时间戳默认 0，需要宿主提供真实时间时用 `encode_response_at` / `stream_encoder_at`；
现有 Session 的 `created_at` 及 JS 自动时钟行为不变。
Responses：启用 `protocol-openai` 后，`compiled_protocols()` 也返回 `openai-responses`；客户端 Session 支持 Responses JSON/SSE 及可表达特性的跨协议转换。multipart/音视频 operation 仍需要宿主传输，不作为聊天 Session 功能。

Gemini Interactions：`protocol-gemini` 另启用 `gemini-interactions`，支持独立 JSON/SSE、文本/函数工具转换和原生 Agent 身份；资源操作需宿主传输。
