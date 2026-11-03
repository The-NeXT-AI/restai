# 原生 WebSocket 实时 ASR / TTS

此链路为 **客户端 WS → 网关 → 供应商任务 WS**，不缓存完整音频或整段识别文本，也不通过 SSE 模拟双向通信。CLI / Embed 共用实现。原有 [HTTP → WS 文件桥接](speech-bridge.md) 保留且互不混淆。

## 协议与配置

复用现有 `dashscope-asr-ws` / `dashscope-tts-ws`，**不增加 Qwen Message 专用后端，不根据模型名选择代码路径**。同一协议标识用作 `client_protocol` 与 `upstream_protocol` 时为原生 WS 路由；用 `openai-transcriptions` / `openai-speech` 作为客户端时仍为 HTTP 文件/文本桥接。

完整配置：[speech-websocket.toml](../src/core/examples/speech-websocket.toml)；本机持久计费：[speech-websocket-billing.toml](../src/core/examples/speech-websocket-billing.toml)。

```toml
[[routes]]
path = "/v1/audio/transcriptions/ws"
client_protocol = "dashscope-asr-ws"
upstream_protocol = "dashscope-asr-ws"
upstream_url = "wss://your-workspace-id.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference"
upstream_model = "qwen-audio-3.1-asr-flash-message"
api_key_env = "DASHSCOPE_API_KEY"

[[routes]]
path = "/v1/audio/speech/ws"
client_protocol = "dashscope-tts-ws"
upstream_protocol = "dashscope-tts-ws"
upstream_url = "wss://your-workspace-id.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference"
upstream_model = "cosyvoice-v3-flash"
api_key_env = "DASHSCOPE_API_KEY"
```

模型和 workspace 必须换成账户授权值。示例不是模型可用性、价格或供应商生产兼容认证。网关只校验通用协议范围；模型特定采样率、语言、音色、热词权限仍由管理员核对。例如 Qwen Message 使用 16000Hz。

```sh
cargo run --locked -p restai --no-default-features --features protocols -- \
  --check --config src/core/examples/speech-websocket.toml
# 安全配置 DASHSCOPE_API_KEY，并替换配置中的 workspace 后再启动：
cargo run --locked -p restai --no-default-features --features protocols -- \
  --config src/core/examples/speech-websocket.toml
```

`--check` 不拨号、不读取供应商 key、不创建账本。非 loopback 监听仍需既有网关鉴权或显式可信宿主边界。

## ASR：边发送音频，边接收识别事件

通过 HTTP/1.1 GET Upgrade 连接 `/v1/audio/transcriptions/ws`，发送文本 JSON：

```json
{
  "header": {
    "action": "run-task",
    "task_id": "e6d57c2a-7b05-4f02-9150-001122334455",
    "streaming": "duplex"
  },
  "payload": {
    "task_group": "audio",
    "task": "asr",
    "function": "recognition",
    "parameters": {
      "format": "pcm",
      "sample_rate": 16000,
      "intermediate_result_enabled": true
    },
    "input": {}
  }
}
```

- `task_id` 必须为 UUID。网关始终注入路由固定 `upstream_model`；客户端传入的 model 不能改变实际模型或鉴权范围。
- 收到原生 `task-started` 后再发送 **binary frame 单声道 PCM16LE**。不发送 WAV 头，不发 base64 JSON；允许单个样本跨帧，但结束时必须样本对齐。支持通用 8/16/24/48kHz 范围，具体模型可进一步限制。
- 并发接收 `result-generated`，无需等待音频上传结束。`sentence_id`、时间戳、热词结果及 token 元数据保持原生事件，不伪造统一转写增量。中间文本可能修订，应按 `sentence_id` 更新展示，而不是直接追加。
- ASR `run-task.input.context` 和 `continue-task.input.context` 可用于上下文；其内容及 parameters 有单事件/整会话限制，供应商负责进一步语义校验。
- 所有音频发送完后发送 `finish-task`，继续接收结果，直到匹配 task ID 的 `task-finished`。

```json
{
  "header": {
    "action": "finish-task",
    "task_id": "e6d57c2a-7b05-4f02-9150-001122334455",
    "streaming": "duplex"
  },
  "payload": {"input": {}}
}
```

## TTS：分段发文本，实时收 PCM

连接 `/v1/audio/speech/ws`，`run-task` 的 payload 使用：

```json
{
  "task_group": "audio",
  "task": "tts",
  "function": "SpeechSynthesizer",
  "parameters": {
    "format": "pcm",
    "sample_rate": 24000,
    "voice": "longanyang"
  },
  "input": {}
}
```

header 与 ASR 相同。收到 `task-started` 后可多次发送：

```json
{
  "header": {
    "action": "continue-task",
    "task_id": "e6d57c2a-7b05-4f02-9150-001122334455",
    "streaming": "duplex"
  },
  "payload": {"input": {"text": "第一段文本。"}}
}
```

同时接收二进制 PCM 音频和原生 `result-generated` 事件。网关不等待后续文本，也不聚合成完整 WAV。音频接收端须跨帧保留半个样本；最终音频必须非空且为完整 PCM16 样本。文本结束后发同样的 `finish-task`，等待 `task-finished`。

只支持显式 PCM、真实供应商音色和 PlainText；`text_type=PlainText` / `enable_ssml=false` 由网关固定。通用 TTS 采样率为 8/16/22.05/24/44.1/48kHz，模型必须实际支持。MP3、Opus、SSML、客户端二进制 TTS 输入不在本链路范围。

## 可运行客户端

[客户端示例](../src/core/examples/speech_websocket.py) 需要 Python 3.11+ 与 `websockets>=14,<16`；stdin 流式读取使用 POSIX pipe/terminal，可在服务断开时取消，不遗留阻塞读取线程。安装依赖后：

```sh
python3 -m pip install 'websockets>=14,<16'
# WAV 必须是单声道 PCM16；示例剥离 WAV 头后按采样数限速推送。
python3 src/core/examples/speech_websocket.py asr --file speech.wav
# 文本分段来自 stdin；终端输入多行后 EOF 结束，音频边生成边写入 PCM。
printf '你好。\n这是第二段。\n' | \
  python3 src/core/examples/speech_websocket.py tts --voice longanyang --output speech.pcm
```

启用网关鉴权时，设置 `RESTAI_GATEWAY_KEY` 为**客户端网关 key**（计费示例形如 `7.<secret>`），不把供应商 key 放到客户端。麦克风集成将同格式 PCM 片段替换文件读入即可，网关无需整文件。

## 任务、鉴权与资源边界

- 每连接一个任务；`task-finished` 后网关正常关闭。没有多任务复用、自动重连/重发、任务恢复或跨厂商语音协议转换。必须等待 task-started；提前发送业务输入明确失败，不建无界暂存队列。
- 复用既有网关 Bearer、租户模型 allowlist 和非 token 速率限制。上游 key 仅由 SecretProvider 注入握手；客户端 Authorization、Cookie、任意 headers 不转发。
- 固定 WSS，上游 query/URL 凭据/fragment 拒绝，明文 WS 仅用于 loopback mock。客户端 query、Idempotency-Key、凭据子协议均拒绝。TLS 校验开启；自定义 CA、BYOK、Portal、filters、fallback 暂不支持。
- 浏览器 Origin 默认拒绝；`websocket.allowed_origins` 仅精确允许。原生浏览器不能随意设置 Authorization，应由已认证宿主处理，不新增长期 key 的 URL/子协议绕过。
- `max_event_bytes` 同时限制收发帧、完整消息和改写后的 run-task。两跳业务接收/发送分别计入消息数和字节数；控制帧接收也计数，但不刷新业务空闲计时。
- 整会话使用 `speech_bridge` 与 `websocket` 流量限额的较小值。`max_audio_seconds` 限制 ASR 输入/TTS 输出；`max_text_bytes` 限制累计 TTS UTF-8 输入；`max_response_bytes` 限制累计 TTS PCM 输出。超限不返回伪造的成功终态。
- `upstream_header_timeout_secs` 限制首条 run-task 与 task-started 等待，Ping 不能续期；已有空闲/总时长/读写超时继续生效。没有整段音频队列，写入背压、全局/路由/上游/租户容量和共享内存预算均有界。
- 升级后继续持有实例、旧配置、连接及容量许可；断连/shutdown 取消 I/O。Embed 宿主需支持 Upgrade，裸 Hyper 必须 `.with_upgrades()`。关闭 socket 不保证供应商停止计算或不再收费。
- JSON 的嵌套/重复字段、错 task ID、乱序控制、供应商失败和缺终态会关闭连接，供应商原始错误正文不会透传。已发给客户端的音频/中间文本无法撤回，客户端必须等真实 task-finished 才标记任务成功。

## 计费与兼容用量

原生链路沿用 `access.accounting.speech_models`：ASR 按供应商 `duration` 秒数、TTS 按 `characters` 字符数，以管理员的明确零售价格结算。**这不是 Qwen 供应商 token 定价的实现，也不保证与供应商账单相同。** `input_tokens` / `output_tokens` / `total_tokens` 作为协议元数据验证总和和单调性并原样转发，不转换成秒数，不混入 token 余额/TPM。

有效 run-task 派发前冻结完整任务最坏费用。ASR 输入结束后提升音频时长交叉校验下界，但不重新冻结或少冻结。TTS 按输入字节作保守上限校验，真实扣费仍只使用供应商字符数。无法覆盖预留上界的请求不会发送。

ASR 接受 task-finished 的权威最终累计 duration，也兼容 Paraformer 的终态 usage=null + 输入提交后的最终句快照。中间快照不冒充最终账单。TTS 必须有 task-finished.usage.characters。缺失证据、断线/取消/超限仍是 Unknown，保留冻结；已验证最终证据后下游异常不撤销已知费用。静音/供应商 duration 小于输入覆盖范围可能保守进入 Unknown，仍需运营核账。

HTTP 桥接同步获得 token 元数据、终态 ASR usage 与 sentence_id 修订兼容；它仍是非流式 HTTP。持久账本结构/价格单位保持不变，原有 WAL 保护和备份要求继续适用。

## 验证与官方协议

```sh
cargo test --locked -p restai-kernel --test speech_streaming --test speech_bridge --test speech_billing
cargo test --locked -p restai-gateway-runtime --no-default-features --features protocols speech_ -- --test-threads=1
cargo test --locked -p restai --no-default-features --features protocols --test speech_bridge --test websocket
```

本次执行记录见 [speech-websocket-validation.json](speech-websocket-validation.json)。

测试只使用本机 WS mock，不调用付费模型；没有承诺真实识别率、音质、生产时延或供应商账单认证。官方依据：

- [Qwen ASR Message 客户端事件](https://docs.bailian.console.aliyun.com/zh/model-studio/qwen-asr-message-client-events)
- [Qwen ASR Message 服务端事件](https://docs.bailian.console.aliyun.com/zh/model-studio/qwen-asr-message-server-events)
- [CosyVoice 客户端事件](https://help.aliyun.com/zh/model-studio/cosyvoice-client-events)
- [CosyVoice 服务端事件](https://help.aliyun.com/zh/model-studio/cosyvoice-server-events)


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
