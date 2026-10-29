# 极致性能优先：身份认证、限流与计费设计 v2

- 日期：2026-10-17；状态：**核心原生路径已实现**，实际配置、支持矩阵与恢复边界见 `access.md`；下文仍包含未实现的扩展设计，不能把全部目标当作已交付。
- 输入：用户补充的 NGINX 认证/共享 zone/原子限流参考文档，以及当前项目源码。
- **替代上一版默认方案**：不再默认“每请求远程资金预留 + 持久化发送意图 + 最终输出等待落盘”。这些保留为低吞吐/高审计要求的可选路径。
- 默认选择：**只读认证快照 + 编译准入计划 + 低争用内存限流 + 已冻结资金的本地分配 + 异步批量结算**。
- 目标是最小化数据面的 IO、分配、共享写和尾延迟，不是把“Mutex”机械替换成“Atomic”。资金安全和计费完整性分别描述，不用“异步”掩盖丢账风险。

## 1. 重新定义性能目标

### 1.1 热路径预算

默认 `fast_escrow` 路径，前提是本地凭据、状态句柄、账户额度和完成槽已经准备好：

| 项目 | 目标约束 |
| --- | --- |
| 外部认证、Redis、SQL、RPC、fsync | 请求准入和响应完成均 **0 次等待** |
| 身份/准入附加堆分配 | warm 命中 **0 次**；不宣称整个 HTTP/codec 路径零分配 |
| 策略读取 | 一次一致快照；不按维度反复读锁、不逐 token 读快照 |
| API Key 认证 | 一次 ID 查找 + 固定长度密码学校验；一次请求只认证一次 |
| 普通共享速率状态 | 每个启用维度通常一次成功 CAS；竞争重试有上限 |
| worker 本地额度 | 直接整数扣减/归还，批量补充；不对每 token 写共享状态 |
| SSE 每事件 | 只有必要的 framing/协议处理/本请求 usage；无新增网络、账务锁、全局原子扣费或时钟读取 |
| 结束路径 | 一条紧凑完成记录，非阻塞提交；默认不等待持久 ACK |

“零等待”不等于零 CPU、零原子操作或完成事件已经可靠落盘。节点内 refill 可以少量共享原子操作；冷启动、额度不足和外部凭据 miss 不伪装成快路径。

### 1.2 三种契约，不能混成一个默认值

| 模式 | 默认性 | 请求前 | 最终输出前 | 代价/保证 |
| --- | --- | --- | --- | --- |
| `fast_escrow` | **默认付费路径** | 使用中心已经持久冻结、分配给本节点的 grant；本地预留 | 完成记录入有界队列即可 | 无每请求账务 RTT；崩溃可能丢部分请求明细，未决资金继续冻结 |
| `durable_request` | 显式启用 | 持久化单次 reservation/dispatch intent | 等待 final record 持久 ACK | 更强的逐请求恢复能力，必然增加前置和尾部等待 |
| `observe_only` | 显式测试/后付费 | 不检查预付余额 | 异步用量记录 | 不能宣传余额不超支或可靠预付费 |

默认 paid 产品必须接受 `fast_escrow` 的恢复契约；若业务不能接受“崩溃后可能无法重建个别请求明细”，必须选 `durable_request`，不能同时要求这项保证和全路径无持久等待。

## 2. 参考文档的吸收与修正

保留：早期认证、独立认证/限流模块、跨 worker 状态、整数算法、配置与状态分离、结果只传一次、异步观测。

以下不能原样照搬：

1. **本项目 worker 是线程，不是 fork 进程。** 同进程 `Arc<StateBank>` 已能共享内存；不引入 mmap、跨进程地址布局或项目内 unsafe。
2. NGINX 的 `limit_req` 源码在共享 zone 查找/更新时使用 `ngx_shmtx_lock`，不是天然“无锁”。自旋锁、CAS 都有缓存行争用；谁更快必须测。
3. GCRA 是本项目选择，不声称 NGINX 直接使用 GCRA。原子 CAS 不保证每个请求固定一步或 wait-free。
4. 不采用“平时各节点独立放行、接近阈值才问 Redis”的全局精确限流：各节点看不到彼此低水位消耗，总和仍可能超标。必须预先分割额度/速率，或每次协调。
5. NGINX 内部 subrequest 不等于外部认证免费：若目标处理器代理到认证服务，仍然有网络 IO。本项目外部认证只走隔离慢路径。
6. SSE frame/text delta 不是模型 token。没有可信增量 usage 时，不能按事件数实时扣款，也不能承诺恰好第 N 个 token 中断。
7. NGINX `PREACCESS` 限流早于 `ACCESS` 认证；本项目主动采用“可信 IP 防护 → 认证 → 主体限流”，不能依赖尚未产生的身份。

## 3. 总体结构：控制面处理复杂性，数据面执行短计划

```text
控制面 / Budget Broker / 结算线程
  ├─ 凭据、授权、路由、价格 → 编译 immutable PublishedGeneration
  ├─ 账户资金/日月预算 → 中心事务冻结 → NodeGrant
  ├─ NodeGrant → 不重叠 LaneCredit；低水位后台补充
  ├─ 热点速率/并发 → 可选预分配份额/slot blocks
  └─ 批量消费完成记录 → 持久 journal/outbox → 幂等确认/对账

请求所在 worker / lane
  ├─ 一次快照 → 借用 header → API Key 校验 → PrincipalId
  ├─ 直接状态句柄 → 尝试速率/reader 准入
  ├─ 既有读体/扫描/转换 → 最终 ModelId 与 AdmissionFacts
  ├─ 只读授权 → 并发/token/金额本地预留 → 完成槽
  ├─ 发上游 → 既有 Bytes/fused codec + request-local meter
  └─ 归还安全资源 → 一条完成记录；不等待数据库
```

所有入口继续共用 `PreparedGateway`，不再为 CLI/embed 写第二套 engine。认证/限流不是 JS Filter，也不塞进通用异步 middleware 洋葱链。可插拔发生在 prepare/配置阶段，默认路由执行已经编译好的短计划。

## 4. 与当前源码对应的优先优化

| 当前位置/事实 | v2 处理 |
| --- | --- |
| `src/core/src/gateway/mod.rs` 的 `GatewaySource::current()` 每请求读取 `RwLock<Vec<Arc<Gateway>>>` | 一次原子发布完整 GatewaySet；按 worker 选择 prepared wrapper，消除请求开始时的读锁 |
| `src/gateway_runtime/src/integrations/control.rs` 的 embed 请求从 `RwLock<State>` 取得 generation | 数据面 generation 与管理状态分离；读取快照不锁 reload/status 管理结构 |
| `gateway/engine/mod.rs` 的路由 `Vec::position` | prepare 路径索引；少量路由比较与借用 HashMap 两种方案实测选择，不一律认为 hash 更快 |
| `RequestContext` 包含 route/model String、metadata、可变 BillingRecord | 新增紧凑内部 AccessTicket/MeterState；插件展示上下文按需适配，不复制主体/权限字符串到每请求 |
| `Lifecycle._scopes: Vec<ScopePermit>` | 固定容量内联 permit 集，不因新增准入维度增加 Vec 分配 |
| `limits.rs` 的 route/reader/origin HashMap | **当前只在准备阶段解析，不能误报为逐请求锁瓶颈**；沿用“提前解析、直接持有 Scope”思想 |
| `Scope`/body budget/全局 semaphore | 保留物理资源保护；数字计数的 ordering、块分配另做可证明的优化，不机械删除同步 |
| billing 由 `Filter::needs_billing` 触发，且先 observe 再 transcode | 配置直接启用可信 meter；转换路径从同一次协议解码取得 usage，避免重复 JSON 解析 |
| `kernel::Pricing` 运行时读取十进制字符串 | prepare 一次编译定点费率；请求只做 checked 整数运算 |
| 同协议无 hook 可完全不解释 SSE | 未计费路径保持；开启计量才付出旁路观察成本 |

`src/gateway_runtime/src/lib.rs` 及 kernel 的 `forbid(unsafe_code)` 保留。使用经审查的安全依赖接口；不为“零成本”编造裸指针 RCU 或无验证环形队列。

## 5. 快照、认证与授权：只做一次，不构造身份对象树

### 5.1 快照读取也有成本

目标结构：

```text
ArcSwap<PublishedGeneration>
  ├─ shared immutable CredentialTable / PriceTable / policy data
  └─ per-lane Arc<PreparedLaneGeneration>
       ├─ compiled route plans
       ├─ stable state IDs / StateBank owner
       └─ broker/completion handles
```

- 一次发布的是完整 generation，不能分别原子切换凭据、路由和价目表造成混版。
- CLI worker 在短同步段使用 worker-local `arc_swap::Cache`/短 Guard 取出对应 wrapper；请求只持有必需的一个拥有型 wrapper。不同 worker 不共同修改同一个顶层 Arc 引用计数缓存行。
- 长 SSE 不持有 ArcSwap 的廉价借用 Guard；它有每线程借用槽限制。跨 await/生命周期需要拥有型 Arc，必须承认其引用计数成本。
- wrapper 共享大表，不复制一份 credentials 给每个 worker；旧代际受 live-generation 上限约束。
- 首先测“原 RwLock / ArcSwap load_full / 短 Guard + per-lane owner / Cache”；不是换上 ArcSwap 就宣称更快。

### 5.2 API Key：默认最快 Provider

使用严格固定格式 `public_key_id.random_secret`：secret 由 CSPRNG 生成至少 256 bit。头部借用解析，限制长度，拒绝重复 Authorization 和多来源歧义。

```text
parse borrowed header
  → credential_id 查只读表
  → stack buffer 解码固定长度 secret
  → 预备 HMAC key context 计算 verifier
  → 成熟库定长常量时间比较
  → CredentialHotRecord 的整数 ID / bitset / state handles
```

- 只读 key 表在控制面构建；不查 DB、不加 LRU 锁，不复制 key、tenant、scope 的 String/Vec。
- verifier 使用带独立 pepper 的 HMAC，密钥不明文持久保存。索引哈希不代替密码学验证；未知 ID、secret 错误直接失败。
- API Key 默认**不另加认证结果缓存**：校验本来短，增加并发缓存可能更慢；若实测需要 L1，必须按实际凭据摘要+epoch 命中，不能只凭 key ID 放行。
- 使用可信主体内部 ID；任意 `X-Tenant-ID`、`HostContext.metadata`、JS amount 不决定权限或扣款账户。
- 密钥吊销通过快照/credential epoch 对新请求生效。紧急取消另设有界活跃请求索引，不每 token 查询身份服务。
- 认证依赖独立于 `javascript` feature，关闭 JS 不会关闭认证。

JWT 验签和 external auth 是不同成本等级：JWT 可缓存已验签 token 的完整摘要、epoch、exp；JWK 刷新/外部服务 miss 在独立有界执行器完成。固定 endpoint、严格算法/issuer/audience、singleflight、超时与限速仍然必需；不能回退成未认证或默默进入无额度路径。

### 5.3 编译授权，而不是每次遍历规则树

```text
CredentialHotRecord ≈ IDs + small permission bits + prepared handle indices
PreparedAccessPlan  ≈ fixed built-in operations + offsets + max dimensions
AccessTicket        ≈ generation owner + principal/account/model IDs
                      + inline permit tickets + credit reservation
```

- scopes/模型集合在 prepare 时编译成 bitset、排序小数组或 ID 索引；字符串表达式、正则、复杂继承不进入快路径。
- 先授权 route，再对请求 hook、别名转换后的实际出站 ModelId、输出 cap、候选数、工具/模态能力授权。第二步不重新验 Key。输出 cap 对调用方选填：未声明时按价目/配置里已验证的模型输出上限回退并以此封顶预留。
- 冻结 `EffectiveRequestPlan` 后，不再允许普通 hook 改写影响费用的字段。
- 内置 `FastApiKeyPlan` 走具体类型短函数；自定义 Provider 通过准备好的 enum/function pointer/trait 慢路径扩展。注册表查找不发生在每个 SSE 事件。

## 6. 状态布局：首先减少共享写，而不是增加更多分片锁

### 6.1 固定句柄与冷热拆分

控制面建立身份/账户状态，快照直接携带稳定 ID/句柄。请求不执行 `DashMap.entry(tenant_id)`，也不拼装 `tenant:key:model` 字符串。

```text
immutable hot records       shared state bank          worker-owned active cache
IDs / flags / offsets   →   GCRA TAT cells          →   bounded active LaneCredit
cold names/metadata          concurrency brokers        local request state
                             slot/token grant pools      completion producer
```

- 稳定 slab/chunk owner 保证地址和 ID 生命周期；请求持有 owner，不能 reload 后复用仍被旧请求引用的 slot，避免 ABA。
- GCRA、并发、金额、冷 metadata 分开；只有实测热点计数做 cache-line padding。64/128 字节按目标 CPU 验证，不给所有 100k Key 盲目 padding。
- 不创建 `workers × all_tenants × all_models` 全量矩阵。lane-local 活跃账户槽有固定上限，冷账户的建立/迁移在控制面或受限慢路径；warm miss 不偷偷分配无限 HashMap。
- edge/IP zone 单独用有界索引/slab，应对无认证随机 IP。只回收已无引用、无活跃请求且无速率债务的条目；状态满不能跳过限制。

### 6.2 CLI 与 embed 的线程边界

CLI current-thread worker 可以在同步短段修改 lane-owned 普通整数。**不能**因此把 `RefCell` 借用、`&mut LaneState` 或 ArcSwap Guard 带过 await。

embed 的宿主 Tokio 任务可能迁移线程，响应 body 也可能在另一线程 Drop：

- 用显式 `LaneId + Send CreditTicket` 标识原分配 lane，不依赖“继续运行时仍是同一 TLS”。
- 同 lane 同步完成可直接归还；跨线程通过有界 release/completion mailbox 延迟归还，最多保守少放行，不能写错账户/重复 credit。
- CLI 可使用单 producer 的 lane 队列，embed 使用安全有界 MPSC 适配。算法与唯一 engine 不复制，但不承诺宿主线程迁移路径拥有同样的指令预算。
- 无法提供 lane 约束的宿主先使用共享原子 fallback；不能为了 local fast path 破坏 `Send` 或引入数据竞争。

## 7. 限流：精确模式短 CAS，热点模式批量分配

### 7.1 默认策略组合

| 资源 | 普通主体 | 高热点/极限吞吐优化 |
| --- | --- | --- |
| Key/tenant QPS、RPM | 直接句柄上的 `AtomicU64` GCRA | 静态或安全迁移的 worker/node rate slices |
| tenant/route/origin 并发 | CAS permit；保持既有物理容量 | broker 批量预留 slot block，本地循环复用 |
| TPM admission | 有界加权 bucket，预留请求 token 上界 | 预分割 refill rate/capacity 的本地 bucket |
| 日/月 token 配额 | account/project 周期预算 | 中心/节点分配不重叠 token credits |
| 金额/消费预算 | 不把普通余额缓存当权威 | funded escrow grant + lane-local credits |

默认先交付精确单实例 GCRA；热点 rate slicing 显式启用。并发 slot block 与资金 grant 可以在不扩大总额度的前提下减少原子更新，但会暂时搁置空闲容量。这是保守拒绝，不是免费获得精确公平性。

### 7.2 CAS GCRA：一个字段，明确失败语义

参数提前计算 `T = ceil(interval_ns / request_count)`、`tau = burst_extra * T`，使用 checked 整数运算；时间来自实例统一单调时钟域。时间单位舍入只允许保守降低速率。

```rust
// 设计骨架；参数/时间域/状态生命周期由外层验证。
fn admit(tat: &AtomicU64, now: u64, t: u64, tau: u64) -> Decision {
    let mut old = tat.load(Relaxed);
    for _ in 0..MAX_CAS_RETRIES {
        if now < old.saturating_sub(tau) {
            return RateLimited;
        }
        let Some(next) = old.max(now).checked_add(t) else {
            return Unavailable;
        };
        match tat.compare_exchange_weak(old, next, Relaxed, Relaxed) {
            Ok(_) => return Allowed,
            Err(actual) => old = actual,
        }
    }
    Contended // 503/内部过载，不伪造用户已超配额
}
```

numeric-only 计数可以采用 Relaxed，但**对象发布、epoch 交接、队列、slot 所有权仍需要各自的 Acquire/Release 契约**。不把整套代码全部改成 Relaxed。

- 首次 `tat=0`；`burst_extra=B` 同一时间允许 `B+1` 次，明确总 burst capacity `C=B+1`。
- CAS loop 不是固定 O(1) 最坏时延；限制尝试次数，例如初始 8，压测后调节。超限 contention 单列指标，不无限自旋抢占 reactor。
- 快路径不为“所有限流维度同时原子提交”获取一组锁。按固定顺序提交 attempts；后面的检查失败也保留前面速率消耗，不倒退 tat。
- reader/execution/money 等可逆预留失败时归还已有 permit/credit。速率统计尝试，资金按最终可信用量计费；两者语义不同。
- 必须提供跨维度事务准入的少量业务走独立保守慢路径，不能拖累所有请求。

### 7.3 读时钟不能盲目优化成 1ms tick

默认所有同阶段维度共用一次精确 `Instant::now`，跨读体 await 后的执行阶段重新采样；不为每个 zone 单独取时间。SSE 计量不读取限流时钟。

不能只用 1ms tick 而宣称不损失吞吐：当 `burst_extra=0`、目标 100k QPS 时，一个 tick 内只能接受一次，会严重误限。也不能只凭“cached now 不领先实际时间”宣称安全：旧 now 推进 tat 后再刷新 now，可能在同一真实时间再次放出完整 burst。设计检查已构造 `T=1, B=1`、真实时间相同而采样先为 0 后为 100 的反例：原本允许 2 次，却可通过 4 次。

因此首版不采用 cached fast accept。未来如增加时间量化路径，必须证明时间区间、刷新与突发安全余量的完整契约，或明确声明较粗时间粒度/额外 burst 的独立模式；不能把近似模式混称为精确 GCRA。先测一次精确时钟是否真是瓶颈，再引入这类复杂性。

### 7.4 热点 rate slices：分割 envelope，不按 worker 复制限额

对于根规则 `rate=R`、总 burst capacity `C=B+1`，分给 lane 的份额满足：

```text
sum(r_i) <= R
sum(C_i) <= C
local burst_extra_i = C_i - 1  # 仅对被分配正容量的 lane
```

每个 lane 用普通整数 GCRA，并满足自身 arrival envelope；合计不超过分配后的根 envelope，但接受集合不等同于单个集中 GCRA。若给 8 个 worker 每人 `burst_extra=10`，实际得到最多 88 个同时请求，而不是根规则 11 个，必须禁止。

第一版采用固定分配或显式 drain 后迁移。迁移必须携带债务/剩余额度，旧份额停止新准入后才能激活新份额；不在每次换 worker、重启、reload 时重新赠送 burst。多节点 rate slice 需要可验证时钟域/误差裕量；无法约束跨节点时钟时不宣传任意精细时间窗的全局精确保证。

这种路径消除了 hot tenant 的逐请求共享 CAS，但可能因流量偏斜保守拒绝。后台可用负载统计调整下一次安全分配；不为追求满利用率又引入每请求跨 worker 转发队列。

### 7.5 并发 slot block

broker 对总容量 `L` 一次预留 `k` 个 slot 给 lane，lane 用 local free counter 获取/归还；用完前触发 refill。全局有效约束是：

```text
sum(assigned_slot_blocks) <= L
active_i <= assigned_i
therefore sum(active_i) <= L
```

额度低/碎片高时可以回退每次 CAS，不为只剩 1 个 slot 仍强取 32 个。idle block 可后台归还，但不能收回仍被活跃 SSE 持有的部分。跨线程释放可延迟，但不得超发。

多节点失联不能仅因 lease TTL 到期就重新发出仍可能被旧节点占用的并发份额；请求未停止时不能承诺 provider 全局推理数精确受控。

## 8. 计费关键重构：funded escrow，不是缓存一个 balance

### 8.1 中心先冻结，节点才有可花的钱

```text
权威账户/项目/日月 spend budget
  └─ 单个持久事务：校验并冻结 F → NodeGrant(account, period, node_boot, grant_id)
       └─ 节点 broker：分成不重叠 lane slices
            └─ 请求本地扣 R → 完整 usage 后归还 R-C → 紧凑完成记录
                 └─ 后台批量持久 journal/outbox，幂等确认
```

中心必须同时冻结所有命中的限制，例如 account 总资金、project 支出上限、tenant 当月预算；不能让多个 Key、节点分别复制一份账户余额。grant 绑定 currency、预算周期、节点 boot epoch、价格/计费能力范围和最大金额。

- 预分配是真正的授权资金，不是“本地余额看起来还够”。所有 grant 之和不能超过中心可用余额/预算。
- 一个账户的多个 Key 共享同一资金根，不能每个 Key 各发全额 grant。
- 额度不足才触发 refill，不在每请求 await 中心；低水位先发单次合并补充请求，资金完全用尽则快拒绝。
- 本地 slice 空可能是暂时未分配，不一定是账户余额不足：返回 `grant_not_ready`/503，中心确认余额不足才映射业务 402。
- 热账户预热；不为百万冷账户都冻结资金。冷 miss 默认提示后台分配并快速失败/重试；确需首请求等待时使用有界慢路径。
- grant 上限至少要容纳受支持请求的单次最大预留；context-ceiling 大额预留与高并发会放大冻结需求。用实际 `active × reservation` 和曝光上限校验容量，不把降低 RTT 的代价隐去。
- 中心短暂不可用，已分配 grant 可以继续使用到有限额度/安全有效期，不是无上限 fail-open。

### 8.2 本地预留的不变量

对同一 funded slice，使用统一预算 quanta：

```text
F = free + active_reserved + unresolved_reserved + locally_consumed
```

发起请求先 `free -= R`、`active_reserved += R`。完整可信费用 `C<=R` 时，将 active R 转为 consumed C 并归还 `R-C`。未知用量只转 unresolved，不凭取消事件直接退款。

因而无需每请求写中心，也能保证本节点已确认消费与未知最大敞口合计不超过预分配 F，前提是：请求费用确有上界、切片不重叠、不得在重启后重新使用旧 slice、不得自动回收未知 grant。

这项保证是**资金授权不超发**，不是“每个请求明细已经可恢复”，也不是对违规供应商无限收费的兜底承诺。

### 8.3 不用 AtomicU128 扣钱

- 价格在 prepare 时编译：per-million 单价保留最多 9 位小数时，`rate_nano = price_per_million × 10^9`。
- 精确纯计算：`cost_peta = sum(tokens × rate_nano)`，其中 1 peta unit = `10^-15` currency，使用 checked `u128` 中间值。
- lane 预算默认使用 `q=10^6` peta units，即 `10^-9` currency 的 `u64` quanta。热路径本地普通整数，不依赖平台 128-bit CAS。
- 预留 `R_q = ceil(max_cost_peta/q)`；最终本地 consumed `C_q = ceil(actual_cost_peta/q)`，返还 `R_q-C_q`。账单仍保留精确 `actual_cost_peta`，不按 quanta 向用户逐请求向上多收费。
- 向上取整的 dust 暂时保守冻结；持久批次对账后可重新分配差额。不可用未确认 dust 提前加回另一节点。
- currency 不隐式混用；金额/总量、ID 序号均检查范围；journal 账本整数范围与 Rust 类型显式对齐。

### 8.4 输入 token 上界也要有性能档位

对每个受支持的实际出站模型，prepare 编译 `InputBoundStrategy`：

| 策略 | CPU | 代价/适用 |
| --- | --- | --- |
| `verified_context_ceiling` | 常数级取配置 | 使用经验证的模型输入/计费上界，可能大量过度预留，降低资金/TPM 利用率 |
| `verified_scanner_bound` | 与现有扫描融合 | 仅对有证明的 tokenizer/协议，涵盖 role/tool/schema/隐含输入开销；不能通用套用字节比例 |
| `tokenizer` | 通常更贵，可能 offload | 以准确计数换取更少保守预留；不伪装成免费能力 |

输出上限必须写入实际出站请求，并覆盖候选数、推理、缓存写、工具/模态费用。`R` 用可发生的最坏价格类别，不默认普通 input 一定比 cache write 贵。

未知、不能建立上界的同协议扩展不能自动进入 funded 模式。严格支持矩阵之外，要么明确授信/观察，要么拒绝。只用字符数/4、SSE frame 数或增量 text 字节数不是费用安全证明。

### 8.5 崩溃、失联和 grant 回收

- grant 创建在中心持久化，默认请求子分配只在内存。正常结果批量落盘；崩溃前可能丢失尚未确认的一批 usage/operation 明细。
- 节点重启生成新 boot ID。**不能**从旧快照恢复“尚有余额”继续花，也不能重新使用旧 request sequence；旧 grant 未确认部分进入 quarantine/reconcile。
- 中心不会只因 TTL/节点失联释放旧 grant。TTL 可以停止新消费，但不证明已经花的钱为零，也不构成给新节点重发同一笔钱的依据。
- 若 grant 总冻结额为 F、已有持久确认消费 S，则剩余财务不确定性保守不超过 `F-S`；跨账户/节点的上限由 broker 的总 exposure caps 控制，而不是只看 flush 间隔。
- 通过限制每账户/节点未决 grant、持久队列积压和最大时间窗口约束风险。provider 无查询/对账能力时，有些明细可能无法自动恢复，需明确人工处置/产品政策，不能凭空重建费用。
- 默认不能承诺跨节点崩溃后的客户端 Idempotency-Key 恰好执行一次。可用单 owner operation 服务/强一致幂等存储，但冷路径/重试可能引入 RTT。账务完成事件幂等与上游调用幂等是两项不同保证。

## 9. 异步计费不是每 token 发消息

### 9.1 request-local meter，与已有 codec 融合

流初始化时绑定具体协议 meter，状态是小型整数结构：input/output/cache token、present bits、finality、revision；不存 prompt，不构建每 token 的通用 metadata 对象。

- 跨协议：原始上游事件 **一次解码**，同时把可信 usage 交给 meter、把借用 delta 交给现有 fused encoder；不先 observe 一遍 JSON 再 transcode 一遍。
- 同协议：保留原 Bytes，旁路 SSE framing 和必要的 usage 字段扫描；只有语义证明不含用量的事件才能快跳过。转义键、未知格式走有界 fallback，不能仅凭没找到明文 `usage` 就漏账。
- 普通 JSON：复用现有解析/有界缓冲取得 usage；大包增量 visitor 可后续专门优化，不能提前宣称启用计费后仍完全不观察 body。
- 可信计量在 response/SSE Filter 之前，插件只看只读副本/兼容展示视图，不能修改账户和实际扣款金额。
- client `include_usage=false` 不得关闭服务端计量；服务端计量获取的 usage 默认透传给下游。同协议不再为隐藏 usage 过滤事件，逐字节透明转发保持。
- provider 的 finish chunk 可能早于 final usage；协议结束和账务完整性分别判断。缺字段保持 unknown，不以 `None=0` 结算。

### 9.2 TPM、日月配额和中途停止

TPM 在 admission 时预留可证明 token 上界，结束后对支持 refund 的加权 bucket 幂等归还差额；不随意回退 GCRA tat。这是 gateway 平滑 admission，不宣称与所有供应商 rolling-60s TPM 相同。

日/月 token 与金额上限使用对应周期的 funded credits，跨周期旧请求仍归属原 reservation，不在午夜清空旧占用。多个并发流已经有各自 reservation，不靠争抢最后一个“全局 token”做所谓公平分配。

有可信增量 usage 时可更新本请求局部状态，并在触达硬 cap 时发起取消；没有增量 usage 时依赖预先强制的输出 cap，不能承诺精确逐 token 止损。客户端断开只保证停止本地读取/请求取消，不保证供应商立即不再收费。

### 9.3 每请求一条紧凑完成记录

请求开始前预留 `CompletionSlot`，计量过程中不创建任务/消息。结束记录目标为固定布局约 128–256 B（最终以实际 `size_of` 和所需字段为准）：

```text
boot_id, lane_id, sequence, grant_id, reservation_id
account/project/model IDs, policy_version, price_version, budget_period_id
reserved_quanta, usage counters + presence/finality bits
outcome, correlation reference?   # 可变长信息走有界旁表
```

operation ID 使用启动随机 boot ID + lane ID + 单调 sequence，无需每请求调用随机数发生器。序号耗尽必须停止/换合法 epoch，不能 wrap。

- CLI 每 worker 独立有界队列，避免所有 worker 争一个 MPSC tail；embed 用与迁移契约相符的安全队列适配。
- 独立的 outstanding completion 容量从准入持有到 **持久接收确认**；consumer pop 不是完成结算。容量需覆盖 active + queued + persisted-awaiting-ack。
- 正常提交与 Drop 使用一次完成标记，保证不双投；Drop 不做 IO、不等待锁、不 panic。
- 入队资源提前预留；writer 停止/失联/队列异常即停止新 paid admission。不得把账务记录塞入会丢弃的 tracing 队列。
- 后台按条数或最大时间批量写 WAL/ledger，例如起始 256 条/2ms，再压测调整；满负载继续提交时暴露 backpressure，不静默丢弃。
- journal 与 outbox 同事务；消费端按 `(grant_id, boot_id, lane_id, sequence)` 去重。usage 是累计快照，不按重复快照重复加钱。
- 后台 settlement 持久化精确 charge、释放 grant 对应 hold、更新周期预算；重复批次不重复扣费；更正追加 reversal/adjustment，不覆盖历史 debit。

默认不等待这些后台动作，响应尾部没有数据库 RTT；选择 `durable_request` 才等待前置 intent 和尾部 ACK。两条路径共用 meter/定价算法/结算器，但故障契约不混用。

## 10. 多节点：沿用预分配模型，不把 Redis 放回每请求路径

| 方案 | 热路径 | 一致性/利用率 |
| --- | --- | --- |
| 单节点 exact CAS | 共享内存 | 单实例精确规则，hot key 可能争用 |
| 根额度预分配给节点/lane | 本地整数/低频 broker CAS | 总 funded/token/slot 不超分配；可能因额度搁置保守拒绝 |
| rate/capacity slices | 本地 GCRA/bucket | 遵守分割后 envelope，时钟/迁移需有明确契约，不等于集中器接受集合 |
| 每请求强一致协调 | RPC/数据库或专用服务 | 可提供更强全局判定；不是极致性能默认模式 |

Redis 可做**非资金**分配协调，但异步复制 failover 后额度可能回滚。若要强保证，根分配必须有不会双发的持久一致性、fencing/boot epoch 和幂等；不能只凭一条 Lua 宣称跨故障资金安全。

跨账号/global origin 与 account 不同 shard 的联合原子判定不是普通 Redis Cluster 多条脚本就能实现。默认分别做可解释的保守准入；要求联合事务时显式使用协调器。

## 11. 配置、扩展与生命周期

### 11.1 目标配置草案

**下面不是当前已支持的 TOML；示例金额和参数是工程初值，不代表供应商现价。** 凭据到 account/project 的映射由受信控制面提供。

```toml
[access]
profile = "fast_escrow"
authenticator = "local_api_key"
snapshot = "immutable_generation"
max_inline_dimensions = 4
max_active_accounts_per_lane = 256
cas_retry_limit = 8

[access.rate]
backend = "shared_gcra"
hot_subject_backend = "partitioned_envelope"
rate_slice_rebalance = "drain_then_transfer"
clock = "precise_once_per_admission_stage"

[access.concurrency]
backend = "slot_blocks"
block_size = 16
exact_fallback = true

[access.token_quota]
backend = "funded_period_credits"
periods = ["day", "month"]

[accounting]
mode = "fast_escrow"
price_book = "compiled_text_prices_v1"
input_bound_strategy = "verified_context_ceiling"
require_enforced_output_cap = true
budget_quantum_peta = 1000000

[accounting.grants]
root_backend = "durable_ledger_broker"
node_binding = "unique_boot_epoch"
prefetch_low_watermark_percent = 25
max_unreconciled_per_account = "5.00"
max_unreconciled_per_node = "500.00"
currency = "USD"
on_cold_miss = "reject_and_request_refill"
on_expiry = "stop_new_spend_without_refund"

[accounting.completions]
max_outstanding_per_lane = 2048
max_record_bytes = 256
batch_records = 256
flush_interval_ms = 2
wait_durable_before_response_end = false
on_writer_failure = "stop_new_paid_admission"
```

业务 rate、burst、并发限额、价目表、账户和可信代理列表由独立编译策略引用，不把产品规则全堆进运行时参数。配置联检：`profile/mode` 一致，`max_outstanding × max_record_bytes` 满足内存预算，fee 能力可证明上界，funded 模式不能引用非持久根 broker。

若选择 `durable_request`，同时启用 per-request durable reservation/dispatch intent 与 terminal durable ACK，不只把最后一个布尔值改成 true 就声称完整恢复保证。

### 11.2 接口只抽象必要边界

```text
PreparedAccessPlan::authenticate(headers) -> PrincipalRef
PreparedAccessPlan::admit_headers(principal, lane, now) -> HeaderTicket
AdmissionInspector::facts(effective_request) -> AdmissionFacts
PreparedAccessPlan::admit_execution(facts, lane) -> AccessTicket
NativeMeter::observe(decoded_input, request_meter) -> UsageUpdate
AccessTicket::finish(outcome, meter) -> CompletionRecord
GrantBroker::refill_batch / SettlementSink::persist_batch   # 后台异步
```

表中的 fast 方法是同步、无 boxed future；await 只在外部身份/冷路径、实际网络请求与后台服务边界。内置算法静态实现，prepare 注册自定义扩展；不为每项准入检查制造一个堆分配 trait object。

代码建议：`gateway_runtime/access/{snapshot,auth,plan,state,gcra,credits,completion}.rs` 与 `gateway_runtime/accounting/{broker,settler,meter}.rs`。kernel 继续独占协议 usage/纯定点算法，不引入网络、Tokio、JWT 刷新、Redis/SQL 或可信客户端余额。

### 11.3 reload、退出与兼容

- 旧 `.auth(ApiKey/HostManaged)` 与 `gateway_api_key_env` 保留，通过 legacy plan 适配；与新 access 重复配置时报错。
- 普通 `HostManaged` 或 metadata 不足以确定计费主体；必须额外注入可信专用身份类型并绑定账户。
- 策略快照与有状态 StateBank/grant broker 分开；reload 不重置 tat、活跃 permit、未决资金、grant 序号。
- 第一版不支持任意在线更改 GCRA 时间参数/key schema：拒绝变更或走显式 admission barrier + 债务迁移，避免旧新参数并发更新同一 tat。单纯换 zone 名不允许自动清零额度。
- rate slice 变更不凭 reload 赠送新 burst；grant 的 price/currency/周期限制随旧 ticket 保留，未结束 SSE 不被普通 reload 杀掉。
- 紧急吊销使用独立控制 epoch/取消信号；受信代理只从 socket peer/可信宿主扩展解析，不直接信任 XFF。
- graceful shutdown 停止新 admission，drain 请求、完成队列、批量持久 ACK，再归还已证实未用 grant。强杀只走旧 boot quarantine，不伪造已完成结算。

## 12. 故障语义：快不意味着默认放行

| 场景 | 默认动作 |
| --- | --- |
| Key 缺失/错误、权限不足 | 401/403，读体/转发前能拒绝的尽早拒绝 |
| 精确业务速率/并发超额 | 429；速率可给 Retry-After；并发不伪造精确释放时间 |
| CAS 竞争上限、物理容量、完成槽耗尽 | 503，区分资源过载与用户超额 |
| 本地 grant 未就绪/根服务不可用且额度已尽 | 503 + 明确重试语义；不伪报账户没钱，不免费放行 |
| 中心确认资金不足/消费预算耗尽 | 产品约定 402 / 429，未发送不计 token 费用 |
| 中心不可用但 funded grant 仍有效 | 有限继续消费；用尽/安全期限到达即停止 |
| 结算 writer 故障/积压超门限 | 立即停止新 paid admission，保留已取得 grant/记录；已有流按有界容量契约完成或取消 |
| 取消、超时、usage 不完整 | 释放非财务并发；未知 reservation 留在 unresolved，不退款为零、不默认扣满 |
| 费用超过 R 或 provider 能力违约 | 记录差额/潜在损失，停用该 fast funded 能力；不悄悄截断账单假装满足上界 |
| 崩溃/旧 boot/节点分区 | 不复用旧 credits，不自动退款；按 grant 冻结范围对账/人工处理 |

## 13. 性能验收：测共享写与 p99，不只看“无锁”

### 13.1 分别测组件与完整 HTTP

沿用 `scripts/perf_gateway.py`、`scripts/benchmark_gateways.py`、`src/core/examples/json_allocations.rs`，增加独立 `auth_admission_bench`（待实现）。

必须覆盖：

1. 无 access 基线；Key 验证；Key+两维 GCRA；加 slot block；加本地 funded reserve；最终完成入队。
2. 精确 CAS vs 分片 Mutex vs rate slices；线程 1/2/4/8/16；同一 hot tenant、均匀 1k/100k Key、99% 偏斜、攻击性 miss。
3. 一致快照读取四种实现；shared 顶层 Arc refcount vs per-lane wrapper；控制面更新时 p99 与旧代际 RSS。
4. 中心 grant 不足、cold miss、refill 期间、slot 碎片、writer backpressure、跨线程 body Drop。
5. 原始 SSE、计量 SSE、fused 转换+计量；分别测试正常文本和大量转义/usage 候选，检查不重复解析。
6. 2ms/10ms 批量持久、durable_request 对照；记录 TTFT 与 terminal ACK 分开，不把 durable 的成本藏进后台统计。

记录成功/拒绝吞吐、p50/p95/p99、CPU cycles、分配数、CAS retry、缓存行争用、refill 比例、保守拒绝率、每字节/事件解析成本、完成队列年龄、未决 grant 金额和 RSS。Linux 可用 perf，当前 macOS ARM64 用对应工具；不能把不同 CPU 的缓存行或时钟结论混用。

初始**待验证**目标：warm API Key + 两维本地 GCRA + funded reserve 的准入 p50 ≤ 1µs、p99 ≤ 5µs（不含读体、tokenizer、上游、外部身份和 refill）；附加分配 0；无 access 的 HTTP 回退目标 ≤1%，需交错重复测量排除噪声。目标达不到时报告实际瓶颈，不删除安全语义伪造成绩。

### 13.2 正确性不变量与故障注入

- GCRA 同时 burst 为 B+1、fractional rate 舍入、CAS 竞争重试上限、时间溢出、rate 参数不混用。
- rate slice 总容量不能忽略每个 lane 的“首个请求”；迁移不重复 burst；并发 block 不超总分配。
- 随机 reserve/refund/cancel 序列均满足 F 守恒、quanta 向上取整不低估费用、unknown 不被归还。
- 多 Key/多 node/多 project 的账户 grant 同时冻结；重复 refill/ACK 不重复发钱；旧 boot credits 永不复用。
- usage 重复/缺失/回退、隐藏 usage、同协议扩展、缓存写最坏费率和输出 cap 均有 fixture。
- producer Drop、队列满、consumer pop 未持久、writer 崩溃、中心提交结果未知、kill -9/重启/网络分区逐点测试。
- 内核/WASM 边界继续由 `scripts/check_shared_boundaries.py` 验证；不引入第二套 usage/定价实现。

## 14. 实施顺序与本次交付范围

| 顺序 | 交付 | 为什么先做 |
| --- | --- | --- |
| P0 | 准入微基准/分配计数、CPU 及 contention 基线 | 没有测量不决定 ArcSwap/原子/分片哪种最快 |
| P1 | immutable 快照、API Key fast plan、固定主体/状态句柄、内联 tickets、精确 GCRA | 先消除锁/分配/动态查找的无效工作，保持准入语义可测 |
| P2 | slot blocks、本地 token credits、中心 funded grants + lane slices、紧凑完成队列 | 把每请求中心 RTT 和热点共享写从默认路径拿掉 |
| P3 | fused trusted meter、批量结算/outbox、boot 隔离、暴露上限与故障恢复 | 能计费并明确异步崩溃契约；不能只做异步日志就上线 paid |
| P4 | 按基准选择 hot rate slices、多节点分配、自定义慢 Provider、durable_request | 只为确有需求付出公平性、利用率或一致性成本 |

实现已进入唯一共享请求引擎；接入、未实现能力和基准复现见 `access.md`。默认 `restai.toml` 未自动开启认证/计费。本文原始目标值不替代实际测试结果，尤其不代表已实现多节点协调或 durable_request 模式。

## 15. 参考与核对范围

用户附件：`Pasted text.txt`，本设计采用其“早期一次认证、共享状态、整数限流、异步结算”的方向，并在第 2 节修正不适合当前线程模型/资金契约的部分。

2026-10-17 核对的第一手资料：

- NGINX 官方 `limit_req` 源码：共享锁查找/更新与 PREACCESS 注册。
  `https://github.com/nginx/nginx/blob/master/src/http/modules/ngx_http_limit_req_module.c`
- NGINX 官方 `auth_request` / `limit_conn` / `realip` 文档及模块阶段（上一轮已核对）。
  `https://nginx.org/en/docs/http/ngx_http_auth_request_module.html`
  `https://nginx.org/en/docs/http/ngx_http_limit_conn_module.html`
  `https://nginx.org/en/docs/http/ngx_http_realip_module.html`
- ArcSwap 作者文档：load/load_full 的引用计数、Guard 槽限制、Cache 的性能与旧值保留；读取到 1.9.2 文档，不据此承诺项目已集成该版本。
  `https://docs.rs/arc-swap/1.9.2/arc_swap/docs/performance/index.html`
  `https://docs.rs/arc-swap/1.9.2/arc_swap/struct.ArcSwapAny.html`
  `https://docs.rs/arc-swap/1.9.2/arc_swap/cache/struct.Cache.html`
- Rust 标准库官方 atomic 源码：提供的原子类型 lock-free 不等于 wait-free，CAS weak 可伪失败、目标平台支持受限。
  `https://github.com/rust-lang/rust/blob/master/library/core/src/sync/atomic.rs`

项目依据：`docs/shared-kernel.md`、`docs/performance.md`、实际 `gateway_runtime`/CLI 源码。未引用第三方跑分作为本方案收益，没有使用实时供应商价格。
