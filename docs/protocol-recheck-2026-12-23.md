# 协议二次复查与参数兼容性

2026-12-23 · [后续参数适配、仍会报错的条件及验证](protocol-parameter-errors.md) · [上轮对照表](protocol-compatibility.md) · [按适配器索引的 162 份官方资料、抓取时间与 SHA-256](protocol-recheck-2026-12-23.sources.json)

本文记录审计时的严格转换行为。当前默认策略见[宽松模式下仍会报错的参数](protocol-loose-errors.md)。

覆盖全特性构建的 46 个内置适配器。复取上轮 159 份资料，另外核对 Cohere 维度表、OpenAI Python SDK 的向量客户端与解析器。93 个原始文件的哈希改变，6 份提取文本有差异。Google Discovery 解析为 JSON 后相同，其余差异来自登录提示或站点配置。本轮主要处理已有官方字段被拒绝或转换时遗漏的情况。

## 调用方需要注意的变化

- [Chat](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create) 的 `logprobs: true` 对应 [Responses](https://developers.openai.com/api/reference/resources/responses/methods/create) 的 `include: ["message.output_text.logprobs"]`。支持 0 至 20 个备选 token，保留原始概率和字节数组。SSE 逐段关联，结束快照与增量冲突时中止。拒答概率、多候选以及需要本地裁断 token 的组合仍有限制。
- 两个 OpenAI 接口之间保留 `prompt_cache_key`、`prompt_cache_retention`、`prompt_cache_options.mode` 和 `ttl: "30m"`。最低生存时间和最长保留策略分别处理。[缓存指南](https://developers.openai.com/api/docs/guides/prompt-caching)中的 Responses 专有预热、比较和 12h TTL 不能下发给 Chat。共享凭据下还会检查缓存比较、编辑状态和续跑令牌的资源归属。
- 请求中的 `service_tier` 与返回的实际等级分开。仅在上游报告时写入实际等级。审核策略保留输入和输出模式，单项审核结果在两种封装间转换，错误原样保留。付费路径仍要求计量依据，不能凭新字段放行未定价服务等级。
- [GenerateContent](https://ai.google.dev/api/generate-content) 与 [Interactions](https://ai.google.dev/api/interactions-api) 共用 5 个安全分类和 4 个阈值。概率模式可转，严重度模式没有等价目标。`BLOCK_NONE` 允许所有内容，`OFF` 关闭过滤，二者不能互换。缓存 `OFF` 关闭写入，仍允许读取。Google 种子限 int32。标签、等级和安全设置仅在能保留含义的目标间转换。
- GPT-6 Luna 和 GPT-6.3 Astra 转换请求的停止序列由网关本地执行。Claude Sonnet 5.6 和新版 Messages 禁用的抽样参数仍会报错，避免无提示地改变采样行为。参见 [Claude 迁移指南](https://platform.claude.com/docs/en/models/sonnet-5-6/migration-guide)。
- [图片生成](https://aistudio.google.com/docs/image-generation.md?generate-content=true)只对有精确尺寸对应的模型转换 `1024x1024`。显式背景受 Nano Banana 3 和相应 API 版本限制，透明背景不可配 JPEG。未提供图片转码或外部素材抓取。
- [Gemini 3.8 TTS](https://aistudio.google.com/docs/speech-generation.md?generate-content=true) 的非流式输出默认 WAV。转换器可以显式请求 L16，校验完整 WAV，并按客户端格式决定是否添加或移除文件头。OpenAI 原生音色名仍需路由映射，目标未知时不猜测音色。旧版语音接口的停用日历见[原审计](protocol-audit-2026-12-23.md)。
- [OpenAI Python SDK](https://github.com/openai/openai-python/blob/main/src/openai/lib/_parsing/_embeddings.py) 在未显式指定时会请求 base64。跨供应商转换先取浮点向量，再按小端 float32 编码。[Cohere 维度表](https://docs.cohere.com/docs/cohere-embed)中 v4 支持 256、512、1024、1536，v5 Fast 和 Pro 增加 768、2048。
- 直接构造 Rust 结构体时，`GenerateRequest` 补 `generation_options: Default::default()`，`Completion` 补 `openai_metadata: None`。原有 JSON 可省略这两项。穷举匹配需覆盖 `Content::TextWithLogprobs`、`Delta::TextWithLogprobs`、`Delta::OpenaiMetadata` 和语音桥的 `OutputFormat::GeminiWav`。

## 逐项对照

协议名链接至对应官方资料。表中“适配”表示这轮有代码变更，“复核”表示沿用现有支持边界，“历史”表示仅兼容其他服务或本地模拟。原生转发仍受身份、资源归属、计量和路由约束。

| 协议 | 本轮 | 支持范围与限制 |
| --- | --- | --- |
| [`openai`](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create) | 适配 | 服务等级、审核、缓存、用户标识、文本概率、抽样、关闭存储和纯文本默认值。多候选、音频输出、非空词表偏置、预测补全走原生。 |
| [`openai-responses`](https://developers.openai.com/api/reference/resources/responses/methods/create) | 适配 | 双向保留审核和实际服务等级，响应上下文补采样、格式和标识。状态 ID、预热、诊断、12h 缓存、自动截断和额外输出走原生。 |
| [`anthropic`](https://platform.claude.com/docs/en/api/messages/create) | 适配 | 旧版 top_k 可与 GenerateContent 互转。user_id 和 auto 服务等级可与 OpenAI 互转。standard_only、恢复令牌和专属工具需原生。 |
| [`gemini`](https://ai.google.dev/api/generate-content) | 适配 | 新文本 responseFormat、纯文本模态、抽样、种子、安全、标签、缓存和服务等级。显式缓存资源和模型专属能力仍需原生。 |
| [`gemini-interactions`](https://ai.google.dev/static/api/interactions.openapi.json) | 适配 | 等级和思考摘要、单项格式数组、旧版文本 MIME、种子及 Google 共享控制。Agent、后台、恢复及有状态调用需原生。 |
| [`openai-realtime`](https://developers.openai.com/api/reference/resources/realtime/client-events) | 复核 | 原生会话和限定的文本桥接。音频编解码和会话状态按原协议处理。 |
| [`openai-responses-ws`](https://developers.openai.com/api/docs/guides/websocket-mode) | 复核 | 保留单流错误和流 ID。严格计量时多路并发须具备独立用量证据。 |
| [`openai-live`](https://developers.openai.com/api/reference/resources/live/primary-websocket) | 复核 | 连接、回放与分支受宿主会话授权约束。 |
| [`gemini-live`](https://ai.google.dev/api/live) | 复核 | 回合进度、结束及累计用量沿用上轮修复。 |
| [`gemini-live-interactions`](https://aistudio.google.com/docs/live-api/live-interactions.md) | 复核 | 独立 WebSocket 握手和事件。不能用旧 Live 的 setup 替代。 |
| [`openai-response-get`](https://developers.openai.com/api/reference/resources/responses/methods/retrieve) | 复核 | 按资源 ID 和所有权访问原生响应。 |
| [`openai-response-delete`](https://developers.openai.com/api/reference/resources/responses/methods/delete) | 复核 | 原生删除并检查资源归属。 |
| [`openai-response-cancel`](https://developers.openai.com/api/reference/resources/responses/methods/cancel) | 复核 | 原生取消，不能靠结束本地流模拟。 |
| [`openai-response-input-items`](https://developers.openai.com/api/reference/resources/responses/subresources/input_items/methods/list) | 复核 | 原生资源列表和分页，限定可访问的响应。 |
| [`openai-response-compact`](https://developers.openai.com/api/reference/resources/responses/methods/compact) | 复核 | 独立压缩操作，保留不透明压缩状态。 |
| [`openai-realtime-calls`](https://developers.openai.com/api/reference/resources/realtime/subresources/calls/methods/create) | 复核 | SDP 与 multipart 传输和会话模型固定。 |
| [`gemini-interaction-get`](https://ai.google.dev/static/api/interactions.openapi.json) | 复核 | GET 的流式恢复和事件 ID 保持原生。 |
| [`gemini-interaction-delete`](https://ai.google.dev/static/api/interactions.openapi.json) | 复核 | 保留原生删除和资源授权。 |
| [`gemini-interaction-cancel`](https://ai.google.dev/static/api/interactions.openapi.json) | 复核 | 保留原生取消和资源授权。 |
| [`gemini-interaction-auth-tokens`](https://aistudio.google.com/docs/live-api/live-interactions.md) | 复核 | 交互会话的短期凭据使用独立资源操作。 |
| [`openai-images`](https://developers.openai.com/api/reference/resources/images/methods/generate) | 适配 | 默认选项、特定模型的正方形尺寸、背景和 PNG/JPEG。部分图片流、非等价尺寸、压缩和 GIF 等需原生。 |
| [`openai-image-edits`](https://developers.openai.com/api/reference/resources/images/methods/edit) | 适配 | 内联图和 multipart 同步支持默认选项，反向允许提示词在图片前或后。遮罩、存储编辑和远端资源需原生及授权。 |
| [`gemini-images`](https://ai.google.dev/gemini-api/docs/image-generation) | 适配 | 新版 responseFormat.image、旧版 imageConfig、实际 MIME 和单轮编辑。多轮与签名状态仍需原生。 |
| [`imagen-images`](https://ai.google.dev/gemini-api/docs/imagen) | 历史 | 官方服务已关闭，仅保留兼容服务支持。 |
| [`openai-speech`](https://developers.openai.com/api/reference/resources/audio/subresources/speech/methods/create) | 适配 | 显式 PCM 或 WAV 可接 Gemini 3.8 TTS，支持风格指令。MP3 等需要真实编码器或原生服务。 |
| [`gemini-speech`](https://ai.google.dev/gemini-api/docs/speech-generation) | 适配 | 新版 voice、speechMetadata.style 和音频格式、旧音色格式、WAV 与 24 kHz 单声道 PCM16。多说话人和重采样需原生。 |
| [`openai-transcriptions`](https://developers.openai.com/api/reference/resources/audio/subresources/transcriptions/methods/create) | 复核 | 原生音频上传和受支持的 ASR 桥接。时间戳与说话人信息不能从纯文本推算。 |
| [`openai-translations`](https://developers.openai.com/api/reference/resources/audio/subresources/translations/methods/create) | 复核 | 保持原生文件翻译。实时翻译使用独立会话。 |
| [`dashscope-asr-ws`](https://help.aliyun.com/zh/model-studio/websocket-for-paraformer-real-time-service) | 复核 | 二进制音频、增量替换、任务终态和计量。 |
| [`dashscope-tts-ws`](https://help.aliyun.com/zh/model-studio/cosyvoice-websocket-api) | 适配 | 通过共享语音转换器接收新版 Gemini 音色与指令，对需要 WAV 的调用封装一次文件头。 |
| [`openai-videos`](https://developers.openai.com/api/reference/resources/videos/methods/create) | 历史 | 官方旧任务创建接口已关闭，保留兼容服务和模拟测试。 |
| [`openai-video-get`](https://developers.openai.com/api/reference/resources/videos/methods/retrieve) | 历史 | 兼容服务查询既有任务，不跨供应商复用 ID。 |
| [`openai-video-delete`](https://developers.openai.com/api/reference/resources/videos/methods/delete) | 历史 | 兼容服务按归属删除，保留结算约束。 |
| [`openai-video-list`](https://developers.openai.com/api/reference/resources/videos/methods/list) | 历史 | 兼容服务原生列表。 |
| [`openai-video-content`](https://developers.openai.com/api/reference/resources/videos/methods/download_content) | 历史 | 兼容服务二进制内容。 |
| [`openai-video-remix`](https://developers.openai.com/api/reference/resources/videos/methods/remix) | 历史 | 兼容服务原生重混。 |
| [`veo-videos`](https://ai.google.dev/gemini-api/docs/video) | 历史 | 旧 Veo Preview 服务已关闭，新模型任务使用其原生接口。 |
| [`veo-video-get`](https://ai.google.dev/gemini-api/docs/video) | 历史 | 保留兼容查询，旧任务不能迁移到新模型。 |
| [`openai-embeddings`](https://developers.openai.com/api/reference/resources/embeddings/methods/create) | 适配 | 支持 float 和 base64，校验顺序、数量与维度。数字 token 数组需模型对应的分词器。 |
| [`cohere-embeddings`](https://docs.cohere.com/v2/reference/embed) | 适配 | Embed v4/v5 维度表及文本批量校验。用途由请求或配置明示，禁止推断查询与建库语义。 |
| [`dashscope-embeddings`](https://help.aliyun.com/zh/model-studio/multimodal-embedding-api-reference) | 适配 | 批量按索引还原，复用浮点校验与编码，拒绝缺失或重复索引。 |
| [`cohere-rerank`](https://docs.cohere.com/v2/reference/rerank) | 复核 | 保留文本排序与计费量语义。不能从 token 反推 search_units。 |
| [`dashscope-rerank`](https://help.aliyun.com/zh/model-studio/text-rerank-api) | 复核 | 排序结果按文档序号校验，保留源端用量。 |
| [`typesafe-systemone`](https://docs.typesafe.ai/api.md) | 复核 | 原生请求、错误和供应商用量的独立通路。 |
| [`cloudflare-clairic`](https://developers.cloudflare.com/workers-ai/models/clairic/) | 复核 | 保留图片与文档合计上限和大小约束，PDF 实际页数由上游判定。 |
| [`s3-audio-upload`](https://docs.aws.amazon.com/AmazonS3/latest/API/API_PutObject.html) | 复核 | 原生上传、对象归属、分片及签名有效性由现有存储路径负责。 |

## 验证结果

| 检查 | 通过情况 |
| --- | --- |
| Rust 工作区，锁定依赖并启用全部特性 | 1,372 项通过，0 失败。默认忽略的 9 项见下文 |
| 内核、客户端、FFI 精简构建测试 | 无默认特性 148 项，单独启用 OpenAI 193 项、Anthropic 172 项、Gemini 214 项 |
| 内核独立编译 | 无默认特性，以及分别启用 OpenAI、Anthropic、Gemini、Cloudflare、TypeSafe，共 6 组。精简构建有未使用代码警告 |
| 真实 WASM 与 Node | 基线版 48 项，SIMD 版 48 项 |
| Rust C ABI 的客户端绑定 | [客户端验证脚本](../src/client_embed/scripts/verify.sh)中列出的 Go 绑定竞态检测和 Swift 转换与计量冒烟测试通过，分别使用本轮 Rust 动态库 |
| CI 与配置 | 80 项 Python 测试、协议样本完整性、共享边界、24 份配置和 `git diff --check` 通过 |

默认忽略的 6 个手动基准用 release 配置单独执行，6 项均通过。运行时关闭 LTO 并设 16 个代码生成单元。这里只核验是否运行成功，不报告性能。另 3 个入口供崩溃恢复测试启动子进程，父测试已执行。各特性组合有重叠测试，数字不累加。

新增覆盖可从[参数专项](../src/kernel/tests/parameters.rs)、[真实 HTTP 回环](../src/embed/tests/conformance.rs)、[向量 HTTP 转换](../src/embed/tests/retrieval_usage.rs)、[资源引用](../src/kernel/tests/resource_authorization.rs)和 [WASM 调用](../src/client_embed/tests/js.test.mjs)复查。覆盖成功转换、错误拒绝、实际发给上游的 JSON、流式结束快照和用量。原始协议样本的 16 条来源记录仍保留采样当时的版本，本轮资料另建索引。

验证使用本地模拟上游和官方文档样本，没有调用供应商生产 API。模型权限、地区开放情况、实网限额、计费及 WebRTC 媒体连接需要在部署环境另验。未覆盖的专属参数仍可在授权且符合路由约束的同协议接口使用。

```sh
cargo test --workspace --all-features --locked --offline --no-fail-fast -- --test-threads=3
python3 .github/ci/check_protocol_fixtures.py
python3 .github/ci/check_shared_boundaries.py
python3 -m unittest discover -s .github/ci -p 'test_*.py'
```
