# 官方协议契约与转换验收

复核日期：2026-10-18。这里的“充分测试”指**已声明支持的转换子集及拒绝边界**，不是声称支持供应商所有字段、所有模型或全部未来 API。官方接口的原生能力、跨协议语义映射、端点传输三者必须区分。

## 官方依据与 fixtures

`protocol-conformance-sources.json` 记录本轮实际读取的 **16 份官方文档/schema**：OpenAI Chat、Responses 创建/streaming、图片/语音/嵌入/视频；Anthropic Messages/streaming；Google GenerateContent、REST discovery、Interactions OpenAPI、Imagen/TTS；Cohere embed/rerank。每份记录 URL、读取日期、字节数、SHA-256、用途。OpenAI 旧文档地址的 403 明确列为失败来源，不算复核证据。

`src/kernel/tests/fixtures/protocols/*.json` 是对照这些资料手工缩小、改用合成模型名/ID 的独立 wire 样本，不由本项目 encoder 生成；不是厂商线上响应录制，也不是完整 vendor schema 认证。包含：

- 请求和采样/工具配置、system 指令；
- JSON 文本响应与双工具响应；
- 独立文本 SSE 和双工具 SSE（含无参工具、不同协议的累计 usage/终态）；
- 中文、emoji、引号、反斜杠、多字节 UTF-8 与 JSON 转义。

`.gitattributes` 固定协议 fixture 的 checkout 换行符为 LF，避免 Windows 的 `core.autocrlf=true` 改写已审阅的原始字节。校验仍使用文件原始字节 SHA-256，不自动归一化或改写 manifest。CI 在编译前验证 fixture，并用临时 Git 仓库模拟 CRLF checkout，防止该问题回归。

`check_protocol_fixtures.py` 验证来源引用、五协议 fixture 清单和 SHA-256。默认离线；`--source-dir` 可额外校验下载缓存。网页 hash 只标识读取到的字节，不把动态 HTML/可变 schema URL 伪称永久版本。升级 fixtures 应人工复核文档和断言后更新 manifest，不能用当前 encoder 输出自动覆盖 golden。

特别注意文档中的新边界：

- Anthropic 当前文档允许 `max_tokens=0` 用于 cache priming；本项目 canonical 跨协议生成仍拒绝 0。这是**没有等价转换语义**，不是宣称官方协议禁止 0；原生转发另论。
- Google `FunctionCall.args` 是可选对象：省略时应归一化为 `{}`，显式 null/数组/数字不应当作对象。
- Responses 的空 `logprobs`/annotations 不携带额外语义；非空内容不能悄悄丢弃。
- OpenAI 当前图片文档把 `response_format` 标为旧模型参数，并指出部分当前模型不接受它。跨协议 image shim 的格式选择不能被当作所有模型的原生参数认证。
- Google TTS 文档与默认输出格式会更新；这里只转换**响应 MIME 明确声明的 PCM16**，不猜最新模型默认值。
- 此次 Imagen HTML 只支持概览层证据，未给出 sampleCount wire 细节；字段的此前官方 SDK 复核记录仍见 `multimodal-sources.json`，本轮不冒充重新完成全部 Imagen schema 校验。

## 覆盖矩阵

聊天协议集合：`openai`、`openai-responses`、`anthropic`、`gemini`、`gemini-interactions`。方向包括原生对角线和 20 条跨协议路径。

| 层次 | 新增验证 |
| --- | --- |
| 官方格式输入 | 每协议独立 request / response / tool response / text SSE / tool SSE，Value 与 mutable SIMD response 入口一致 |
| 请求转换 | 5×5 请求、双工具调用/结果历史；limit、temperature、top_p、system、函数 schema/choice；严格断言结果的文本/对象表示 |
| JSON 响应 | 5×5×文本/双工具；内容、参数、usage、结束原因；目标 wire 的角色、object、时间戳与字段布局 |
| SSE 转换 | 5×5×文本/双工具×owned/fused；工具索引与 ID、参数关联、usage、一次 start/finish/end；不把 DONE 强加给 Gemini |
| framing | 每协议双工具 fixture 的**全部两段分割点**，分别覆盖 LF/CRLF/CR、BOM/comment；另逐字节输入；约 2.95 万个切分场景 |
| 失败状态 | 每个完整事件前缀截断、重复/终态后数据、错误事件、非法 JSON/UTF-8、Gemini data union、非对象函数参数 |
| 表达能力 | 所有 tool_choice；stop 在 Responses 上明确拒绝；各结束原因及 Anthropic/Interactions 不可等价终态；拒答只到具有 refusal 表示的协议 |
| 认证和用量 | 鉴权头名称/敏感标记/CRLF 注入；JSON/SSE usage、重复快照幂等、未知 usage 不伪造零 |
| Rust Session | 5×5×JSON/逐字节 SSE；请求 plan 不带客户端密钥；最终 billing/state 与目标协议一致 |
| 本地真实 HTTP | 25 JSON inline + 25 JSON offload + 25 text SSE + 25 tool SSE；三字节上游 chunk；URL、Gemini alt=sse、credential isolation、一次派发、任务/字节预算释放 |
| HTTP 行为边界 | 20 个跨协议路径的首文本在终态前到达；20 个截断错误流；原生 JSON/未知 SSE 字节保留；6 类请求在派发前拒绝；5 类上游 HTTP 错误脱敏且不重试 |
| 实际 WASM/JS | 25 对协议各测 JSON + 逐字节工具 SSE；调用真实 WASM ABI，**独立 JS wire reader**断言内容/工具，不用 Rust decoder 自证；另运行原有 fetch/XHR 回归 |
| operation | 所有 27 个注册 endpoint 的 27×27 转换白名单和方法；6 个图片方向的 prompt/资产字节；计数/非等价参数/URL-base64 拒绝；voice 与 PCM/WAV 字节布局；嵌入 task/向量顺序/usage |

既有 `protocols.rs`、`interactions.rs`、`multimodal.rs`、`operations.rs`、`session.rs`、`json.rs`、`metering.rs` 仍保留：包括 Responses/Interactions 的序号/身份/done/terminal 篡改、并行参数、有界状态、多模态 MIME/base64/file scope、资源路径、multipart 和计量证明；不把本次新增 72 个 Rust 测试说成全部测试。

## 本轮回归驱动修复

1. OpenAI Chat、Responses、Anthropic、Gemini 完整 JSON 响应接受非对象函数参数：增加无分配的公共响应校验，统一拒绝。Interactions 已有对象检查。
2. Gemini Part 同时携带多个 data 类型会只取其中一项：请求/响应共用 Part 解析和流式解析现要求单一 data 项。
3. Gemini 省略可选无参 `args` 会错误拒绝：JSON 和 SSE 现归一化为 `{}`，不会把显式 null 当成省略。
4. Gemini 非对象 SSE JSON (`null`/array) 被吞掉：在事件处理前拒绝。
5. Responses 完整响应拒绝官方示例中的空 `logprobs`：改由已有统一内容校验器接受空值并拒绝非空。
6. Responses text delta/done 中的非空 `logprobs` 被静默丢弃：转换明确拒绝，原生转发不受影响。

修复不增加依赖，不修改原生同协议字节透传策略，不新增每 token 的 canonical 字符串缓冲；所有修改在共享 kernel，CLI/embed/WASM/FFI 继续复用唯一实现。

## 可复现执行

在仓库根目录运行：

```sh
# 聚焦的官方格式契约 + localhost HTTP 验证
python3 -B scripts/test_protocol_conformance.py

# 全工作区、no-default、8 组 kernel feature、fmt/Clippy、release 与 Python
python3 -B scripts/test_protocol_conformance.py --full

# 加上实际 baseline / SIMD WASM（需要本地已安装 wasm32 target、wasm-bindgen、Node）
python3 -B scripts/test_protocol_conformance.py --full --wasm

# 来源完整性（默认无需网络）
python3 scripts/check_protocol_fixtures.py

# 有本轮 /tmp 缓存时额外校验来源原文 hash
python3 scripts/check_protocol_fixtures.py --source-dir /tmp

# 实际 WASM + 独立 JS reader + 原有 fetch/XHR
bash src/client_embed/scripts/build.sh
node --test src/client_embed/tests/js.test.mjs src/client_embed/tests/conformance.test.mjs
```

验收 runner 遇到首个非零命令就停止，不把未执行阶段记为通过。每轮独立写入 `target/protocol-conformance/<UTC run id>/report.json` 和每条命令日志，保留失败轮次，不覆盖历史证据。CI 已接入 fixture 校验、新 tests、8 组 kernel feature 选择与 release/基线及 SIMD WASM 执行；**配置 CI 不代表已有远端 CI 通过结果**。

## 本机实际验收结果

环境：macOS arm64，Rust 1.95.0，Node 24.3.0，wasm-bindgen 0.2.129；执行日期 2026-10-18。新增 **72 个 Rust 测试（57 个聊天契约 + 6 个 operation 契约 + 9 个 HTTP 测试）和 25 个实际 WASM 协议组合测试**；组合/分片场景在这些测试内展开，不把重复 feature/release 执行算作新增用例。

| 实际执行 | 结果 |
| --- | --- |
| 工作区 all-features / all-targets | **580 passed，4 ignored，0 failed**；ignored 为原有测量测试 |
| core no-default / all-targets | **19 passed** |
| 8 组 kernel feature 契约 | 全通过：none 2、OpenAI 33、Anthropic 24、Gemini 34、OA+Anthropic 41、OA+Gemini 55、Anthropic+Gemini 42、全部 63 |
| workspace 严格 Clippy、8 组 kernel feature 严格 Clippy | 全通过 |
| `cargo fmt --all -- --check` | 通过 |
| release kernel 九个协议/JSON/计量/Session suites | **185 passed**；含既有 allocation-counter 断言 |
| Python 既有回归 | **52 passed** |
| shared kernel/WASM 依赖边界 | 通过 |
| WASM all-features + no-default wasm target check | 通过 |
| 实际 baseline WASM + Node/fetch/XHR/独立 wire reader | **47 passed** |
| 实际 release SIMD WASM + 同一 JS 测试 | **47 passed** |
| 五协议 fixture hash + 16 份已下载官方来源 hash | 全部核对通过 |

日志与机器可读报告（仓库根目录下）：

- `target/protocol-conformance/20261018T075629.515978Z/report.json`：完整原生/feature/release/Python 验收，24 阶段全通过。
- `target/protocol-conformance/20261018T080721.304771Z/report.json`：最终 focused + baseline/SIMD WASM，9 阶段全通过；Node 计数亦记录在 JSON 中。
- `docs/protocol-conformance-validation.json`：小型持久化结果索引；target 日志是本地构建证据，不作为已提交/远端 CI 制品保证。

## 未验证/不能据此宣称

- 没有真实厂商 API key、付费模型请求或厂商线上兼容认证；模型名为 synthetic，不保证某个最新模型接受所有采样参数。
- 没有完整 vendor JSON Schema 自动验证、覆盖率百分比或“100% 分支覆盖”报告；大量 fixture/组合/切分场景不是数学完备证明。
- 本地结果仅代表实际执行的 macOS arm64 环境；不以此宣称 Linux/Windows 真机或远端 CI 已验收。
- 本轮没有覆盖所有托管工具/reasoning/signature/stateful/媒体流的跨协议等价；这些必须原生转发或失败关闭，既有能力限制见 `multimodal.md` 和 `gemini-interactions.md`。
- 没有新增跨厂商视频 job 转换、轮询、Range/WebSocket 或媒体单位账务；operation 的拒绝/透传测试不代表实现了这些能力。
- 不把正确性测试推断为吞吐、p99、RSS、长时间 soak 或全供应商未来兼容保证。
