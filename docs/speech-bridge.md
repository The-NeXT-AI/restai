# HTTP → WebSocket ASR / TTS

对外使用普通 HTTP 音频接口，内部建立一个供应商 WebSocket 连接执行一个任务；**不是客户端 Upgrade，不是实时对话模型冒充独立 ASR/TTS，也不是任意 WS 协议的通用代理**。CLI / Embed 共用同一个 runtime；WASM 客户端没有新增网络 transport。

客户端实时推流的新链路见 [原生 WS 实时 ASR/TTS](speech-websocket.md)；本文仍仅描述非流式 HTTP 桥接。

## 支持范围

| HTTP 客户端协议 | WS 上游标识 | 供应商任务 | 首版范围 |
| --- | --- | --- | --- |
| `openai-transcriptions` | `dashscope-asr-ws` | DashScope Paraformer `recognition` | 上传完整音频，聚合识别结果，返回 JSON/text |
| `openai-speech` | `dashscope-tts-ws` | DashScope CosyVoice `SpeechSynthesizer` | 一次提交文本，聚合 PCM，返回 PCM/WAV |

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
- 不支持 prompt、temperature、SRT、详细/词级时间戳及其他没有映射的参数；重复字段或未知字段明确失败。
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
- `speed` 仅允许缺省或 1，`stream` 仅允许缺省或 false；instructions、SSML、MP3/Opus、复刻任务管理、流式响应等未实现参数明确拒绝。重复 JSON 字段同样拒绝。
- `input` 必须非空，受 `max_text_bytes` 限制，单次还受供应商协议的 20000 字符上限限制。
- PCM 返回 `application/octet-stream`，WAV 返回 `audio/wav`，ASR JSON 返回 `application/json`；响应均带 `Content-Length`、`x-request-id` 和 `Cache-Control: private, no-store`。

配置网关鉴权时还须添加对应 `Authorization: Bearer ...`；它不等于供应商密钥，也不会原样转发。

## 任务、资源与失败边界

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

- ASR：使用 Paraformer 最终句 `result-generated.payload.usage.duration` 的当前任务累计计费秒数。中间句、心跳不是计费终态。支持 `task-finished` 携带最终累计 duration；兼容终态 usage 为 null 的旧格式，此时要求**输入全部提交后收到的最终句累计快照，再收到匹配 task ID 的 `task-finished`**；快照还须覆盖向上取整的输入时长，这只是交叉校验。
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

通用用量解析允许并验证 ASR 的 input_tokens/output_tokens/total_tokens 元数据，不以它们替代已配置的秒数/字符数计费。

这些测试使用本机 WS mock，覆盖协议样本、HTTP→网关→WS 双跳、鉴权头隔离、文本修正、奇数分片、终态、限额、超时、取消、shutdown 与响应生命周期。没有调用真实付费模型，不是供应商生产兼容、音质/识别率或真实账单认证。上线前需用授权账户验证目标模型、音色、实际音频及供应商账单。

官方资料核对日期：2026-10-24；页面来源与抓取字节 SHA256 见 [`speech-bridge-protocol-sources.json`](speech-bridge-protocol-sources.json)。
