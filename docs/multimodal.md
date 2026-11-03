# Responses、媒体内容与非聊天端点

实现/复核日期：2026-10-18。这里借鉴 LiteLLM 的**端点分类和供应商适配思路**，不是宣称已复刻 LiteLLM 的全部供应商、模型、鉴权方式或工具运行时。

## 一、三层能力不能混为一谈

1. **原生同协议转发**：固定 URL、认证、并发/读体/字节预算、连接池、错误清理和取消生命周期复用原生网关。保留未知 JSON/二进制/SSE；仅在该操作有 model 字段时修改配置指定的 model（cancel/remix 等资源动作不注入 model）。供应商新增字段通常不必先扩充 canonical 数据模型。
2. **跨协议内容转换**：内核显式映射文本、工具、拒答及可表达的媒体内容；目标协议没有等价语义时在发送请求前拒绝，不猜 MIME、不偷偷 fetch URL、不把附件或 provider tools 压成文本。
3. **端点操作转换**：图片生成、语音合成、嵌入等有明确转换器。视频任务、上传、转写、翻译、rerank 和资源操作当前以供应商原生格式为主；独立 ASR/TTS 另支持 [HTTP→DashScope WS 桥接](speech-bridge.md)；不能把视频任务当作聊天 SSE。

### 端点与编译能力

`protocol-openai` 注册下列适配器：

| 适配器 | 请求方法 / 用途 |
| --- | --- |
| `openai` | POST Chat Completions |
| `openai-responses` | POST Responses；JSON / SSE |
| `openai-response-get` | GET / DELETE `/responses/{id}` |
| `openai-response-delete` | DELETE `/responses/{id}` |
| `openai-response-cancel` | POST `/responses/{id}/cancel` |
| `openai-response-input-items` | GET `/responses/{id}/input_items` |
| `openai-images` / `openai-image-edits` | POST 图片生成 / multipart 编辑 |
| `openai-speech` | POST JSON 输入，音频二进制或原生 SSE 输出 |
| `openai-transcriptions` / `openai-translations` | POST multipart；原生 JSON / 文本 / SSE 输出 |
| `openai-videos` | POST 创建、GET 列表 |
| `openai-video-get` | GET 状态、DELETE 资源 |
| `openai-video-list` / `openai-video-delete` | 显式 GET 列表 / DELETE |
| `openai-video-content` | GET 视频内容二进制 |
| `openai-video-remix` | POST 指定视频 remix |
| `openai-embeddings` | POST JSON |
| `cohere-embeddings` / `cohere-rerank` | POST Cohere 原生 JSON；当前复用 OpenAI feature 开关，不表示 Cohere 是 OpenAI 协议 |

`protocol-gemini` 另提供独立 `gemini-interactions` 及 get/delete/cancel 资源适配器，准确边界见 [Interactions](gemini-interactions.md)。

`protocol-gemini` 另注册：`gemini`、`gemini-images`、`imagen-images`、`gemini-speech`、`veo-videos`、`veo-video-get`。`protocol-anthropic` 注册 `anthropic`。不引入 HTTP runtime 的 kernel/WASM 仍可以使用纯内容/JSON 转换函数；**客户端 `Session` 不负责 multipart、二进制端点或视频任务传输**，会拒绝把 operation 适配器当成聊天会话。

模型名由部署配置指定，不内置可能过期的可用模型/价格列表。使用兼容 OpenAI 的其他供应商时可以复用适配器和固定 URL；兼容接口不意味着其扩展字段可映射到 Anthropic/Gemini。Azure、Bedrock 等独立鉴权/签名尚非此处内置能力。

## 二、Responses 转换范围

### 原生 Responses

`openai-responses` → `openai-responses` 保留原生输入、输出和未知扩展，包括 reasoning、provider tools、后台状态等。网关**不执行** web search、computer use、code interpreter、MCP 或工具函数；这些是上游自己的能力。同协议路径不向 Responses 注入 Chat Completions 的 `stream_options`。

### 跨协议 JSON / SSE

已经实现：

- string / message 输入，instructions，函数调用和文本函数结果；图像/附件使用统一媒体类型。
- `max_output_tokens`、temperature、top_p、函数 tools / choice。
- 最终 completed / incomplete，文本、函数调用、拒答（仅具有等价 refusal 表示的协议），input/output/cached usage 观察。
- SSE created / in_progress、message/content 生命周期、文本和拒答增量、并行函数参数、最终 usage 和 terminal。
- 有界序号/身份/索引/内存校验；done 内容和终态内容必须与已接收增量一致；截断、重复 start、终态状态冲突和流篡改失败关闭。
- 不编造 cached/reasoning token 的零值明细。

仍需原生 Responses 或自定义适配器的部分：stateful IDs / conversations、store/background、非等价 reasoning 控制与加密 reasoning items、structured output/strict tools、annotations/logprobs、托管工具和生成媒体事件、结构化多模态 function outputs。无等价映射的字段明确报 Unsupported。**“完整原生转发”不等于“完整跨协议 Responses 特性对等”。**

Anthropic 要求输出上限；从 Responses 路由至 Anthropic 必须提交 `max_output_tokens`。本实现不猜一个可能导致意外费用的默认上限。

## 三、多模态消息

内核 `Content::Media(Media)` 表示 `Image / Audio / Video / Document`。source 显式区分 URL、inline base64、provider-scoped file ID；另保留 MIME、filename、image detail。没有隐式下载、磁盘读取或重编码。

| 内容 | 支持转换 | 重要约束 |
| --- | --- | --- |
| 图片 | OpenAI Chat / Responses ↔ Anthropic ↔ Gemini | inline base64 可映射；Gemini 需要明确 MIME；不猜 HTTP URL 后缀；非默认 detail 不能静默丢弃 |
| PDF / 文本附件 | OpenAI Chat / Responses ↔ Anthropic；Gemini 明确 MIME 的附件 | Anthropic 文本 source 保持为文档而非普通提示词；不支持的 filename / citations / cache control 等拒绝转换 |
| 音频输入 | OpenAI Chat inline wav/mp3 ↔ Gemini 相应 MIME | Anthropic 无等价内容块；Responses 已复核的输入 schema 没有音频输入，不捏造字段 |
| 视频输入 | Gemini inlineData / fileData；其他协议原生透传 | `gs://` 不伪装成 HTTP URL；视频裁剪/采样等 provider 参数不静默丢弃 |
| 生成媒体输出 | Gemini typed media 解码/编码；专用生成端点 | 不能表示成 Chat 文本输出的媒体不会变成 null |

base64 做无解码分配的字母表、padding 和 padding bits 校验；显式解码有大小上限。URL 拒绝 file/ftp、用户密码和 fragment；provider file ID 不跨厂商移植。`detail=auto` 归一化为缺省值。

## 四、生成端点转换矩阵

| 客户端 → 上游 | 实现 |
| --- | --- |
| OpenAI images ↔ Gemini images / Imagen | 文本 prompt、有限等价参数；OpenAI 客户端必须明确 `response_format`；n/size 不存在等价控制时拒绝 |
| OpenAI speech → Gemini speech | 精确传入目标 voice 名；仅 PCM/WAV，无隐式 MP3/Opus/FLAC 转码；按声明的 PCM16 sample rate 封装 WAV |
| Gemini speech → OpenAI speech | 单 voice / AUDIO，原生 PCM 输出封装回 Gemini inlineData；不猜供应商 voice 对照表 |
| OpenAI embeddings → Cohere embeddings | 文本 / 文本数组，float；请求必须显式提供 `input_type` 扩展，绝不默认 search_document |
| Cohere embeddings → OpenAI embeddings | 不自动转换 task-specific 请求；原生路由可用 |
| 视频 / Veo / Sora、转写、翻译、编辑、rerank | 原生端点；没有跨厂商视频 job ID 伪映射、自动轮询或自动重放 |

图片结果中的伴随文本、usage、安全信息和其他供应商元数据放在 `restai.provider_metadata` 兼容扩展中，并标记 `restai.source_protocol`；不会再复制一份 base64 负载。如果调用方严格禁止额外字段，应使用原生协议，而不是丢弃这些元数据。URL/base64 形式不一致时要求宿主存储/下载映射，本内核不暗中代劳。

## 五、安全、账务与宿主责任

- 所有 operation 路由必须有固定 `upstream_model`；不能配置聊天 filters、stream override 或聊天模型 fallback。未知行为不被悄悄跳过。
- `{id}` 仅允许一个安全路径段；ID 只包含 ASCII 字母数字、`_`、`-`，最长 256。资源目标来自配置，不接受任意 URL。
- GET/DELETE 空请求体；query 只放行对应端点的有限分页/variant/include 参数，拒绝 api_key/url 等注入。
- 鉴权在读上传体之前；图片/音频/视频共享执行与 origin 限额、连接池和取消/shutdown 跟踪。非幂等生成请求派发一次；不自动重试、轮询、remix 或下载另一个 URL。
- 超过 `json_offload_threshold_bytes` 的跨协议媒体 JSON/音频封装进入共享有界 JSON job 池；取消调用后任务的真实预算保留到 CPU 工作结束。
- 二进制输出按拉取转发，不全量 JSON 化；已知长度的末帧与未知长度的所有未消费帧都保留生命周期。EOF 不代表客户端已消费完；不会提前归还并发容量。
- **通用资源仍没有内置持久化归属库。** 已显式配置 `access.accounting.video_models` 的视频任务例外：采用同一本机账本持久校验归属，见 [视频计费](video-billing.md)。其余端点： 使用 `Config.access` 共享 provider 凭证时，resource/list 路由及状态/file ID 引用默认拒绝；视频创建路由的 GET 列表同样拒绝。HostManaged 或单主体 API key 挂载资源端点时，宿主必须校验资源归属，并在入网关前鉴权。不能把一个 provider job ID 当作租户授权。
- 媒体引用检查同时覆盖 `image` / `images[]` / `mask` / `input_image_mask`、`instances` 及 reference-image/video 容器；其中的 `file_id` / file URI 与消息中的资源引用一样，在共享租户模式下拒绝。工具 schema、函数业务参数与 metadata 不作为 provider 资源容器递归扫描，避免同名业务字段误报。此检查不是资源归属库，新增供应商资源字段仍需补充协议契约测试。
- 图片张数、音频时长、视频秒数和工具调用费不是零 token。除显式配置的本机 OpenAI/Veo 视频计费路由外，严格 token 财务/TPM 路由仍拒绝 operation 适配器；其他媒体单位定价/扣费及 Portal 视频计费未实现。可观察供应商元数据不等于已可信结算。
- 原生实时 WebSocket 音频与模态计费另见 [WebSocket 支持范围](websocket.md)，不能把它等同于全部实时模型能力。跨厂商 Realtime ↔ Live 的已实现公共子集见该文档；独立 ASR/TTS 的 [HTTP→任务 WS 桥接](speech-bridge.md) 不等于通用音频编解码器。当前未内置通用媒体编解码器、Range/断点下载、批处理执行器、Responses compact、跨厂商视频任务规范化或全部 LiteLLM 供应商。不要把此版本作为这些功能已上线的依据。

## 六、接入与验证

示例 `src/core/examples/multimodal.toml` 只指向 loopback mock，不含真实密钥，不会调用付费模型：

```sh
cargo run --locked -- --config src/core/examples/multimodal.toml --check
cargo test --locked -p restai-kernel --all-features --test multimodal --test operations --test json
cargo test --locked -p restai-embed --all-features --test multimodal
```

新增路径保持职责化 owner：

- `kernel/protocol/model/media.rs`：可移植媒体模型与内容转换。
- `kernel/protocol/responses/`：Responses 请求、最终响应和 SSE。
- `kernel/protocol/operations/`：端点声明、JSON 转换、借用 multipart 与安全路径绑定。
- `gateway_runtime/gateway/engine/operations.rs`：唯一原生端点传输编排，不复制鉴权/预算/池实现。

验证计数、分配测量和日志位置见 [本轮验证](multimodal-validation.md)。

## 七、参考资料与复核证据

参考官方 SDK schema 而非猜测字段。已下载材料和 SHA-256 列于 `docs/multimodal-sources.json`；URL 的 main 分支是可变来源，不冒充固定 commit。此次读取的是公开源码/文档，没有调用模型 API。

- LiteLLM supported endpoints / Responses API / `/docs/videos` / Veo 文档；Google 官方 speech generation 格式示例。
- OpenAI Python SDK Responses create/response/events/input、image、speech、transcription、video schemas。
- Google python-genai types；Anthropic Python SDK image/document schemas。
- LiteLLM `/docs/video_generation` 在此次获取时返回 404；**不是已成功复核的来源**。

测试只证明实现与本地协议 fixtures 的一致性，不等于厂商线上所有模型兼容认证，也不是吞吐性能保证。既有 benchmark 证据不重写；性能回归单独运行 release allocation tests。

## 后续 S3 媒体增量

音频直传与视频私有对象下载现可显式启用 S3 兼容存储，见 [S3 媒体接入](s3-media.md)。这不改变跨协议能力矩阵，不改变其他 provider 资源归属和媒体计费限制；本机受管视频例外见 [视频计费](video-billing.md)。

## 思考协议补充

Chat Completions 扩展、Messages thinking、Gemini 可见 thought 和 Responses effort 的新增适配、签名边界与测试范围见 [reasoning.md](reasoning.md)。不能把可见思考文本等同于可重放的加密状态。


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
