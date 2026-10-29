# 客户端通过 BYOK 请求 OpenRouter

此例的链路是 **客户端 → restai → OpenRouter Chat Completions**。这里的 BYOK 指 restai 的请求级上游凭据：客户端提供的是 **OpenRouter API Key**，不是直接向 OpenRouter 发送 OpenAI / Anthropic 原厂 Key，也不需要在网关保存用户 Key。

- 网关配置：`src/core/examples/openrouter-byok.toml`
- Python 客户端：`src/core/examples/openrouter_byok.py`，仅使用标准库，无需 pip 安装。
- 默认构建即可运行；不需要 JavaScript 插件、本地 tokenizer 或修改默认配置。

## 1. 启动网关（终端 A）

以下命令均在仓库根目录执行。先生成一个仅供网关认证的独立 Key：

```sh
export RESTAI_GATEWAY_KEY="$(python3 -c 'import secrets; print(secrets.token_hex(32))')"
# 将同一个值通过安全渠道提供给客户端；不要发到 OpenRouter。
cargo run --locked -- --config src/core/examples/openrouter-byok.toml --check
cargo run --locked -- --config src/core/examples/openrouter-byok.toml
```

已有二进制时，可用 `restai -c /absolute/path/openrouter-byok.toml` 启动。网关进程只需要 `RESTAI_GATEWAY_KEY`，不需要设置 `OPENROUTER_API_KEY`。`--check` 不需要这两种 Key，也不会请求 OpenRouter。

配置固定上游为 `https://openrouter.ai/api/v1/chat/completions`，但不设置 `upstream_model`，所以客户端传入的完整模型 ID 原样用于上游请求；不额外增加 `openrouter/` 前缀。

## 2. 运行客户端（终端 B）

设置客户端环境变量。占位值需要替换；模型 ID 请选择你账户当前可访问的 OpenRouter 模型，不在示例中硬编码可能下架的型号。

```sh
export RESTAI_GATEWAY_KEY='<终端 A 中相同的网关 Key>'
export OPENROUTER_API_KEY='<你的 OpenRouter API Key>'
export OPENROUTER_MODEL='<OpenRouter 上的完整模型 ID>'
export RESTAI_BASE_URL='http://127.0.0.1:8080/v1'

python3 src/core/examples/openrouter_byok.py --prompt '你好，请用一句话介绍你自己。'
# 也可用 --model 覆盖 OPENROUTER_MODEL；默认最多请求 128 个输出 token。
```

`RESTAI_BASE_URL` 必须指向 **restai 网关**，不是 OpenRouter。JSON 响应完整输出到 stdout，包含 `choices` 和上游提供的 `usage`；失败返回非零退出码；HTTP 错误时在 stderr 显示状态码与有界、遮蔽凭据后的 `error.message`，不打印原始错误体或 Key、不自动重试。每次真实请求仍可能产生 OpenRouter 费用，`max_tokens` 不是完整费用上界。

## 3. 两种 Key 的传输位置

| 链路 | 请求头 | 值 |
| --- | --- | --- |
| 客户端 → restai | `Authorization` | `Bearer <RESTAI_GATEWAY_KEY>` |
| 客户端 → restai | `X-Restai-Upstream-Key` | 原始 `<OPENROUTER_API_KEY>`，不要加 `Bearer` |
| restai → OpenRouter | `Authorization` | 网关重建的 `Bearer <OPENROUTER_API_KEY>` |

网关 Key 与 `X-Restai-Upstream-Key` 不会作为同名请求头一起发给 OpenRouter；BYOK 路由没有服务端共享 Key 回退。不要把这两个 Key 配成同一个值。

等价 curl 请求（`jq` 只负责安全生成 JSON）：

```sh
jq -n --arg model "$OPENROUTER_MODEL" \
  '{model:$model,messages:[{role:"user",content:"你好"}],max_tokens:128,stream:false}' |
curl --fail-with-body --silent --show-error --noproxy '*' \
  "$RESTAI_BASE_URL/chat/completions" \
  -H "Authorization: Bearer $RESTAI_GATEWAY_KEY" \
  -H "X-Restai-Upstream-Key: $OPENROUTER_API_KEY" \
  -H 'Content-Type: application/json' \
  --data-binary @-
```

不要加 `curl -v` 或 shell `set -x`；不要将真实 Key 写进脚本、TOML、版本库或错误截图。curl 命令的展开参数也可能被同机进程看到；长期使用建议采用读取环境变量的 Python 客户端。

## 范围与限制

- 这是普通文本、非流式 JSON 示例，固定 `stream=false`。OpenRouter 的 usage 尾帧可能重复 `finish_reason`，与当前网关的严格 SSE 终止校验不兼容；不要直接改成 `stream=true` 并假定已受支持。该示例不修改协议内核。
- 不配置虚构价格。请求报告写入配置文件同目录的 `openrouter-byok-requests.jsonl`；未设置匹配的 `byok.prices` 时，`estimated_cost` / `cost_currency` 为 `null`，不表示免费。上游实际计费以账户记录为准，见 [BYOK 用量与费用边界](byok.md)。
- Python 客户端拒绝非 loopback 的明文 HTTP，禁用环境代理与重定向，避免将两种凭据发往意外目标。远程部署请使用受信任的 HTTPS 网关，保护客户端到网关之间的 TLS。
- 不做真实付费请求作为自动测试；回归验证使用本机 mock 上游。

## 官方接口参考

- OpenRouter Quickstart：`https://openrouter.ai/docs/quickstart.md`
- OpenRouter Streaming：`https://openrouter.ai/docs/api_reference/streaming.md`

Endpoint、Bearer 认证和流式边界已按上述官方文档核对；模型可用性与价格不作静态保证。
