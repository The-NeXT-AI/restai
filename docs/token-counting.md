# 各协议 Count Tokens 与开源模型 Tokenizer

## 接口

计数入口自动安装，无需额外 `[[routes]]`。要求 POST、JSON 请求体；复用已配置的模型、推理路由权限和网关认证。所需协议必须已编译并安装。

| 客户端格式 | 网关入口 | 响应 |
| --- | --- | --- |
| OpenAI Chat Completions | `/v1/chat/completions/count_tokens` | `{"object":"chat.completion.input_tokens","input_tokens":N}` |
| OpenAI Responses | `/v1/responses/input_tokens` | `{"object":"response.input_tokens","input_tokens":N}` |
| Anthropic Messages | `/v1/messages/count_tokens` | `{"input_tokens":N}` |
| Gemini GenerateContent | `/v1beta/models/<公开模型名>:countTokens`，也接受 `/v1/models/...` | `{"totalTokens":N}` |
| Gemini Interactions | `/v1beta/interactions/count_tokens`，也接受 `/v1/interactions/...`、`/interactions/...` | `{"input_tokens":N}` |

Chat Completions 和 Interactions 的上述路径是**网关扩展**，不是宣称供应商存在同名端点。Anthropic、Gemini、Responses 沿用官方计数格式。公开模型名中 `/` 可在 Gemini URL 直接使用，或编码为 `%2F`。

优先使用对应推理入口；没有该入口时，允许从其他已配置聊天入口中查找显式公开模型。例如只有 OpenAI 入口，也能用 Anthropic / Gemini 的计数格式查询同一已授权模型。所有权限仍绑定实际推理路由，不要求额外开放计数路径。

```sh
curl http://127.0.0.1:8080/v1/chat/completions/count_tokens \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer <gateway-key>' \
  -d '{"model":"provider/modela","messages":[{"role":"user","content":"hello world"}]}'
```

响应头 `X-Restai-Token-Count-Source` 为 `local-tokenizer` 或 `upstream`；响应还带 `Cache-Control: no-store`、`x-request-id`。本地计数不自动转为余额扣款、推理 RPM/TPM 消费或资金安全上界。

## 上游官方计数

没有本地 tokenizer 绑定时，按实际 deployment 协议选择：

- Anthropic：`.../messages` → `.../messages/count_tokens`。
- OpenAI Chat：`.../chat/completions` → `.../responses/input_tokens`，通过既有协议编码器转换输入。
- OpenAI Responses：`.../responses` → `.../responses/input_tokens`。
- Gemini：`.../<model>:generateContent` / `:streamGenerateContent` → `.../<model>:countTokens`，发送 `generateContentRequest`，移除 SSE `alt` 参数。
- Interactions 上游没有在本实现中假定存在官方计数端点；可配置本地 tokenizer，或使用已有跨协议路由指向有官方计数能力的上游。

同协议原生输入保留供应商扩展；跨协议计数只使用现有的无状态文本/客户端函数工具等安全转换能力。原生供应商图片、文档等输入由其官方 count API 处理，本地 tokenizer 不猜测媒体开销。

非标准部署路径可配置显式计数 URL，key 是授权/计价模型身份：

```toml
[token_counting.upstream_urls]
"provider/modela" = "https://provider.example/custom/input_tokens"
```

URL 必须与该模型推理 endpoint **同 origin**；仅覆盖 URL，body/认证/响应契约仍由已有上游协议决定，不是任意 `/tokenize` 协议适配器。不会重定向、转发客户端 Cookie、自动重放或改用生成接口模拟计数。

同一个公开别名有多个候选时，按配置顺序选第一个有权限且有计数后端的候选；不推进加权轮转、不消费模型配额。后续推理可能选中其他候选，不能把本次计数当作所有部署相同的承诺。上游 4xx/5xx 与 Retry-After 保留，错误体脱敏，缺失/负数/浮点/string 计数拒绝。

第三方计数 API 的计费、限制和误差由供应商决定；网关不承诺其免费或与最终账单完全一致。

## 加载开源模型 tokenizer

使用 Hugging Face Rust `tokenizers` 加载本地 `tokenizer.json`；支持该库的 BPE、WordPiece、Unigram、WordLevel 等格式及 normalizer / pre-tokenizer / added tokens。不下载模型权重，不执行模型仓库 Python / `trust_remote_code`，请求路径也不读取或下载 tokenizer。

```toml
[[providers]]
name = "local"
upstream_protocol = "openai"
upstream_url = "http://127.0.0.1:8000/v1/chat/completions"

[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
models = ["local/Qwen/Qwen-model"]

[[token_counting.tokenizers]]
id = "qwen-local"
models = ["local/Qwen/Qwen-model"]
path = "/srv/models/qwen/tokenizer.json"
# 默认读取同目录 tokenizer_config.json；可显式指定。
tokenizer_config = "/srv/models/qwen/tokenizer_config.json"
# 可选：覆盖 metadata 中的 chat_template，或使用同目录 chat_template.jinja。
# chat_template = "/srv/models/qwen/chat_template.jinja"
add_generation_prompt = true
template_kwargs = { enable_thinking = false }
```

模型名是部署占位示例，不代表本仓库附带其 tokenizer 或保证任意模板兼容。`models` 使用路由的 `metering_model`；简写模式默认就是完整公开 ID。旧固定上游默认使用实际上游模型名绑定。

- 聊天计数必须有模型实际使用的 chat template，不能只把用户文本拼起来计数。支持 metadata 的字符串模板、命名模板列表/字典（`default` / `tool_use`），以及外部 Jinja 文件。
- 加载 `tokenizer_config.json` 中的特殊 token 和兼容 ID 的 `added_tokens_decoder`。ID 冲突拒绝，避免静默使用错误词表。
- 模板使用 MiniJinja、Python 常用方法兼容和 Transformers 风格 `tojson`（默认 Unicode、JSON 空格、无 HTML 转义）；额外变量通过 `template_kwargs` 显式传入。未知函数、不可支持的模板参数、模板抛错/输出超限均失败，不退回估算。
- 关闭 tokenizer 文件里的 padding/truncation 和 BPE dropout，避免计数被补齐、截断或随机化；关闭内部词片缓存，避免长期保留用户 prompt 片段。模板渲染后 `encode(..., add_special_tokens=false)`，由模板负责 BOS/EOS，避免双重添加。
- `add_generation_prompt`、思考开关、工具序列化及文件必须与实际推理服务一致。结果是**所加载 tokenizer 与模板下的 prompt token 数**，不是对任意远端隐藏提示词/账单的证明。
- 本地只支持无状态文本和客户端函数工具；图片/音频/视频、refusal、provider tools、服务端历史等不计成零，也不以字节数除常数估算。
- 原生 `.model` SentencePiece、单独 vocab/merges 文件、需要 Python 自定义 tokenizer 的仓库不直接加载；需提供兼容 `tokenizer.json` 及模板。没有这些文件时应使用上游计数 API。

可运行的**合成 tiny tokenizer 演示**：`src/core/examples/count-tokens.toml`，无需真实 API Key 或推理服务：

```sh
cargo run --locked --features local-tokenizers -- -c src/core/examples/count-tokens.toml --check
cargo run --locked --features local-tokenizers -- -c src/core/examples/count-tokens.toml
curl http://127.0.0.1:8080/v1/chat/completions/count_tokens \
  -H 'Content-Type: application/json' \
  -d '{"model":"local/tiny","messages":[{"role":"user","content":"hello world"}]}'
```

演示返回 4（role + 两个内容 token + generation role）；tiny 词表仅用于验证加载机制，不适用于真实模型计数。

## 容量、鉴权、重载和嵌入

`[token_counting]` 可配置 `max_file_bytes`（默认单 tokenizer 128 MiB）、`max_total_file_bytes`（每快照文件总量 512 MiB）、`max_render_bytes`（单 prompt 输出 8 MiB）。metadata / template 单文件额外限 1 MiB，最多 64 个 tokenizer。文件必须来自可信管理员；只加载普通文件。

- 请求体、读取阶段、执行阶段和响应受既有并发、超时与共享编码字节预算限制。JSON 转换/本地 tokenizer 在受 `max_json_jobs` 约束的 blocking job 中运行；取消后任务仍持有相应资源直到完成，不伪装成可强杀的 tokenizer 沙箱。
- 模板有 fuel、递归深度及输出上限；文件字节限不是解析后总 RSS 硬隔离。原生 tokenizer 库运行时不宣称有指令级抢占或硬时限。
- 复用网关单 Key、access、Portal 认证；按实际计价身份与推理 route allowlist 再授权。Portal 不申请推理 grant。本地 access 边缘限流仍生效；并发/全局 CPU 容量与推理共享。
- BYOK 上游计数只使用该路由显式请求凭据，按目标协议重新构造认证头；网关 Key 与上游 Key 分离。纯本地计数不把用户 Key 发往任何上游。
- 共享 access / Portal 下拒绝未证明归属的历史、缓存、文件引用，包含 Gemini `generateContentRequest` 包装内的引用；HostManaged 宿主必须自己授权其用户资源。
- 带请求 hooks / Server Tools 注入的路由暂拒绝计数，不能冒充已经执行过同样的提示词改写。
- `--check` 离线加载并解析文件，不要求上游密钥、不调用供应商。路径相对配置文件目录；Embed 必须提供绝对路径或显式绝对 `base_dir`。
- 显式 reload 会重新读取 artifact 内容。相同内容共享不可变 tokenizer；同一路径内容改变会准备新快照。失败候选不发布，旧请求/旧模型计数仍使用旧快照，不自动监视文件变化。
- CLI 与 Embed 默认均不启用 `local-tokenizers`，仅保留上游计数；需要本地计数时显式添加 Cargo feature `local-tokenizers`。未启用时配置本地 tokenizer 会明确报错。WASM/kernel/client 不依赖原生 tokenizer 或模板引擎。

官方契约核对来源（2026-10-20）：Anthropic Messages Count Tokens 文档、Google Gemini API Tokens 文档、OpenAI 官方 API Reference 的 Responses Input Tokens 及官方 Python SDK `responses/input_tokens.py`；实现的网关扩展路径与原生端点已在表格中区分。
