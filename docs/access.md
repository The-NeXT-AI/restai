# 高性能认证、限流与本机预付费

实现日期：2026-10-17。本文描述**已经实现的配置和故障契约**；整体设计及后续扩展见 `auth-rate-limit-billing.md`。默认配置不启用这些功能，不自动建立账本。

## 1. 已实现的范围

- CLI、embed、Tower/Axum 使用唯一 `PreparedGateway`，原生层无项目内 unsafe。
- 单次原子 generation 发布；读取不再获取旧的 gateway/config `RwLock`。源码策略和编译后的凭据/权限大表跨 worker 共享，只保留小型 lane wrapper。
- `Authorization: Bearer <数字KeyId>.<64位十六进制secret>`；本地 HMAC-SHA256 verifier；空/重复认证头、错误 secret、普通 metadata 伪造身份均拒绝。
- 路由授权编译为位图，实际出站模型授权编译为整数 ID；请求 hook/别名改写后仍检查模型。
- 租户和 Key 的共享 GCRA；可选 worker envelope slices；读体/执行独立准入；大容量并发使用 slot blocks，跨线程释放安全。
- 可选固定大小的可信 peer/IP 预认证粗限流；不接受客户端 XFF 作为身份。
- 请求级 token 上界预留、固定 60 秒窗口 TPM、UTC 日/月 token 与金额预算。
- 本机独占持久资金根：启动/后台冻结 grant，线程本地分配资金块；请求不等待账务 IO。
- 有界完成槽、批量 JSONL journal、精确十进制费用、boot 价目表、未知用量隔离、后台 refill、关闭与恢复测试。
- 可信计量独立于可变 JS/Rust billing hook；内置 JSON/SSE 转换可复用同次解码取得 usage；保留大 JSON 有界 CPU offload。

**不是已经完成的能力：** 多节点强一致资金中心/Redis 协调器、JWT/JWK/external auth、逐请求 durable_request 模式、在线债务迁移/动态 slice 重平衡、精确 rolling TPM、自动支付/充值/发票、自动供应商对账与未知资金裁决、journal compaction。这些不通过配置假装启用。

独立 TPM、deployment/供应商账户共享准入及 kernel 计量扩展已补齐，详见 `gateway-v2.md`；下文原有本机资金与恢复契约保持不变。

## 2. 离线启动示例

完整可运行配置：`src/core/examples/access.toml`；使用已有 mock upstream，价格与模型上界仅为 mock 演示。

```sh
# 每个 secret 取自 CSPRNG；不要使用测试代码里的重复字符。
export RESTAI_ACCESS_PEPPER="$(openssl rand -hex 32)"
export RESTAI_CLIENT_SECRET="$(openssl rand -hex 32)"

# 终端一
cargo run --locked --example mock_upstream
# 终端二，在同一环境设置两个 secret 后
cargo run --locked -- --config src/core/examples/access.toml
# 请求：KeyId=7。下游 model 是别名；权限/价格绑定实际 provider-model。
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer 7.${RESTAI_CLIENT_SECRET}" \
  -H 'Content-Type: application/json' \
  -d '{"model":"local-alias","messages":[{"role":"user","content":"hello"}],"max_tokens":32,"stream":true,"stream_options":{"include_usage":true}}'
```

`--check` 只验证配置，不要求 secret、不初始化账本。实际启动要求 pepper 至少 32 字节，secret 必须恰好为 64 个十六进制字符（代表随机 256 bit）。实际用在资金账户中的输入上界、模型能力和价格必须由运营方验证，不能照抄 mock 数值。

## 3. 配置语义

`Config.access` 和 `GatewayConfig.access` 类型为 `Option<Arc<AccessConfig>>`。TOML 不需要写 Arc。配置字段位于 `gateway_runtime::access` 并经 `restai::access`、`restai_embed::access` 导出。

- `[access]`：`pepper_secret`；`tenants`、`keys`；可选 `accounting`、`edge_rate`、`edge_buckets`。
- `tenants`：数字 `id`、可选 `account_id`、`rate`、正数 `max_reading/max_inflight`、可选 `tokens_per_minute`。
- `keys`：数字 `id`、服务端 `tenant_id`、`secret_ref`、可选 `rate`、非空 `routes/models` allowlist。模型指**实际出站模型**。
- rate：`requests / period_ms`、`burst_extra`，同一时刻总容量为 `burst_extra+1`。
- `worker_slices=0/1`：精确共享 cell；`2..=64`：固定分割 rate 和总 burst，份额之和不超根配置。需要足够的请求数、burst 容量且不超过 CLI worker 数。流量偏斜可能保守拒绝，不能将每个 worker 各配置全量额度。
- `tokens_per_minute` 是**按进程单调时钟划分的固定 60s admission 窗口**，不是 rolling 60s，也不是提供方 TPM 精确复制。输入上界加请求输出 cap 先占用，完整实际用量归还差额；不能把旧窗口退款加进新窗口。
- 日/月预算使用 UTC 预算周期；旧请求绑定旧 grant 的周期，不在午夜退款为零。

Key 级 rate 与 tenant rate 是尝试额度，按固定顺序独立提交。后续模型/容量/余额失败不回滚已消费的 RPM；这避免跨维度锁事务，并使失败请求同样受保护。资金和可逆并发占用另行归还。

### embed 接入

```rust,ignore
let gateway = restai_embed::EmbeddedGateway::builder(GatewayConfig {
    access: Some(std::sync::Arc::new(access_config)),
    ..gateway_config
})
.registry(registry)
.secrets(std::sync::Arc::new(map_secrets))
.build().await?;
```

新 access 与旧 `.auth(...)`/`gateway_api_key_env` 互斥。无 access 时仍要求旧 Builder 的显式 AuthPolicy。embed journal 必须是绝对路径，不隐式依赖宿主 cwd。

## 4. 计费能力与金额

funded 请求支持经验证的 OpenAI/Anthropic/Gemini **单候选、有明确输出上限的文本和客户端函数工具**；未知计费扩展、图像、provider tools 等拒绝，不使用“假设费用为零”的透传。上界来自受信模型能力配置；不把字节数/4、SSE 事件数当作 token 证明。

上游为 OpenAI 的付费/TPM SSE 会在实际出站强制 `stream_options.include_usage=true`，不要求客户端手工设置；计量已获取的 usage 默认透传给下游，客户端无需显式设置 include_usage 也能在流式响应中拿到最终 usage。Anthropic 等自然上报用量的上游，其计量不受下游 include_usage 展示开关影响。原始 model/stream/usage 改写已融合成一个有界 Bytes 切片链。

定点价格由 kernel `Pricing::compile()` 准备，单价只解析一次；精确计费单位 `10^-15 currency`，JSONL 的 `charge_peta` 以十进制字符串保存。四类 input/output/cache read/cache write 使用同一纯计算，缓存输入不双计。

本地资金 quanta 固定为 `10^-9 currency`：请求预留和消费占用均向上取整，退款不会提前多发；精确客户费用仍是 journal 中的 `charge_peta`。当前保守 dust 占用不自动重新分配，不应把 quanta 占用直接当作发票收费额。

### grant 与队列容量

`initial_quanta` 仅创建**新账户**时生效。再次启动会重放账本，不重新充值；修改已有账户 seed/预算会被拒绝，需经审核迁移，不通过删除 journal“重置余额”。

`grant_quanta` 同时限制未决资金最大暴露；未知旧 boot 也占这个上限。`prewarm_accounts` 仅为列出的热账户启动时冻结资金，其他账户首次请求快速返回 `grant_not_ready` 并触发有界后台分配。不会给所有冷账户复制余额。

`credit_block_requests` 为每线程批量取用额度的工程参数。额度不足只做内存操作/异步请求，不 await 账务服务。应按最大预留 × 在途/未确认完成数，加上各 worker 缓存余量配置 grant；过小会保守拒绝，不通过放松资金约束提高跑分。

完成槽计入 active、queued、persisting，直到持久 ACK 才释放。正常路径与 Drop 只提交一次。`max_pending`、`batch_records`、`flush_interval_ms` 明确限定队列与批量；每批复用序列化缓冲，整批写入并 fsync，避免每个 JSON 片段写一次文件。当前使用有界安全 MPMC 队列，不宣传已实现自写的 SPSC/零原子入队。

## 5. journal 与崩溃恢复

- 本机单进程独占 JSONL journal，所有 CLI worker 共用一个后台结算线程；**不能**让多台机器/多个进程各打开一份 seed 相同的账本来宣称全局资金受控。
- `Account` 初始化、`PriceBook` boot 价目表、`Grant/Topup` 持久冻结、`Batch` 完成记录、`Return` 安全释放为 append-only 事件。
- 默认不在每请求发送前写 intent、不在最终输出前等待落盘。崩溃时可以丢失最后尚未持久接收的明细；旧 grant 剩余部分保守冻结，绝不自动复制成新 boot 的可用余额。
- 缺最终 usage 的取消/传输错误，以及严格计量或上游协议失败进入 unknown；完整上游响应及最终用量已证实后，下游取消、响应/billing/SSE hook、客户端编码或输出预算失败不撤销已知费用。请求失败与账务 final 是独立状态；已确认上游成功后的本地输出失败也不触发供应商熔断。收到 message_start 的 output=0 不等于最终 output=0。协议结束不自动补出用量。
- boot ID 用 CSPRNG 生成；请求序号按线程分块分配，最终事件有唯一 boot/sequence。writer 重放批次不会把同一 batch 再记一次；这不构成跨节点客户端 Idempotency-Key 恰好执行一次保证。
- graceful shutdown drain 网络资源和结算，再停止 writer、确认关闭并归还已证实未使用的资金。停止准入位与未结算计数共用一个原子字，关闭时先封口，避免已通过早期检查的请求在资金归还后再次借出旧 TLS 额度。强杀留下未知资金，不能按 TTL 退款。
- writer 异常停止新 paid admission；剩余预算由既有 durable grant 保守保护。部分/截断 journal **fail-closed**，不自动裁掉坏尾部后免费放行。

journal 及目录只允许可信用户访问；Unix 新文件 0600，Windows 依赖可信目录 ACL。不要为同一文件建立硬链接/不同独占标记别名，不与任意外部编辑器并发修改。

启动会创建同路径 `.accounting.lock`。异常退出后须核对 PID/服务管理器，**确认原进程已退出**再人工移除旧锁；不要直接删除账本，不自动回收 unknown grants。破损尾部、供应商对账差异和未知资金须用备份/审计证据进行人工恢复；本次未实现自动财务裁决。

`GatewayControl::status().accounting` / CLI Gateway 的 `accounting_status()` 暴露 pending、healthy、closed、settled、unknown、boot；计数是当前 boot 观测，不代替持久账户总账。

## 6. 可信 IP、状态码与 reload

`edge_rate` 使用 `edge_buckets`（16..65536，2 的幂）固定槽位，按真实 IP 进行带随机种子的哈希索引；碰撞会保守限流，不进行无界 IP 表插入。CLI 由 socket peer 自动注入 `TransportPeer`；embed 由可信宿主注入。缺少 peer 时 503。XFF/X-Tenant-ID/metadata 不构成可信来源；当前未实现 trusted-proxy XFF 解析。

401 非法凭据；403 allowlist 拒绝；429 业务 rate/concurrency/token 配额；已确认余额不足 402；已确认消费预算不足 429；本地额度未就绪、物理容量、竞争重试/完成槽/writer 异常 503。首次冷 miss 可能先收到 503，后台才能确认余额状态；不是所有暂时缺 grant 都被误报为没钱。

旧密钥、路由、上游和普通请求参数沿用原 reload 入口。新请求使用新认证快照；已有 SSE 保留旧所有者，仍计入同一份准入状态。tenant 限额、Key rate 参数、accounting/model price 配置、模式切换暂不允许热改，避免债务清零或同一 boot 的模型索引/价格歧义；需明确重启/迁移。密钥 secret、Key allowlist 与普通路由配置可更新。

## 7. 验证与性能复现

```sh
cargo test --offline --locked --workspace --all-features
cargo test --offline --locked --release -p restai-gateway-runtime --all-features \
  access::tests::hot_path_benchmark -- --ignored --nocapture
python3 scripts/access_smoke.py --gateway target/access-v2-verified/release/restai
python3 scripts/check_shared_boundaries.py
cargo check --offline --locked -p restai-kernel -p restai-client-embed \
  --all-features --target wasm32-unknown-unknown
```

CI 功能测试不以墙钟断言性能。测试包括跨线程/worker、clone/reload、不读 body 的认证拒绝、插件伪改账单、原字节 SSE、跨协议 JSON/SSE、大包 offload、最终 usage 缺失、容量满、资金守恒、反压、真实子进程退出与旧 boot 隔离。

零分配断言只覆盖预热后的准入/定点检查/完成入队同步路径，后台持久线程不计入；不代表整个 HTTP、TLS、协议转换或 JS 路径零分配。微基准的成功准入延迟与包含结算反压的累计吞吐分开报告，不能当作 HTTP RPS、生产 p99 或跨机成绩。

本机独立构建的三轮 release 测量、统计口径与反压吞吐见 `access-performance.md`。

## 视频生成计费

本机账户现可显式配置 `accounting.video_models`，视频与 Token 共用余额和金额预算，但不把秒数计入 TPM。包括持久任务归属、派发前 fsync 冻结、幂等创建/终态及证据核销。配置、恢复和供应商合同边界见 [视频计费](video-billing.md)。原有未配置媒体端点继续失败关闭；Portal 中心媒体结算不在此本机路径内。

## 原生 WebSocket 计费

Responses/Realtime/Gemini Live 的整会话冻结、按模态精确定价、缓存去重、unknown 与不可变账本证据见 [WebSocket](websocket.md)。此路径复用本机账户余额，不代表 Portal 中心结算或自动财务裁决已实现。
