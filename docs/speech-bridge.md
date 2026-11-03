# HTTP → WebSocket ASR / TTS

对外使用普通 HTTP 音频接口，内部建立一个供应商 WebSocket 连接执行一个任务；**不是客户端 Upgrade，不是实时对话模型冒充独立 ASR/TTS，也不是任意 WS 协议的通用代理**。CLI / Embed 共用同一个 runtime；WASM 客户端没有新增网络 transport。

客户端实时推流的新链路见 [原生 WS 实时 ASR/TTS](speech-websocket.md)；本文仍仅描述非流式 HTTP 桥接。

## 支持范围

| HTTP 客户端协议 | WS 上游标识 | 供应商任务 | 首版范围 |
| --- | --- | --- | --- |
| `openai-transcriptions` | `dashscope-asr-ws` | DashScope Paraformer `recognition` | 上传完整音频，聚合识别结果，返回 JSON/text |
| `openai-speech` | `dashscope-tts-ws` | DashScope CosyVoice `SpeechSynthesizer` | 一次提交文本，聚合 PCM，返回 PCM/WAV |
| `gemini-speech` | `dashscope-tts-ws` | DashScope CosyVoice `SpeechSynthesizer` | 单条用户文本/单音色，聚合 24kHz PCM，返回 Gemini `inlineData` |

协议按显式标识选择，模型、地域端点、凭据由管理员配置，不从模型名称猜协议。这里没有实现其他供应商、Realtime/Live → 独立 ASR/TTS、WS 客户端 → HTTP 上游、流式 HTTP 输出或连接复用。

## 配置与调用

完整配置见 [`speech-bridge.toml`](../src/core/examples/speech-bridge.toml)。先做离线校验：

```sh
cargo run --locked -p restai --no-default-features --features protocols -- \
  --check --config src/core/examples/speech-bridge.toml
```

离线校验不连接供应商、不调用付费模型、不读取真实 API Key。真正运行前替换示例中的 workspace 域名、选择账户获准的模型并配置 `DASHSCOPE_API_KEY`。示例模型名不是可用性或价格保证。非 loopback 监听器仍需现有网关鉴权或显式可信宿主边界。

### ASR：PCM WAV 文件

```sh
curl http://127.0.0.1:8080/v1/audio/transcriptions \
  -F 'file=@speech.wav' \
  -F 'language=zh' \
  -F 'response_format=json'
```

- 文件只接受 **单声道 PCM16LE WAV**，采样率 8/16/24/48 kHz。校验 RIFF 长度、fmt/data、字节率、对齐、重复 chunk 及奇数字节 padding；不把 WAV 头当作音频发送上游。
- 无容器 PCM 必须同时传 `audio_format=pcm`、`sample_rate=16000` 等明确格式。不会根据文件扩展名猜 MP3/Opus 或采样率。
- `response_format` 缺省为 `json`，可选 `text`。可传 `model`（固定路由模型覆盖它）、已支持的 `language`（zh/en/ja/yue/ko/de/fr/ru）和 `stream=false`。WAV 也可显式声明 `audio_format=wav`；如额外声明 sample_rate，必须与头部一致。
- prompt、temperature、时间戳选项及其他没有上游映射的可选参数直接忽略，不发送给供应商；无映射的 language hint 也忽略。重复字段、无效 model、音频格式/采样率和输出格式错误仍拒绝；不会把请求的 SRT 悄悄改为 JSON。
- 音频以至多 100ms、按实际样本数限速的二进制块发送，同时接收结果。供应商对具体模型采样率的约束仍需管理员核对，不承诺所有配置模型接受所有列出的格式。

### TTS：WAV / PCM

```sh
curl http://127.0.0.1:8080/v1/audio/speech \
  -H 'Content-Type: application/json' \
  -d '{"input":"你好，欢迎使用。","voice":"longanyang","response_format":"wav"}' \
  --output speech.wav
```

- **必须显式传 `response_format=pcm` 或 `wav`**，不会把 OpenAI 默认的 MP3 请求悄悄改为 PCM。两者均请求供应商返回 PCM16LE mono；WAV 在本地封装一次完整头部。
- `voice` 是供应商真实音色 ID，不做 OpenAI 音色名称的猜测转换。
- sample_rate 缺省为 24000 Hz，可显式设置 8000/16000/22050/24000/44100/48000；仍需目标模型支持。
- instructions、SSML 选项、metadata 及其他没有上游映射的可选参数直接丢弃，不进入供应商命令；合法数值的 `speed` 暂无映射时忽略，使用供应商默认语速。必要字段及已映射参数的类型、重复 JSON 字段仍校验。`stream` 仅允许缺省或 false，MP3/Opus、复刻任务管理和流式响应仍未实现；不把响应格式或任务类型不兼容伪装成成功。
- `input` 必须非空，受 `max_text_bytes` 限制，单次还受供应商协议的 20000 字符上限限制。
- PCM 返回 `application/octet-stream`，WAV 返回 `audio/wav`，ASR JSON 返回 `application/json`；响应均带 `Content-Length`、`x-request-id` 和 `Cache-Control: private, no-store`。

### Gemini TTS 客户端 → DashScope TTS WS

节点将入口显式配置为 `client_protocol = "gemini-speech"`，上游仍为 `dashscope-tts-ws`，与 OpenAI TTS 共用同一个有界任务执行器及最终字符用量结算。请求接受一条 user 消息的纯文本 parts、`generationConfig.responseModalities = ["AUDIO"]` 和 `speechConfig.voiceConfig.prebuiltVoiceConfig.voiceName`。音色值须使用上游实际支持的 DashScope ID，不猜测 Gemini 音色别名，也不把提示文本中的“说话风格”当成另一个可映射控制字段。

响应为 `application/json`：单 candidate / model role / `finishReason: "STOP"`，音频在 `inlineData.data`（base64）中，`mimeType: "audio/pcm;rate=24000"`。JSON 封装及 base64 扩容一并受响应和内存预算限制；无可信任务终态不返回部分音频成功。没有映射的顶层/生成/音色配置选项（例如 systemInstruction、temperature）忽略；仍须提供受支持的单音色配置。重复嵌套 JSON 字段、非音频模态、多轮、非文本 parts 或缺少有效音色在拨号前拒绝。

OpenAI Speech ↔ Gemini Speech 的 HTTP 跨协议转换采用相同的可选参数丢弃策略；同协议原生请求仍保留供应商字段，不套用跨协议过滤。该策略不会修改输入文本、猜测音色别名、启用 SSML 或透传客户端指定的上游地址。

Portal 动态入口可在 JSON 顶层增加 `model: "<provider>/<upstream_model>"` 选择公开模型；该字段只用于节点路由，不改变上游固定模型。静态路由可省略它。该入口 URL 仍由节点配置，不会由目录自动生成，也不支持将 Realtime / Gemini Live 会话转换为普通单向 TTS 或将识别冒充翻译。

配置网关鉴权时还须添加对应 `Authorization: Bearer ...`；它不等于供应商密钥，也不会原样转发。

## 任务、资源与失败边界

- HTTP 错误只公开本地白名单中的语音失败分类（例如 `speech_upstream_task_failed`、`speech_missing_final_usage`、`speech_upstream_usage_invalid`），不透传供应商错误正文。关联 `x-request-id` 的服务端诊断记录握手/事件/终态用量阶段及计量数值，不记录音频、识别文本、URL 或密钥。未知协议错误仍使用通用脱敏信息。缺失可信最终用量仍保持 UNKNOWN 和原有冻结，不因错误信息细化而退款或重试。
- 先校验整个 HTTP 输入及所有命令，再拨号。`run-task` 后等 `task-started` 才发送音频/文本，输入结束后发送 `finish-task`，只认对应 task ID 的 `task-finished` 为任务成功。
- 每请求生成随机 UUID，独立会话。ASR 中间假设优先按 sentence_id（缺失时按 begin_time）替换，最终句子去重并按 begin_time 排序；最终句子冲突或终态仍有非空未完成假设明确失败。TTS 跨帧保留字节，终态 PCM 必须为完整样本，空音频不视为成功。
- EOF、Close、未知控制事件、错 task ID、无终态、格式异常、超时、超限不会变成部分成功；没有返回 200 前的错误使用现有 HTTP 错误映射。供应商错误正文不泄漏给客户端。
- `max_request_bytes` / `max_response_bytes` 约束上传和最终响应，`max_event_bytes` 约束单条 WS 消息/帧及发出的命令；`speech_bridge.max_messages` 和 `max_session_bytes` 累计约束两方向业务发送及收到的消息（接收的 Ping/Pong 也计入），自动控制回复不计入业务发送预算。
- `speech_bridge.max_audio_seconds` 同时约束 ASR 输入与 TTS PCM 输出时长；`max_text_bytes` 约束 TTS 输入。ASR 保留的文本及句子节点也有界。
- 复用全局/路由/上游/租户准入和共享内存预算，不建无界队列。解析和封装超过 `json_offload_threshold_bytes` 时进入有界 CPU job 池，取消后预算保留到真实 CPU 工作结束。预算是保守敞口，需配合最大文件/响应及并发调节 `max_buffered_body_bytes`。
- 原有 `connect_timeout_secs` / `upstream_header_timeout_secs` 限制握手，后者也限制 task-started 等待；`body_timeout_secs` 限制写入，`stream_idle_timeout_secs` 限制事件空闲，`max_stream_secs` 限制完整 WS 任务。成功/协议失败时有最多 100ms 的 best-effort WS close。
- 丢弃请求 future 或 shutdown 会取消 I/O、关闭 socket；不会遗留隐藏重试或 drain 任务。普通客户端断连能否立即取消 handler 还取决于宿主 HTTP server 的行为；**关 socket 不代表供应商已停止计算或不再收费**。未实现供应商特定取消/退款保证。
- 任务及 HTTP 输出继续持有生命周期/并发许可直到响应数据被消费或丢弃；不在 WS 收完时提前归还。

## 鉴权与计费

固定 WSS 上游，仅本机 mock 可用明文 WS；不接受 URL 中的 query、用户名/密码或 fragment，不接受客户端任意 URL。HTTP query 和 Idempotency-Key 也明确拒绝，不暗示任务具备幂等去重能力。TLS 验证开启，暂不支持自定义 CA。供应商认证只由管理员的 SecretProvider/环境引用构造；客户端 Cookie、Authorization 和其他任意头不直通。

支持 HostManaged、现有 API Key / 租户模型 allowlist、并发和非 token 速率限制，以及 **本机 `access.accounting` 按语音单位计费**。语音和普通 HTTP token 请求共用账户余额、grant、日/月金额预算及持久 WAL，不另建钱包。**Portal 中心计费、租户 token TPM 仍不支持**：当前含桥接路由的配置不能给任何租户设置 `tokens_per_minute`；账户的 token 日/月额度不会被语音秒数/字符数占用。没有配置网关扣费不代表供应商调用免费。

### 启用本机计费

完整例子见 [`speech-bridge-billing.toml`](../src/core/examples/speech-bridge-billing.toml)。价格是管理员配置的网关收费标准，示例全部为虚构值，**不是供应商报价，也不承诺与供应商账单相同**：

```toml
[[access.accounting.speech_models]]
route = "/v1/audio/transcriptions"
[access.accounting.speech_models.pricing]
model = "paraformer-realtime-v2"
unit = "seconds"
currency = "CNY"
price_version = 1
per_unit = "0.001" # 仅示例：每秒的货币金额
max_units = 300
billing_increment = 1
minimum_units = 0
```

- ASR 的单位必须为 `seconds`，TTS 为 `characters`；route、固定上游模型、币种都须匹配。启用 accounting 后每条桥接路由必须绑定价格，缺失即拒绝配置，不会回退为免费。
- `per_unit` 为最多 9 位小数的非负金额字符串，没有默认价格；允许显式零单价，但仍须取得完整用量证据。`price_version` 为非零版本号；价格不能热重载，变更需正常关闭后重启，历史记录仍按原快照重放。
- `max_units` 是单任务原始供应商用量的上限。计费单位数为 `ceil(max(实际单位, minimum_units) / billing_increment) * billing_increment`；请求前按同样规则对 `max_units` 计算全任务最坏费用并冻结，不按预估实际费用少冻结。
- 每个相同币种账户的 `grant_quanta` 都必须足够覆盖该最坏冻结额。余额、并发 grant 和日/月金额额度不足均不能发起付费任务。账户配置的 `*_quanta` 单位为 `10^-9` 货币，`charge_peta` 为 `10^-15` 货币的整数十进制字符串，实际钱包扣减向上取整到 quanta；不使用浮点数。
- ASR 输入的向上取整秒数、TTS 输入 UTF-8 字节数只用于保守准入和敞口校验，**绝不替代供应商用量结算**。TTS 的 `max_units` 小于文本字节数时可能保守拒绝；合理设置它并配合 `max_text_bytes`。
- 可只配置语音价格簿（`models = []`）；`batch_records` 必须不超过 256，其他队列/批次容量仍适用。账本目录须独占、可信、本地持久可写；这不是多实例分布式扣费或支付充值系统。`initial_quanta` 仅在新建账户时生效，改配置不是充值。

```sh
cargo run --locked -p restai --no-default-features --features protocols -- \
  --check --config src/core/examples/speech-bridge-billing.toml
export RESTAI_ACCESS_PEPPER="$(openssl rand -hex 32)"
export RESTAI_SPEECH_KEY="$(openssl rand -hex 32)"
# 另行安全配置 DASHSCOPE_API_KEY 并替换 workspace 域名，再启动服务：
cargo run --locked -p restai --no-default-features --features protocols -- \
  --config src/core/examples/speech-bridge-billing.toml
```

客户端在前述 curl 中增加 `-H "Authorization: Bearer 7.${RESTAI_SPEECH_KEY}"`。`--check` 不需要密钥、不建账本、不访问供应商；真实启动必须提供三个独立的密钥引用。

### 可信用量与异常冻结

- ASR：使用 Paraformer 最终句 `result-generated.payload.usage.duration` 的当前任务累计计费秒数。中间句、心跳不是计费终态。支持 `task-finished` 携带最终累计 duration；兼容终态 usage 为 null 的旧格式，此时要求**输入全部提交后收到的最终句累计快照，再收到匹配 task ID 的 `task-finished`**。整数秒用量的覆盖下界是 PCM 输入包含的完整秒数（最少 1 秒），而不是向上取整的准入时长；例如 26.5 秒输入可由供应商最终报告的 26 秒覆盖，整 27 秒输入仍要求至少 27 秒。准入/最大敞口继续向上取整；实际结算只使用供应商报告，绝不把下界或准入估算充当用量。缺失终态、零用量无法覆盖非空输入、明显少报或倒退仍失败关闭。
- TTS：使用 CosyVoice `task-finished.payload.usage.characters` 的任务累计字符数；`sentence-end` 快照只作审计和递增校验，不能替代终态字段。累计快照替换而非累加，同一数量重复上报不重复收费。
- 有可信最终证据：按配置价格结算实际费用并归还冻结差额。终态一经验证即保留已知费用，不因随后响应编码失败或客户端丢弃音频而撤销。
- 在发送 `run-task` 前握手失败：`Unsent`，可归还本次冻结。已尝试发送任务后发生断线、取消、超时、无终态、字段缺失/非法、用量倒退或超上限：`Unknown`，保留冻结，不伪造零用量或按音频字节数结算。
- ASR 静音、尾部无最终句或最终句只在输入提交前到达，也可能进入 `Unknown`；当前实现宁可保守冻结，也不将早期快照当作全任务账单。关闭 socket 不证明供应商免费。`Unknown` 需要运营方核对供应商账单；本实现不提供自动退款/自动补结算接口，重启不会自动解冻。
- WAL 记录不可变价格/版本、task ID、用量和结果，不记录原始音频、输入文本或密钥。崩溃后沿用既有账本保护，旧启动未核销的 grant 继续隔离，不把未落盘请求当作免费。
- 未启用语音时新增 WAL 字段省略，保留旧记录兼容；**写入语音价格簿/记录后不能直接用旧二进制打开**。部署前备份账本，不要通过删账本来“解决”冻结或降级。

此桥接不开放聊天 filters、stream override、模型 fallback、BYOK、S3 audio_routes 或同路径 Responses 双模式。现有 HTTP→HTTP 音频和原生 WS 路径保持独立。

## 源码与验证

- kernel：`protocol/operations/speech_ws.rs`，请求映射、受限 WAV、纯任务状态机；`Spec::can_bridge_speech` 与 JSON 的 `can_convert` 分离。
- runtime：`gateway/engine/speech_bridge.rs`，有界双向 I/O 与 HTTP 输出；入口在现有 HTTP operation 分派处，不要求下游 Upgrade。
- 配置：`config/speech_bridge.rs`，CLI 与 `GatewayConfig` 共用默认值和校验。
- 计费：kernel `billing/speech.rs` 负责单位/价格/累计证据；runtime `governance/access/speech.rs` 接入既有余额冻结和持久账本。

```sh
cargo test --locked -p restai-kernel --test speech_bridge --test speech_billing --test operation_conformance
cargo test --locked -p restai-gateway-runtime --no-default-features --features protocols speech_bridge -- --test-threads=1
cargo test --locked -p restai --no-default-features --features protocols --test speech_bridge
```

桥接初始验证见 [`speech-bridge-validation.json`](speech-bridge-validation.json)，增加计费后的回归见 [`speech-billing-validation.json`](speech-billing-validation.json)。扩大到 Embed 全量回归时，现有 `provider_http_failures_are_sanitized_and_never_retried` 测试失败；在临时副本中移除全部桥接接入改动仍复现相同失败，未修改这项已有错误处理/测试冲突。其余 Embed 用例通过显式跳过该已知失败另行验证，不能据此声称完整 Embed 套件全部通过。

通用用量解析允许并验证 ASR 的 input_tokens/output_tokens/total_tokens 元数据，不以它们替代已配置的秒数/字符数计费。HTTP 桥接和原生 WS 均允许部分识别结果或心跳携带累计 `usage.duration`：这些快照只校验并替换过程用量，不能成为最终证据；输入结束后的非心跳最终句或权威 `task-finished` 用量仍为结算前提。中间快照不累加、不代替终态；负数、分数、字符串、用量倒退、未知单位仍失败关闭，TTS 的终态字符要求不变。

这些测试使用本机 WS mock，覆盖协议样本、HTTP→网关→WS 双跳、鉴权头隔离、文本修正、奇数分片、终态、限额、超时、取消、shutdown 与响应生命周期。没有调用真实付费模型，不是供应商生产兼容、音质/识别率或真实账单认证。上线前需用授权账户验证目标模型、音色、实际音频及供应商账单。

官方资料核对日期：2026-10-24；页面来源与抓取字节 SHA256 见 [`speech-bridge-protocol-sources.json`](speech-bridge-protocol-sources.json)。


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
