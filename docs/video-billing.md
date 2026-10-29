# 视频生成：本机持久计费与任务归属

实现日期：2026-10-21。适用于 CLI 和 Gateway Embed 的 **`access.accounting` 本机账户模式**。沿用唯一 kernel 定价实现和现有独占账本；不创建第二套余额，不把视频秒数伪装成 Token。

> 2026-10-26 更新：Portal 在线协议已支持媒体价目（按秒/分辨率档）与 `units`/`tier` 用量结算，kernel 计价两端一致；但视频任务引擎从本机账本切换到 Portal 授权/结算尚未完成（任务型跨请求 grant 与档位桥接待做），`portal` 模式当前仍拒绝付费视频。不能把本机视频 journal 导入旧的 Portal Token ingestion，不能宣称跨节点视频任务或中心媒体对账已经上线。

## 支持范围

| 能力 | 状态 |
| --- | --- |
| OpenAI 原生视频 create / poll / content / delete / remix | 固定模型与受信上游；create 支持 JSON 和 multipart |
| Veo 原生 REST `predictLongRunning` / 显式 poll | `instances` + `parameters`；不转换成 OpenAI job |
| 定价 | 配置币种/价格版本、模型、分辨率、可选音轨维度，每秒 × 时长 × 输出数量；字符串十进制与 checked 整数运算 |
| 同一个账户的 Token 与视频 | 使用同一个 grant、余额、日/月金额预算和并发冻结上限；视频不消耗 TPM/Token 预算 |
| 任务归属 | 持久绑定 tenant + account + 部署 scope；同租户同账户的其他已授权 Key 可查询，跨租户即使共用账户也不可访问 |
| 列表 | 从本机归属账本生成租户列表，绝不请求供应商全账户列表；上游状态以显式 poll 为准 |
| 幂等创建 | 可选 `Idempotency-Key`，在同一持久账本/部署/租户/账户中有效；同键不同请求拒绝；并发和重启不重新派发 |
| 宕机/未知结果 | 保留冻结，不按超时/失败/取消/过期自动退回；宿主可凭证据核销 |

没有自动轮询、后台下载或生成重试。没有跨厂商 job ID 映射。二进制 content 可继续使用既有 S3 私有对象下载功能，不会再次收取生成费；S3、流量和下载费不包含在本次生成计费中。

## 配置

完整离线示例：`src/core/examples/video-billing.toml`。示例只连 loopback mock，`0.1` 是虚构价格，不能当作供应商现价。

在已有 `[access.accounting]` 中添加 `video_models`，并保持原 `accounts`、`journal` 与可选 Token `models`：

```toml
[[access.accounting.video_models]]
backend = "supplier-video-deployment"
create_route = "/v1/videos"
resource_routes = ["/v1/videos/{id}", "/v1/videos/{id}/content", "/v1/videos/{id}/remix"]
[access.accounting.video_models.pricing]
model = "configured-upstream-model"
provider = "openai" # 或 veo
currency = "USD"
price_version = 1
max_seconds = 8
max_videos = 1
refund_failed = false
refund_rejected = false
[[access.accounting.video_models.pricing.rates]]
resolution = "720x1280"
per_second = "0.1"
```

- `backend` 唯一；每个受管 path 只能归一个 backend，且必须有查询状态路由。
- 所有相关路由必须同原生协议、固定模型、同 origin/凭据引用；OpenAI 资源 URL 必须属于配置的创建端点。
- `access.keys.routes/models` 必须显式授权。没有 `video_models` 的媒体路由仍按原有规则失败关闭；不能以本次变更给其他媒体端点豁免 Token 计量。
- 与已有本机账本一样，账户种子/限额/价目表变更不支持在线重载；必须停机并按既有规则迁移/重启。价格快照保存在每项任务内，重启后旧任务仍按创建时版本结算。
- 部署 scope 绑定 backend、实际创建 URL、上游凭据引用和模型；不要改动这些字段来尝试访问旧任务。同一供应商账户的凭据值可按既有机制轮转；切换实际供应商账户必须使用新的 backend，不能把同名环境变量指向另一个账户后复用旧任务归属。
- 无内置厂商模型目录或价格。运营者必须验证模型的价格维度和供应商合同；未知计费参数不放行。
- `max_video_tasks` 默认 100000，包含历史终态/幂等记录，达到上限只拒绝新任务，已有任务仍能查询结算。不会自动淘汰金融/幂等历史；扩容和归档需要显式运维。`max_pending` 对读写命令和已有 Token 完成槽共用容量。

### OpenAI 请求

必须显式给出 `seconds`、`size` 和 `prompt`，只支持已配置的档位。不猜上游默认时长/尺寸；不支持的付费扩展字段直接拒绝。

```json
{"model":"configured-upstream-model","prompt":"A quiet ocean","seconds":"4","size":"720x1280"}
```

multipart 使用同名字段，可携带原生 `input_reference` 文件；二进制不写入金融日志，未知/重复表单字段拒绝。共享租户模式既有资源引用检查继续生效。

Remix 只接受 `prompt`，任务归属先验证，按父任务可证明的时长/尺寸预留一笔新的生成费，不向资源动作注入 `model`。尺寸/时长扩展无明确映射时拒绝。

### Veo REST 请求

使用 REST 参数名 `sampleCount`，不是 SDK 的 `numberOfVideos`。必须显式声明 `durationSeconds`、`sampleCount`、`resolution`，只支持一个 instance。`generateAudio` 如用于区分价格，需要在对应 rate 设置 `audio = true/false` 并在请求明确给出。

```json
{"instances":[{"prompt":"A quiet ocean"}],"parameters":{"durationSeconds":4,"sampleCount":2,"resolution":"720p"}}
```

Veo rate 的 `resolution` 例如 `720p`；`max_videos` 可配置 1–8，但仍须符合实际模型限制。`audio` 缺省表示该部署使用固定、不另区分的音轨价格，不是猜测上游音轨默认值。

轮询校验返回的完整 operation name 必须匹配配置 poll 路径，不能只凭一个末尾 ID 接受其他资源。终态通过 `response.generateVideoResponse.generatedSamples`（及已有原生兼容 `generatedVideos`）计数实际输出；部分输出按返回数量结算，每项时长使用显式且有界的原请求时长。缺少结果列表不会当作零输出退款。不抓取返回的 asset URI。

## 生命周期与资金不变量

1. 在上游调用前，校验身份、权限、价格维度和请求界限，在同一个账户 grant 中预留最大金额。
2. 将 `Video/Reserve` 写入原 journal 并等待 `fsync`，持久绑定任务/身份/价格快照，然后才允许派发生成请求。
3. 创建响应或显式查询返回可信结果时，验证 provider ID、模型、维度、上界。创建时同步完成同样可以结算。
4. 在同一个 writer 中写入并 `fsync` 终态。只有首次终态增加 spent；持久确认后归还预留差额。重复/并发查询不重复扣费，冲突终态拒绝。
5. 重启重放归属、幂等索引和冻结。旧 boot 的未证明额度不重新授信；旧任务有证据完成后，仅释放该任务已证实的差额。

OpenAI completed 必须返回可证明的 `seconds` 和 `size`，计量缺失、超界和回退都不能结账。普通查询、下载和删除不再收取生成费。未结算任务禁止删除，避免删掉后再无可信完成证据；删除已结算视频不会退款。

`refund_failed` / `refund_rejected` 默认均 false。只有供应商明确承诺这类结果不收费时才能启用：

- `refund_failed`：可信任务终态 failed 或明确无生成结果可结为零。
- `refund_rejected`：创建请求的明确 400/401/403/404/405/413/415/422/429 拒绝可结为零。
- 5xx、连接中断、超时、断连、损坏响应和结果未知，无论这两个开关如何，都不自动退款。

## 幂等与人工核销

建议每次新生成发送唯一 `Idempotency-Key`（1–128 个可打印非空格 ASCII 字符）。键和请求指纹只存 SHA-256，不在账本保存 prompt/媒体。

- 同键/同请求：返回已知任务摘要；Veo 重放返回原 operation name 并要求客户端显式 poll，不伪造生成结果。
- 同键/不同 body 或资源动作：409，不派发。
- 已持久冻结但上游 ID 未知：409 `video_creation_in_doubt`，返回 reservation ID；不重新生成。
- 未提供键：每次 POST 都是独立付费请求。
- multipart 指纹按原始 body（含 boundary）计算；重试必须保持原始请求体，不能换 boundary 后声称是同一个请求。

成功的创建/查询响应包含 `x-restai-video-reservation`；已结算时包含 `x-restai-video-charge-peta`（10^-15 币种单位）。`GatewayControl.status().accounting` 增加 `video_tasks`、`video_unsettled`、`video_settled`，metrics 也提供对应 gauge（重启重放恢复）。金融审计源为原 journal 中的 `Video` 事件，不是 tracing 日志或可变插件 metadata。

未知任务可由可信宿主使用控制 API：

```rust
let task = control.video_task(reservation_id).await?;
// 仅管理员：需要先核对供应商账单、任务与节点状态。
let resolved = control.reconcile_video(
    reservation_id,
    "0", // 十进制整数 peta；不是 Token，也不是浮点货币
    "supplier statement #42 confirms no charge",
).await?;
```

这是宿主能力接口，不提供未经鉴权的 HTTP 管理路由；宿主必须实施管理员授权。证据不能为空；金额不得超过冻结；已结算值不可覆盖，相同金额核销幂等，冲突金额拒绝。未知 ID 的创建可从受保护 journal 中查找 reservation，再核对凭证。核销不能凭时间相近/Token 相近猜配。

## 验证与限制

```sh
cargo run --offline --locked -- --config src/core/examples/video-billing.toml --check
cargo test --offline --locked -p restai-kernel --all-features --test video_billing
cargo test --offline --locked -p restai-embed --features protocols --test video_billing --test access --test multimodal
```

使用本地 mock，不调用真实付费模型。测试覆盖价格精度/边界、资金不足、跨租户、共享余额、并发与幂等、失败策略、部分输出、Remix/multipart、重启/旧价目表。它们不等于供应商线上兼容认证。

本机 journal 单进程独占，不是多机分布式余额中心；跨节点资源归属、Portal 中心视频价目表/钱包 UI/结算 API、供应商账单连接器、自动定时 poll/退款、磁盘丢失恢复、媒体编解码与跨供应商视频转换均未在本次实现中提供。
