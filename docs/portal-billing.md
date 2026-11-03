# Portal 在线认证与预付费集成

实现日期：2026-10-19。外部系统为同级 `restai-portal`。本文描述实际实现，不把 Kafka/Redis/ClickHouse 设计算作已实现。

## 真实流程

用户在 Portal 登录、创建账户并充值、创建 API Key；客户端默认发送 `Authorization: Bearer rk_<id>.<256-bit-secret>`。凭据呈现遵循入口协议方言：Gemini 入口同样接受原生 `x-goog-api-key` 头、Anthropic 入口接受 `x-api-key`（显式 Authorization 优先，重复/歧义头失败关闭）。网关按需向 Portal 验证 Key，取得最小账户/模型/路由映射。不加载用户目录或全量 Key，不接收客户端指定的计费账户。

Portal 的 `GATEWAY_SERVICE_TOKEN` 与网关 `RESTAI_PORTAL_TOKEN` 必须一致，且独立于浏览器管理凭据、旧用量导入凭据、Key pepper。`GATEWAY_KEY_PEPPER` 只在 Portal，用于 Key verifier；网关不会得到它。原始 Key 只在创建响应显示一次和当前请求中使用，不进入缓存、WAL、日志或 outbox。HTTP 仅允许 loopback；远端部署必须 HTTPS，并在网络层限制服务接口。

## 配置与本地跑通

1. 在 Portal 按其 README 配置数据库并应用新增迁移；独立生成 `GATEWAY_SERVICE_TOKEN`、`GATEWAY_KEY_PEPPER`（各至少 32 字节），启动 Portal。
2. `/billing`：系统管理员创建账户、发布 `mock-model` 的 USD 价目表（例如 input=1、output=2、max input=64、max output=64，仅作 mock 示例），按资金凭证充值。本人或有权管理组织账户的人员创建 Key，允许 `/v1/chat/completions`、`mock-model`。
3. 网关配置使用 `src/core/examples/portal.toml`，设置 `RESTAI_PORTAL_TOKEN` 为同一服务凭据。

```sh
cargo run --locked --example mock_upstream
# another terminal, after injecting RESTAI_PORTAL_TOKEN securely
cargo run --locked -- --config src/core/examples/portal.toml
# KEY is the one-time value from Portal, never put it in a query string.
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"model":"alias","messages":[{"role":"user","content":"hello"}],"max_tokens":8,"stream":true}'
```

`--check` 不需要服务凭据、不访问 Portal、不创建 WAL。embed 使用相同 `GatewayConfig.portal`（`Arc<PortalConfig>`），WAL 必须是绝对路径。portal/local access/legacy gateway key 三种认证模式互斥。

## 凭据、价格、权限

- 分片有界 L1 缓存，以完整 Key 的进程随机 HMAC 摘要索引；条数和估算字节数双预算；过期、失效或按需淘汰。
- 冷 miss 有并发上限、相同 hash lane 合并与等待超时；无效 Key 有 500ms 有界负缓存。缓存总有效期不超过 Portal 返回时效和本地配置。
- Portal 变更流按游标读取并失效缓存；查询与失效使用 epoch 检查。用户停用在缓存有效期内生效；不能承诺网络分区下即时撤销。已发送请求不因普通撤销自动抹掉费用。
- 路由和实际 `metering_model` 必须授权；价格是不可变版本，grant 固定快照。发布新价格不追溯改价，已存在的有效 grant 继续使用旧报价直到退役。resolve 绑定中空的 `routes` 数组表示不限制路由（放行全部入口路径）；`models` 数组仍为显式 allowlist——“不限制模型”由 Portal 在 resolve 时展开为全量价格快照（含 BYOK 条目，上限 256，超出失败关闭）。静态 `access` 配置的 Key allowlist 不受影响，仍要求非空。
- JSON/SSE/MCP 复用唯一 kernel 计量。计量先于可变插件输出；客户端隐藏 usage 不关闭服务端计量。MCP profile 在 portal 模式同样需要显式 tenant/key allowlist，租户 ID 可从受保护 resolve 接口取得。

## 预授权额度

Portal 从同一个充值账户原子冻结金额/Token 预算，发放绑定 account/key/node/boot 的 grant。节点内用短临界区预留每次请求的可证明费用上界，不逐 token 或逐请求访问数据库。完成事件在 Portal 持久确认后才归还本地未使用差额。

grant 请求携带最低单请求金额/Token；余额或限额无法覆盖时先拒绝，不反复冻结小于单请求的无用额度。配置的最大 grant 必须覆盖已验证请求上界。grant 的总金额、Token、未知用量均满足中心守恒约束。多个 Key 和节点不复制账户余额。

当前严格支持矩阵沿用 kernel 文本/客户端函数工具 metering；不能证明费用上界的模态、资源、provider tool 扩展失败关闭。此模式不提供“任意模型都能精确止损”的承诺。

## 可靠交付和恢复边界

有界完成槽覆盖 active、queued、持久化和等待服务确认。后台批量 fsync WAL、按 grant 合并最多 256 条上报，Portal 用一个集合式 SQL 追加三类不可变记录，并在同事务更新账户/grant、写审计/outbox。ACK 丢失使用原 event ID 重投，不重复扣款。

- 默认为 fast escrow：不在上游发送前写逐请求 intent，也不在响应终结前等待 durable ACK。因此进程强杀可能丢失尚未落 WAL 的明细；旧 grant 未证实部分继续冻结，不重新发放。
- WAL 独占 `.portal.lock`，只允许可信目录；服务启动绑定 node_id 并校验 endpoint。完整行缺换行、损坏 JSON、生产者不匹配、容量不足均失败关闭，不裁坏尾部。
- `.portal.lock` 或 CLI control 文件残留时，必须确认旧进程退出后才能移除标记，不能删除 WAL 充当恢复。
- 仅 durable ACK 后删除对应记录；日志按未确认集合原子压缩。不能把普通 tracing/ReportQueue 当成资金日志。
- 停机先封闭准入，再 drain、结算并归还已证实空闲额度。过期本身只停止新消费，绝不自动退款。
- 重启生成新 boot，不恢复旧 grant 的本地可用余额。旧 WAL 可以补报；其余资金必须在 Portal 凭真实证据裁决/核销。管理员必须确认旧节点已停，并核对供应商与未决请求；接口无法替代这些证据。
- 可启用 `portal.durable_request = true`：每次实际上游调用（包括 MCP 每轮）先持久化 UNKNOWN 回退意图并等待本机 `fsync`，才允许发送；完整 JSON、SSE 成功终结帧或 MCP 每轮完成均等待终态 `fsync`。默认仍为 fast escrow。
- 只有意图而无终态的请求重启后补报 UNKNOWN；终态覆盖同 event 的意图，远端 ACK 丢失重投原终态。运行中的意图不会提前上报 UNKNOWN，压缩同时保留在途意图和待确认终态。
- 成功输出等待的是本机 WAL 确认，不是 Portal 在线确认；网络上报与本地 WAL 写线程分离，上报重试有界退避；Portal 暂停时在有界容量内仍可完成，持久化超时/失败则不输出成功终结。流式已发出的中间内容不能撤回。
- 本地磁盘整体丢失、上游 exactly-once、跨机复制 WAL、自动支付通道均不在保证内。崩溃在“意图持久化—实际上游发送”之间也保守视为 UNKNOWN，不能推定 UNSENT。
- Portal 已有独立供应商对账任务，使用可配置的审计拉取协议。必须由供应商或受信审计连接器提供完整逐请求证据；没有指定供应商的私有账单 API 适配器，不把汇总账单冒充逐请求证明。

## 容量、状态和故障

缓存、grant 状态分别有条数/估算字节预算，冷查询有并发/超时，完成槽和 WAL 有硬上限。`max_journal_bytes` 至少覆盖 `max_pending * 2048 + 65536`（durable 模式为 `max_pending * 4096 + 65536`）；这不是总 RSS 证明。大额模型上界、长流、未知消费和待 ACK 记录会占资金，额度过小会保守拒绝。

`/readyz` 和原 accounting metrics 包含 portal writer 状态；满载/契约失败停止新付费准入。401=凭据错误；403=权限；402=确认余额不足；429=Token/预算；503=冷路径、服务、容量或暂时 grant 不可用。永久结算契约错误保留 WAL 并失败关闭，不能静默跳过。

## 复现

```sh
cargo test --offline --locked --workspace --all-features
cargo clippy --offline --locked --workspace --all-features --all-targets -- -D warnings
python3 -B scripts/check_shared_boundaries.py
# in sibling Portal, explicit isolated *_test PostgreSQL only
pnpm check
pnpm test:integration
pnpm test:e2e
# 3 rounds, actual HTTP + fsynced PostgreSQL; optional release Rust binary
BILLING_BENCHMARK=1 pnpm --filter @restai/api exec node --test dist/tests/gateway-billing.integration.js
```

Portal 集成测试自动创建/删除独立数据库，并启动真实 Rust 网关和本地 mock 上游；包括 ACK 丢失、SIGKILL、WAL 重放、旧 boot 隔离、管理员证据核销、原子审计回滚。性能成绩及主机口径见 Portal `docs/benchmarks/live-billing-2026-10-19.json`，不可当作跨机生产容量。

## 供应商关联

在 `[portal.supplier_routes]` 中以**实际配置的完整 upstream_url**为键绑定 Portal 对账源 ID。例如：

```toml
[portal]
# other required settings omitted here
durable_request = true
[portal.supplier_routes]
"https://supplier.example/v1/messages" = "supplier-a"
```

路由/动态 deployment 的最终 URL 必须逐项配置，未绑定则不会参与自动财务裁决。该映射不接受客户端输入。网关向每次上游调用写入自生成 `X-Client-Request-Id: <boot>:<sequence>`，从上游可信响应读取 `x-request-id` / `request-id`（有界可打印 ASCII），并在结算中附带 supplier ID、实际请求模型和供应商请求 ID。意图已包含客户端关联 ID，即使崩溃早于响应头也能对账。

供应商必须在审计源保留客户端关联 ID；若其不记录该头，需要在受信上游代理落审计，不能靠时间/Token 相似度猜配。Portal 的完整协议和启用方式见同级 `restai-portal/docs/gateway-billing.md`。

新增验证：本地 WAL 意图恢复与压缩、JSON/转换 SSE/同协议 SSE、MCP 每轮持久确认、在途 SIGKILL（响应头前/后）、UNKNOWN 自动证据结算、重复凭证、游标冲突与审计回滚。历史吞吐数据不代表开启逐请求双重 fsync 后的吞吐。

## 可选存储插件与大数据模式

Portal 已提供 PG 默认优化路径及 ClickHouse、Kafka、Redis、S3 兼容对象存储插件，具体配置/边界见同级 `restai-portal/docs/billing-storage.md`；本文件开头旧验证记录不包含本次存储验证。

新网关在 grant 请求声明 `event_id_format = "grant-v1"`，请求关联头和 WAL 终态/回退意图的事件 ID 都绑定 `boot:grantUUID:sequence`。Portal 校验真实授权 ID，避免关闭授权、回收活动幂等回执后把旧请求重新提交到另一授权。先升级 Portal，后升级网关，再启用 compact。旧 WAL 仍按保存的原始 delivery 重放，不转换事件 ID、不删除未确认数据。PG/外部存储的选择不改变网关 kernel 计价、资金守恒和 durable_request 语义。

## 多模态计费（2026-10-26 更新）

Portal 价目表与 settle 协议已扩展多模态：`governance/portal` 的模型快照解析 `kind`/`unit`/`cache_writes`（TTL 档）/`context_tiers`/`media_tiers`/`max_units`，`max_input_tokens`/`max_output_tokens` 与四个 Token 费率变为可空；settle 记录新增 `units`/`tier`/`cache_writes`。kernel `Pricing` 与 Portal TS 引擎逐位一致（整单上下文档、TTL 写入 fail-closed、媒体 `units × 档内单价`）。带 `volume_tiers` 的价目网关按无折扣上界声明 `charge_peta`，Portal 按月累计权威折价。同步 HTTP 请求路径对媒体模型显式拒绝（`media_requests_require_task_billing`）。

## 视频计费边界（2026-10-21，2026-10-26 更新）

[视频生成本机计费](video-billing.md) 通过 `access.accounting.video_models` 使用本机唯一账户账本。Portal 现已接受媒体价目（按秒/张/字符）与 `units`/`tier` 用量结算，但**视频任务引擎从本机账本切换到 Portal 在线授权/结算尚未完成**：任务型跨请求授权（提交→轮询→完成落 FINAL）与 `SpeechModelConfig`/`VideoPricing` 到 Portal 档位的桥接是剩余工作。完成前 `portal` 模式仍拒绝付费视频，不得把本机视频 journal 交给旧 Token ingestion，也不要同时开本机和 Portal 钱包造成重复授信。

## 供应商目录下发（providers / models / BYOK）

Portal 在 resolve/grants/settle/returns/changes 之外提供 `GET /api/billing/gateway/catalog`（同一 service token）。网关侧在 TOML 入口路由上标记 `portal_models = true` 即接收下发：

- 启动时与每次 `changes` 轮询收到 `CATALOG_CHANGED` 后，网关拉取目录、校验（provider 编码/URL/密钥字符集/模型 ID 组合、容量上限），并以 reload 语义原子换代（在途请求保留旧快照；目录版本为内容哈希，未变不换代；校验或换代失败保留旧代）。
- 目录按 `(provider, model)` 展开为稳定 id `portal.<模型公开 ID 的 SHA-256>` 的 deployment，避免同一 provider 的后续模型误用第一个模型；目录重排不改变 ID。各模型保留独立上游模型、URL 与 metering 身份，同 provider 的模型仍共享一个并发 quota（256）。deployment ID 从旧 `portal.<code>` 迁移后，显式固定通道配置需同步调整。供应商凭据保持共享（`api_key` 是门户保存的静态上游密钥本体，随目录下发后驻留在网关内存的 `portal_secrets` 快照中，按合成引用解析，不落盘、不进进程环境、不入日志；`byok = true` 的 provider 无静态密钥）；每个目录模型在每个 `portal_models` 入口生成一条模型路由，公开 ID 为 `<code>/<上游模型>`。模型可携带可选的 `client_protocols` 白名单（`openai` / `openai-responses` / `anthropic`，不得重复）：声明后只挂载到 client protocol 命中的本地入口，客户端与上游协议不一致时由网关在线格式之间自动转换（例如 `/v1/responses` 客户端调用 `openai` chat completions 上游）；未声明（旧门户）保持挂载到全部本地入口。入口路径本身仍由节点 TOML 声明，目录不能凭空创建入口。
- 目录为空或尚未同步时，`portal_models` 入口整体移除（fail-closed 404），不会拨号占位上游；TOML reload 会重新套用最近一次目录快照。
- resolve 的模型条目新增 `byok` 标志：BYOK 模型无价格快照；网关对其跳过 grant/settle，调用方经 `[byok] header`（Portal 并存时必须 `x-restai-upstream-key`）自带上游 Key，费用仅在观测报告估算（`[byok.prices]` 本地价目表）。

## 路由策略下发（2026-10-28）

目录模型的可选 `routing` 下发调度策略、有序上游列表、通道权重/并发/熔断参数和粘性绑定。缺省维持单通道；原子换代与本地 TOML reload 共用编译路径。详细 JSON、锚点销售计价语义、BYOK 安全限制和管理端能力缺口见 [Portal 路由控制面](portal-routing-control-plane.md)。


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

## Model-owned upstream channels (2026-10-30)

The provider registry is now credential/discovery-only: new snapshots omit provider `protocol`, retaining `code`, HTTP(S) `base_url`, write-only `api_key` and `byok`. Each model carries `upstream_protocol` and a root-relative `request_path`. The path replaces the provider URL path; the provider origin remains fixed and the model protocol selects HTTP(S) or WS(S). A single provider may serve chat, ASR and TTS with independent paths, without copying credentials. Client entry allowlists and billing identities remain model-owned and unchanged.

The gateway accepts legacy provider-level protocol/endpoints during rollout, but a snapshot must supply both model fields or neither; a protocol-free provider requires explicit model fields. Reject cross-origin/network-path references, backslashes, controls, fragments and malformed encodings. WS targets remain fixed, without query or `{model}`; HTTP templates preserve bounded `{model}` expansion. BYOK checks compare the effective model channel origins, never a guessed model family.

Deploy the backward-compatible gateway before Portal's model-endpoint migration. The migration backfills existing model protocols and exact legacy dial paths, converts WS discovery roots to same-origin HTTP(S), and does not change public model IDs, provider keys, price snapshots or financial history. It does not silently repair previously misconfigured ASR/TTS models.
