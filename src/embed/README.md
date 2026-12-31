> 架构更新：本模块现直接依赖 `restai-gateway-runtime`，与 CLI 共用同一请求引擎；
> 协议、JSON/SSE 和 usage 来自唯一的 `restai-kernel`。旧 SDK 路径通过 re-export 保持。
> 请求引擎与 CLI 共用 [gateway_runtime](../gateway_runtime/README.md)，协议与计费使用共享 [kernel](../kernel/README.md)。

# restai-embed

把 restai 的协议网关作为 Rust 库挂载进宿主应用：不启动回环代理、不监听额外端口、不创建控制文件、不安装信号处理器或全局日志 subscriber。构建、请求、响应消费、reload 和 shutdown 均须运行在同一个启用 I/O 和 timer driver 的长期存活 Tokio runtime 上，不能跨已经关闭的 runtime 迁移连接池或 Body。

## 与 core 的边界

`src/core` 与本入口直接依赖同一个原生执行层 `restai-gateway-runtime`，其协议与 usage 来自 `restai-kernel`。
`EmbeddedGateway`、Body、Registry、RequestContext、配置和控制接口仍通过这里导出；没有私有源码包含、
协议副本或 loopback 代理。CLI 的监听/信号留在 core，Axum 挂载留在本模块。

请求编排、admission、资源预算、上游请求、billing 观察和插件执行已统一；不再需要同时维护两套 engine。

## 依赖与协议装配

```toml
[dependencies]
restai-embed = { path = "../restai/src/embed", default-features = false, features = ["protocol-openai", "protocol-anthropic", "axum"] }
```

默认 feature 为空；`protocols` 转发三协议合集，`javascript`、`tower`、`axum` 单独启用。`axum` 会启用 `tower`，不会启用任何协议或 JS。Cargo features 可加，其他依赖可能启用更多 kernel 协议；实例只安装宿主显式提供的 Registry。纯核心构建支持只注册自定义 Rust 协议。

```rust,no_run
use std::sync::Arc;
use restai_embed::{AuthPolicy, EmbeddedGateway, GatewayConfig, Route,
    plugin::Registry, protocol::{openai, anthropic}};

# async fn example() -> restai_embed::Result<()> {
let mut registry = Registry::default();
registry.register_adapter(Arc::new(openai::Adapter))?;
registry.register_adapter(Arc::new(anthropic::Adapter))?;
let gateway = EmbeddedGateway::builder(GatewayConfig {
    routes: vec![Route {
        path: "/v1/chat/completions".into(),
        client_protocol: "openai".into(),
        upstream_protocol: "anthropic".into(),
        upstream_url: "https://api.anthropic.com/v1/messages".into(),
        upstream_model: Some("your-available-model".into()),
        api_key_env: Some("upstream-key".into()),
        stream: None,
        filters: vec![],
    }],
    ..GatewayConfig::default()
})
.registry(registry)
// 明确表示认证已由宿主完成；网关本身不校验此声明。
.auth(AuthPolicy::HostManaged)
.secrets(Arc::new(restai_embed::MapSecrets(std::collections::HashMap::from([
    ("upstream-key".into(), "replace-with-secure-secret".into()),
]))))
.build().await?;
let control = gateway.control();
let app = axum::Router::new()
    .nest("/ai", restai_embed::axum::router(gateway));
// /ai/v1/chat/completions → 内部 /v1/chat/completions
# let _ = (app, control);
# Ok(())
# }
```

调用 Anthropic 目标时仍须在请求中明确提供 `max_tokens`。模型名只是宿主配置，不代表账户可用性。

完整的宿主监听/退出示例：`cargo run -p restai-embed --features protocol-openai,axum --example host`。示例仅监听 loopback，使用 `HostManaged` 以便本地演示；对外服务必须在进入挂载路由之前配置认证和 TLS。

## API 与生命周期

- `EmbeddedGateway::builder(config)`：空 Registry，必须显式 `.auth(...)`；不偷偷安装 builtins。
- `handle(Request<B>)`：接收 `Body<Data = Bytes> + Send`，返回原生 `Response<GatewayBody>`，兼容 `!Unpin` 的输入 Body。
- `tower_service()`：克隆共享同一实例；`poll_ready` 不预占执行额度；业务错误映射 HTTP，流错误留在 Body。
- `GatewayBody::into_bytes_body()`：框架兼容 Bytes Body，无后台 pump、无无界队列，不整流 collect。
- `control().capabilities()`：报告已编译和当前路由使用的协议；`has_protocol(name)` 查询当前注册表。公开 Registry 不提供枚举，所以不伪造所有已注册模块清单。
- `control().reload(config)`：纯进程内原子重载；失败不发布，不重建 native Registry。
- `control().close()`：仅停止接收新请求/发布新配置，已有请求继续。
- `control().shutdown(grace)`：先等待、超时发出取消、释放当前代际，返回实际残留；不关闭宿主 listener/runtime。

宿主身份可通过 `HostContext` request extension 注入到插件 `RequestContext.metadata`，不读取客户端自报身份头；其编码大小受实例限制。`Observer::on_finish` 观察终态，不会让请求路径自动解析 JSON/SSE；回调应非阻塞，panic 被隔离。Rust 原生插件是可信代码，内部线程、外部扣费可靠投递与任意内存分配不在 Embed 的隔离/生命周期保证范围内。

## SSE 流结束钩子

使用请求级的 `Filter` 实例或 QuickJS `state` 保存跨事件的内容。例如，隐私过滤器可以只保留可能构成占位符的末尾前缀，收到下一段文本后继续匹配。CLI 和 Embed 使用同一条过滤器链。

- Rust 实现 `Filter::on_sse_end(&mut self, ctx: &mut RequestContext) -> Result<Vec<Event>>`，默认返回空列表。`needs_sse_events()` 必须为真。异步过滤器将 `asynchronous()` 设为真，并可覆盖 `on_sse_end_async`。
- QuickJS 导出 `hooks.on_sse_end(_, state, ctx)`。首个参数是空对象，后两个参数与 `on_event` 或 `on_events` 共享请求状态和上下文。返回事件数组或解析为数组的 Promise。没有内容时返回 `[]`。
- 每个过滤器处理完自己的最后一批输入后，网关调用它的结束钩子一次。返回的事件追加到当前批次，一起受字节上限和 1024 条事件上限约束，再依次交给后续过滤器。MCP 多轮调用只对最终客户端流收尾。

协议解码器确认结束时，网关无需等待连接关闭。没有终止标记时，只有 SSE 帧完整且协议允许正常 EOF 才会收尾。上游读取失败、协议校验失败或客户端提前取消时，不能依赖此钩子执行清理。Rust 清理逻辑仍放在 `on_finish`。普通 JSON 响应和 WebSocket 帧不触发此钩子。

`[DONE]` 等协议终止标记会先进入常规事件钩子。客户端可能收到标记就停止读取，因此要在转发标记前先输出缓存内容。下面的示例将一个事件延迟到下一个事件到达，遇到标记或正常 EOF 就释放缓存。

```js
function flush(state) {
  const event = state.pending;
  delete state.pending;
  return event ? [event] : [];
}

export const hooks = {
  on_event(event, state) {
    const ready = flush(state);
    if (event.data === "[DONE]") return [...ready, event];
    state.pending = event;
    return ready;
  },
  on_sse_end(_, state) {
    return flush(state);
  }
};
```

完整测试见 [Rust](tests/sse_end.rs) 和 [QuickJS](tests/javascript.rs)。

## 响应所有权和完成语义

原生 `GatewayData: Buf` 保留分段输出与精细消费跟踪。固定长度响应的生命周期附着于最终数据，不依赖额外 EOF poll。Body 或数据被部分消费/未消费即丢弃会取消；完成和取消只执行一次终态回调。

Bytes 适配层按底层 segment 输出，使用 `Bytes::from_owner` 保留生命周期、budget、snapshot 和实例，直到所有共享数据副本释放。它可能改变 frame/chunk 边界，不承诺 SSE 事件与 HTTP chunk 一一对应。完整输出交给宿主后，`Completed` 仅表示应用交付完成且相关输出 owner 已释放；它不能判断 Bytes 被真正写到 socket 还是被下游丢弃，更不表示客户端确认送达。不要通过 `copy_to_bytes` 或 collect 后重新包装来声称保留了原生零拷贝/交付语义。

保持三类路径：已知长度、同协议且无响应/计费 hook 的普通响应直接增量转发；未知长度/转换/hook 的普通响应有界缓冲；SSE pull-based 转发/转换。同协议透明 SSE 不解析或重编码，不注入心跳。宿主不得对 SSE 使用整流收集、缓存或改变语义的压缩中间件。

## 容量和重载

每实例一份分阶段资源：先按路由/全局读体额度逐块预留编码 body 预算，读体结束后释放读体额度，再获取路由、origin、全局执行名额。超额立即 503；CPU 转换任务的等待有全局在途额度约束。Service clone、多挂载点和旧代际共用这些资源，不扩大配额。默认不同实例资源独立。

`InstanceLimits` 显式配置 JSON job、drain、代际保留、宿主元数据限制；没有虚假的 worker 数。`GatewayConfig` 不包含 listen、workers、connection/header/write timeout 或进程关闭策略。`From<restai::config::Config>` 明确丢弃这些服务端设置以及旧网关认证项，认证须重新显式选择。

`max_inflight`、`max_reading`、`max_buffered_body_bytes` 不能在线修改；实例限制同样固定。路由/origin 配额可重载，计数跨代际保留，旧请求不抢占。Client 在连接超时不变时复用，BufferPool 在尺寸/缓存数不变时复用。存活代际达到上限时拒绝新的重载，旧请求仍继续服务。

字节预算只计算编码请求和需要缓冲的普通响应 payload，不是总 RSS 上限；不覆盖 JSON DOM、转换瞬时副本、SSE 状态、TLS、HTTP 内部缓冲及宿主复制出的数据。宿主负责连接数、TLS、请求头读取/写阻塞超时、HTTP/2 流数及全局日志非阻塞输出。

## 关闭报告与 JS 边界

`Status.tasks` 分别报告前台请求、JSON job、尾部 drain 和 reload。后台 JSON job 持有自己的 CPU permit 和字节预算；请求取消后仍运行的 blocking 工作不会被假报为已释放。HTTP/1 尾部回收有独立容量、时限、字节上限，可被实例停止令牌取消。报告 `native_idle()` 表示本实例跟踪的请求/任务和 body budget 为零，不包含宿主内部 I/O flush 或可信插件自行创建的外部工作。

宿主持有而不释放的 Body/Bytes，以及已经开始的 `spawn_blocking` 工作不能被强行销毁。超时后检查状态，释放宿主请求/输出，随后可再次调用 shutdown 等待；不能先停止宿主 runtime 再要求它完成清理。

启用 `javascript` 时，可通过 core 公开的文件安装 API 使用/重载 JS；必须给出绝对 `base_dir`，相对脚本路径不依赖宿主 CWD。保留现有网络/文件/环境白名单。SDK 的共享 JS executor、VM 清理和进程级 bytecode cache 不公开，因此本 crate **不提供内存源码安装、独享 executor 或完整 JS join 保证**。启用该 feature 即保守设置 `javascript_cleanup_untracked = true`（即使当前配置未用脚本），`fully_drained` 不会伪报全资源回收。直接预安装到 Registry 的外部异步扩展仍由宿主管理其不可观察资源。没有通过临时文件实现假内存源码安装。

SecretProvider 在候选快照准备阶段解析引用；默认 EnvSecrets 只读环境，MapSecrets 支持内存注入且 Debug 脱敏。provider 错误文本不会原样传播。客户端 Authorization/Cookie 不转发，不跟随重定向，不隐式读环境代理，不自动重试计费请求。

## 验证

```sh
cargo fmt -p restai-embed -- --check
cargo clippy --locked -p restai-embed --all-features --all-targets -- -D warnings
cargo test --locked -p restai-embed --all-features --all-targets
cargo test --locked -p restai-embed --no-default-features --all-targets
# 也可在 Bash 中执行完整裁剪 feature 矩阵：
bash src/embed/scripts/check.sh
```

测试只调用本机 mock；覆盖自定义协议纯核心接入、两个 Tokio runtime flavor、认证/密钥、读体/执行/路由/origin/字节预算、native 和 Bytes 所有权、原子 reload/连接池复用/代际上限、后台任务取消与残留报告、普通响应增量/截断、透明 SSE、协议转换/计费、Gemini 前缀路径、Tower/Axum、JS 文件重载和失败回滚。无跨语言 FFI、内存 JS 安装或端到端送达保证，也未提供跨平台实测或性能提升结论。

多模态：`Registry::builtins()` 可注册 Responses 和已编译的媒体 endpoint 适配器；单独手工注册 `openai::Adapter` 不会自动注册其他端点。

S3 音视频链路通过 `GatewayConfig.media_storage` 与同一 `SecretProvider` 配置。`storage::S3Config` 已经 re-export；不要求宿主引入 AWS runtime，也不在 kernel/WASM 创建 S3 客户端。

## 请求级 BYOK

`GatewayConfig.byok: Option<Arc<ByokConfig>>` 与 CLI 共用请求引擎。在渠道上打开开关——直接入口路由 `Route.byok` 或模型路由 `DeploymentConfig.byok`——并在 `[byok]` 配置凭据来源 `header` 与 `prices: Vec<ByokPrice>`，同时启用 observability 的 enabled/usage；通过 `Observer::on_report` 或 `ReportQueue` 接收包含 `byok`（反映实际选中渠道）、缓存 Token、`estimated_cost`、`cost_currency` 的请求报告。Key 只用于当前请求，不通过 SecretProvider 托管或跨请求缓存。独立网关认证时改用 `x-restai-upstream-key`，不要复用 Authorization。价格缺失或用量不完整时金额为空；记录为 best-effort，不是供应商结算账本。

## Provider / 多模型 TOML 与模型发现

`GatewayConfig::from_toml(text)?` 可解析与 CLI 相同的 `[[providers]]` + `routes.models` 简写，并展开成既有模型路由；无需修改 Rust `Route` 字段。

`GET /v1/models` 由共享请求引擎实现，也可经 Tower / Axum 挂载使用。它继承 API Key / access / Portal 认证与模型权限；`HostManaged` 模式必须由宿主认证中间件保护。模型列表不是 health 或管理控制面，不会调用模型或预留推理费用。

## Count Tokens / 本地 Tokenizer

各协议 count tokens 入口同样由共享引擎处理；无需额外 HTTP 挂载规则。`local-tokenizers` Cargo feature 启用 Hugging Face `tokenizer.json` 与 chat template，配置位于 `GatewayConfig.token_counting`；文件必须为绝对路径，或使用 builder 的绝对 `base_dir`。本地 CPU 任务复用实例容量、取消跟踪与热重载快照，不加入 WASM/kernel 依赖。

## 原生 WebSocket

`GatewayConfig.websocket` 与 CLI 共用策略和账本；安装内置 Registry 后可挂载原生 Responses/Realtime/Gemini Live。宿主必须保留 HTTP Upgrade 扩展，裸 Hyper 使用 `.with_upgrades()`；升级后的连接会继续固定实例和旧快照，不能用空 101 响应体的完成代替会话完成。

### HTTP → WS 语音桥接

`GatewayConfig.speech_bridge` 与 CLI 共享限额和校验。`openai-transcriptions → dashscope-asr-ws` / `openai-speech → dashscope-tts-ws` 使用普通 HTTP 请求，无需宿主支持下游 Upgrade。示例见 [语音桥接配置](../core/examples/speech-bridge.toml)。`access.accounting.speech_models` 按识别时长、合成字符数或终态输入输出 token 进行本机持久扣费，与普通请求共用余额。缺失可信终态用量保留冻结。语音 TPM 仅适用于 token 合同。新增合同的使用范围与迁移步骤见[多模态计费说明](../../docs/billing-design.md#106-结构化决策与音视频分项扣款)。

### 原生 WS 实时 ASR/TTS

`dashscope-asr-ws` / `dashscope-tts-ws` 可同时用作客户端和上游协议，直接转发 PCM 音频、识别中间结果与分段 TTS。与 CLI 共用执行器和单位账本，不增加模型专用后端。宿主必须支持 HTTP Upgrade（裸 Hyper `.with_upgrades()`）。
