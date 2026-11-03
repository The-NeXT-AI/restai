# WebSocket：Responses、Realtime 与 Gemini Live

协议资料复核：2026-10-21。来源及读取字节 SHA256 见 [官方资料记录](websocket-protocol-sources.json)。读取资料不需要模型 API Key；测试只使用本地 mock，没有调用付费模型。这里描述**已实现的有限范围**，不是所有实时模型、所有协议特性或供应商生产认证。

## 厂商协议与模型

| 协议标识 | 原生上游 | 会话/usage 边界 | 本次支持 |
| --- | --- | --- | --- |
| `openai-responses-ws` | `/v1/responses` WebSocket；`response.create`，服务端 Responses 事件 | 每个响应的 completed/incomplete/failed 中 `response.usage`；reasoning 已包含在 output 总数内 | 原生 WS；付费模式为单路、顺序、文本/函数输入；同连接 response ID 续接 |
| `openai-realtime` | `/v1/realtime?model=...`，GA `session.update` 与音频缓冲事件 | `response.done` 中每次响应的文本/音频/图片、缓存子集及输出明细 | 双向原生事件；付费模式手动提交音频、显式 `response.create`；取消仍按最终可信 usage 计费 |
| `gemini-live` | Gemini Developer API `BidiGenerateContent` WebSocket；先 setup 后输入 | `usageMetadata` 按模态描述用量，可能周期性发送；不能把每个报告当增量累加 | 原生 WS；付费模式仅一个显式回合，需 turnComplete 同帧或其后的可信 usage 才能 final |

模型名来自配置，不按名字猜协议，也不在源码维护可能过期的模型/价格列表。所抓取的官方定价页面列出了例如 OpenAI `gpt-realtime-2.1` 系列及 Gemini `gemini-3.8-live` 等；这**不保证你的账户可用，也不是支持所有新型号的声明**。同厂商仍有按分钟、独立转写或工具调用计费的其他模型，不能用这些 token 策略冒充已支持。

### 入口配置

独立 WS 路由使用上述协议标识，必须有固定 `upstream_model`。支持同协议原生转发，以及 `openai-realtime` ↔ `gemini-live` 的显式公共子集转换。`openai-responses-ws` 只对接同协议，不转换成语音会话；普通聊天 HTTP JSON/SSE 与这些实时 WS 协议也不互转。独立 ASR/TTS 支持 [原生 WS 实时链路](speech-websocket.md)，以及 [HTTP→任务 WS 桥接](speech-bridge.md)；两者均复用现有 DashScope 任务协议，不使用此处的 Realtime/Live token 计费。

若已有 HTTP Responses 路由，可保持 `openai-responses` 和 HTTP(S) 上游 URL，并显式添加：

```toml
[websocket]
responses_paths = ["/v1/responses"]
```

同路径的 POST 继续使用原 HTTP JSON/SSE 引擎；携带 Upgrade 的 GET 使用 WS 会话。仅允许原生 Responses 双模式，不对 Anthropic/其他聊天适配器伪造 WS。

完整离线配置见 [`src/core/examples/websocket.toml`](../src/core/examples/websocket.toml)：

```sh
cargo run --locked -- --check --config src/core/examples/websocket.toml
```

此命令不读取真实 API Key、不启动监听器、不创建账本、不连接供应商。示例模型、价格、余额、上下文边界全部是**合成占位值**，不是报价。真实启动前必须替换；不要仅复制合成价格上线收费。

## 跨厂商转换与 WS 插件（2026-10-21）

新增离线示例：[`websocket-cross.toml`](../src/core/examples/websocket-cross.toml) 与 [`websocket_filter.js`](../src/core/examples/websocket_filter.js)。双向转换均使用**实际供应商模型**作为固定 `upstream_model`，客户端握手的可选 `?model=` 和 setup 中的 model 也须匹配它；不自动把 OpenAI 模型名解析成 Gemini 模型名。

| 客户端 → 上游 | 文本 | 音频 | 普通函数工具 | WS filters |
| --- | --- | --- | --- | --- |
| OpenAI Realtime → Gemini Live | 当前 user text + 显式 response.create | PCM24k/G.711 → PCM16k；Gemini PCM24k → 请求的 PCM24k/G.711 | 非资金/TPM模式支持；资金/TPM Gemini 仍拒绝工具 | Rust / JS |
| Gemini Live → OpenAI Realtime | 当前 user turn + turnComplete | 声明采样率的 PCM → PCM24k；输出 PCM24k | 支持，多个工具结果须在同批全部返回 | Rust / JS |
| 同协议（含 Responses WS） | 保持原协议能力 | 保持原协议能力 | 保持原协议/计费边界 | Rust / JS |

转换内核为每连接独立状态机，不经过聊天/SSE canonical 对象。它映射 setup 确认、文本/音频增量、OpenAI response/item/content 事件、函数参数与结果，以及终态用量展示。setup 确认前最多暂存 16 条客户端消息。模型/会话/函数 ID 受长度与数量约束，函数 ID 在连接内不得重用；扩展批次最多 64 条且**总序列化字节**不超过 `max_event_bytes`，保留的文本/工具/队列也受同一字节界限。

音频仅支持单声道 PCM16LE 和 OpenAI 的 G.711 μ-law/A-law；PCM 采样率为 8/16/24/48k，OpenAI PCM 固定 24k。自实现 G.711 和 33-tap Hann-windowed sinc 流式重采样，无外部 codec 进程。相位、短历史与奇数字节跨帧保留，回合结束遇到半个 PCM sample 拒绝。重采样可能有约 16 个输入样本的前瞻延迟；这不是模型响应时延，也没有供应商音质认证。此处不支持 Opus、MP3、立体声或任意二进制音频帧。

### 必须显式接受的差异

- **手动回合**：跨协议均拒绝自动/semantic VAD。Gemini 客户端 setup 须显式设置 `realtimeInputConfig.automaticActivityDetection.disabled = true`。OpenAI 客户端使用 `audio.input.turn_detection = null`，append → commit → response.create；commit 先完成重采样和本地确认，实际 Gemini activityEnd 延后到 response.create，避免提前生成。
- **配置不随意丢弃**：Gemini setup 不可变；OpenAI 重复相同 update 可确认，修改配置拒绝。支持 instructions、单一 text/audio 输出、输出 token cap、非 strict 普通函数声明和 auto/none tool choice。拒绝 voice 选择、丰富 VAD 参数、独立输入转写、恢复、历史编辑、外部 item ID、多候选和无法保真映射的参数。每响应 cap 须等于初始会话 cap，不伪造运行中修改 Gemini setup。
- **取消不等于停费**：OpenAI → Gemini 的 response.cancel 仅抑制后续客户端内容，继续等待真实 turnComplete 和 usage；不会伪造供应商已停止计算/收费，也不提前放行下一轮。Gemini interrupted 也不是 turnComplete。Gemini → OpenAI 目前只接受空闲状态下的 activityStart，不提供自动插话/抢占。
- **工具交接**：Gemini toolCall 映射为一个 OpenAI 工具响应及 response.done，usage 为 null，不虚构零值；后续独立 turnComplete 不额外生成空 response。OpenAI 工具参数分片在 item.done 时核对身份/完整 JSON；Gemini 提前返回的工具结果暂存到真实 response.done，再发送上游。网关不执行工具。
- **用量展示与结算独立**：仅同帧 turnComplete 的 Gemini usage 可附到翻译的 OpenAI response.done；早期周期快照不冒充最终值，后到 usage 继续由可信 meter 接收，不伪造第二个 response.done。翻译显示的 Gemini usage 是供应商快照，不承诺多轮都为单轮增量。资金/TPM Gemini 继续限制一个生成，缺最终证据仍 unknown；不要在缺 usage 时把 null 当免费。
- 未覆盖的服务器事件（如 goAway、tool cancellation、session resumption、无法保持音频 offset 的 VAD 元数据）会明确失败关闭。需要完整厂商扩展时使用同协议路由；不是宣称两个协议无损等价。

### WS 插件链

Rust `Filter` 显式声明 `needs_websocket() = true`，实现 `on_ws_open`、`on_ws_message`、`on_ws_close`，或其 `*_async` companion。JS `hooks` 同名导出即可，不需要 HTTP 钩子。完整 API 见 [plugins.md](plugins.md) 与 [javascript.md](javascript.md)。

处理顺序：

```text
客户端 JSON → WS Client filters → 实时转换 → 实际上游 Meter.client/固定模型/额度 → 上游
上游原始 JSON → 可信 Meter.server/结算证据 → WS Upstream filters → 实时转换 → 客户端
```

filters 按路由顺序执行，可返回 0/1/多条对象；初始化元信息只有 client_protocol、upstream_protocol、model，没有密钥、URL 或认证头。每连接独立 VM/过滤器，默认 isolated JS executor，原内存/执行/网络能力边界继续生效。HTTP 的 on_request/on_response/on_event/on_billing 不隐式作用于 WS，JS protocol 对象仍不定义新 WS transport。插件不能向可信财务 meter 提供账单，`RequestContext.billing` 也不被解释为 WS 的真实模态结算证据。

跨协议的 setup、response start/done、工具调用、usage、turnComplete/interrupted/generationComplete 等控制帧不能被插件丢弃、扩展或改写；违规明确关闭，不静默恢复被改写的会话。原生路由允许修改客户端展示的 usage，但不会改变已提前读取的计费证据。合成的本地确认/初始 greeting 不重复运行 upstream filters。

open 在连接供应商/返回 101 之前执行，可拒绝握手；close 在接受后的会话结束逆序、最多等待 100ms，属 best-effort，不保证进程退出/任务强制取消/握手失败时调用。Rust on_finish 由 RAII 逆序执行，负责最终观察；JS VM Drop 使用原取消安全清理路径。不能依赖 close 做持久财务投递。

整会话流量上限对每条业务 JSON 的接收和发送分别计数，含插件/转换扩展，不含 RFC6455 控制帧和网关初始配置消息；启用转换或 filters 会预留更大的有界负载预算。

## 精确计费与共享余额

`websocket.models` 定义 **(实际供应商 model, upstream protocol)** 的整会话策略，不能用客户端协议的价格冒充供应商价格：

- `price_version`、`pricing.currency`；必须与 `access.accounting.models` 的同名绑定一致。
- `max_input_tokens` / `max_output_tokens` 是**整个连接的累计收费上界**，也须与 accounting/token_models 的绑定一致。输入必须包含后续轮次重复计费的历史上下文；管理员须按供应商真实最大上下文 × 允许响应数配置保守上界，不能拿第一句文本长度当整会话上下文上界。超出可信上界会失败关闭并留下 unknown，而非批准透支。
- `max_responses` 限制整会话显式响应次数；付费 Gemini 必须为 1。每次请求的输出上限会收紧到剩余额度，但不会把客户端原本较小的上限放大。
- `input_per_million` / `cached_input_per_million` / `output_per_million` 分别按 `text/audio/image/video` 定价。每个实际用到的模态/缓存价格必须显式存在；缺失不默认为文本价或零元。**音频 base64 长度、音频秒数及字符估算都不作为 token 结算证据。**

金额使用与现有账户一致的整数 `10^-15` 币种单位；配置价格是每百万 token 的十进制字符串，最多 9 位小数。计算公式为每个模态的：

```text
(输入 token − 缓存输入 token) × 普通输入单价
+ 缓存输入 token × 缓存输入单价
+ 输出 token × 输出单价
```

缓存是输入的子集，不另加一次输入量。OpenAI usage 的总数、各模态和缓存子集必须相符；按 response ID 去重，同 ID 用量冲突拒绝。Gemini 单回合的周期性快照只保留最新值、不相加；缺明细、退回、不认识的模态或总数不相符不结算。思考 token 只在官方独立字段及总量能够完整核对时计入文本输出，不重复加 Responses 已包含的 reasoning。

准入先复用原有鉴权、模型 allowlist、租户并发、TPM/账户 token 配额，以及 HTTP/SSE/视频共用的本机余额/日月金额预算，按所有已配置输入/输出模态的最坏费率冻结整会话资金。不能以更便宜的旧文本 price book 替代音频冻结。账户的 grant 必须覆盖最坏敞口，否则配置或准入明确失败。含实时账务时 `batch_records` 限定不超过 1024，以保持 WAL 批次字节有界；仅 WS 记录分配扩展证据，普通 HTTP 热路径记录大小不变。

正常结束且没有未结输入/响应时，以可信用量结算、退还未使用冻结；已验证最终 usage 后的下游异常不抹掉已知费用。每条账本完成记录的 `realtime` 字段包含不可变模型策略/模态价快照、累计用量、完成次数和完整性标记；账本重放会重新核对价格、费用、版本及 token。日志/账本不保存音频正文、会话文本、供应商密钥或客户端 Cookie。

派发后缺终态、usage 缺失、供应商违反上界、会话取消且仍有未结输入等，进入 **unknown**：保留冻结，绝不当作免费/零 token、绝不自动重发计费请求。unknown 沿用现有本机账本的审计/人工恢复责任，没有自动财务裁决或新的在线核销接口；处理时要保留原记录、厂商账单证据和备份，不能通过删除账本/重启回收资金。`Unsent` 只有未派发的失败，按原规则归还。

没有配置本机 accounting 时只提供传输/鉴权；HostManaged 宿主自行收费。只配置 TPM 的接入仍须有明确 policy 及匹配 token_models，以便对整会话保守预留配额。长会话的配额属于准入窗口预留，不声称实现供应商逐秒计费或逐分钟账单拆分。

## 会话安全与资源

- 普通网关 API Key 仍通过 `Authorization: Bearer ...`；上游凭据仅从 SecretProvider/环境引用解析并构造。OpenAI 使用 Bearer，Gemini 使用 `x-goog-api-key`。不转发客户端 Authorization、Cookie 或任意 headers；不允许 query key/任意上游 URL 注入。
- 上游仅固定 WSS；明文 WS 仅 loopback mock。TLS 校验保持开启；当前自定义 CA 与 WS 组合明确拒绝，不偷偷跳过校验。
- 浏览器 Origin 默认全部拒绝（没有 Origin 的服务端 SDK 不受此项影响）。需要浏览器时在 `allowed_origins` 精确列举；无通配符。浏览器原生 WebSocket 不能随意添加 Authorization，须由已鉴权的宿主入口处理；没有实现把长期 key 放子协议或 query 的变通。
- 无无界队列。单帧/完整消息复用 `max_event_bytes`；整会话有 `max_session_messages`、`max_session_bytes`，还有空闲、总时长和写超时。控制帧两跳独立处理；音频位于厂商 JSON 的 base64 字段，不把原始 PCM 二进制帧误当通用协议。支持厂商以 binary frame 发送 UTF-8 JSON 的服务端消息。
- 连接升级后仍持有全局/路由/上游/租户容量、编码负载预算、实例任务与旧配置快照；CLI 的 `max_connections` 也不提前归还。shutdown 会终止会话、释放资源，并把未完成计费送入账本。Embed 需要宿主支持 HTTP Upgrade（Axum 默认可处理；裸 Hyper 必须 `.with_upgrades()`）。
- 同连接 Responses ID 才能续接；多租户不接受外部 conversation/resource ID 或 Gemini session resumption handle。没有实现持久会话归属仓库、断线自动恢复或自动重试。

## 有意保留的边界

付费 Realtime 强制 GA `audio.input.turn_detection = null` 并等待确认。发送音频 append/commit，然后显式 response.create；下一轮须等待 response.done，可先 response.cancel 取消本轮。此模式**不是自动 VAD、自由打断或全双工语音 agent 的全部体验**。独立输入转写有额外账单，目前拒绝。

付费 Gemini 强制关闭自动活动检测；使用 clientContent 的 turnComplete，或 realtimeInput 的 activityStart/audio/activityEnd。单个生成完成后关闭并重新建立下一连接；没有声称已确定多轮周期性 usage 的累计语义。

付费 Responses 不启用多 lane、mid-turn steering、图片/文件 token 价格推断、外部 prompt/state、服务档位或单独收费的 hosted tools；普通函数工具仅传输请求/结果，不在网关执行。Gemini 付费模式暂不支持工具和独立转写。WebRTC/SIP、按分钟收费模型、BYOK、Portal 中心结算、模型 fallback、客户端 WASM Session 的 WS transport 不在本次范围内；相关配置/操作拒绝而非绕过计费。

## 验证

```sh
cargo test --locked -p restai-kernel --test realtime --test realtime_conversion
cargo test --locked -p restai-gateway-runtime --no-default-features --features protocols,javascript websocket -- --test-threads=1
cargo test --locked -p restai --no-default-features --features protocols --test websocket
```

覆盖独立官方格式的合成消息、精确模态价格、缓存子集、重复/冲突终态、缺 usage、未知/额外费用、上下界、真实双跳 Upgrade、三种协议的持久结算、unknown、凭据隔离、Origin/模型鉴权、价格快照重放、防篡改、HTTP JSON/SSE/WS 同端点共存和退出容量回收。不是供应商真实计费/时延验收；上线前还需使用授权测试账户核对实际模型 usage 与发票。

本次转换/插件验证结果与来源限制见 [websocket-conversion-validation.md](websocket-conversion-validation.md)。历史 [Respan benchmark](respan-benchmark.md) 的结果对应当时源码，本次不覆盖、重标或假称其包含新的 WS 转换性能。


## Portal 动态媒体与 WS（2026-10-29）

本节更新上文旧实现阶段的范围限制；历史验证记录不变。媒体和 WS 已接入 Portal 动态目录、Key 路由/模型权限、渠道选择、供应商静态密钥、独立请求头 BYOK，以及原有 grant / 精确 kernel 计价 / WAL。节点入口仍由 TOML 声明，不由目录创建。示例为 `src/core/examples/portal-multimodal.toml`。旧网关须先升级，不能仅换门户配置。

- 原生 WS 用 `?model=<provider/model>` 选择公开模型，凭据不能放在 query 中。先鉴权再拨号，固定所选渠道和上游裸模型，禁止会话内换模型。WS 只与审计过的 WS 协议互转，不转 HTTP 聊天。
- Portal Key 用于身份与 allowlist；BYOK 使用另外的 `X-Restai-Upstream-Key`，不申请平台 grant，不把未知成本算成零。上游不接收 Portal Key 或浏览器 Cookie。
- Responses WS、Realtime 和 Gemini Live 的平台销售价采用显式 Token 计划，统一对各模态应用输入/输出/缓存读价；不是推测供应商分模态成本。Token 上界覆盖整段会话。Responses / Realtime 最多 4096 个响应；Gemini Live 为避免累计用量歧义限单轮。
- DashScope ASR/TTS 与 HTTP→WS 桥接按最终秒数/字符证明结算；语音单位不冒充 Token，有 Token 限额而无可证明上界时失败关闭。
- 媒体预付费限唯一 `default` 档：图片张数、TTS 字符或 PCM/WAV 时长、ASR 时长、嵌入 Token。原生 ASR 上传需要有界 PCM WAV；分数/缺失时长无最终证明时保持 UNKNOWN。预付费 operation SSE、重排序和不明确的复杂价格档在发送前拒绝。
- 视频创建须启用 `portal.durable_request = true`，并显式限制时长、数量、分辨率。立即返回可信完成证据可落 FINAL；排队/缺少完成证据时保留完整预留并落 UNKNOWN。没有自动轮询、跨请求资源归属库、共享凭据下的资源 get/delete 或 TTL 退款。需管理员基于真实供应商证据追加裁决。
- 断开或缺失终态证据不会自动结为零。没有已完成响应时，UNKNOWN Token 保持 null；资金及历史记录沿用原有不可变、幂等与恢复规则。

可运行 `python3 scripts/test_portal_multimodal.py --gateway /absolute/path/to/restai` 验证真实 CLI 与本机 Portal / HTTP / WS 模拟服务（不调用付费上游）。
