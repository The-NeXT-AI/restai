# API Key + model 上游绑定与严格 LRU

实现 owner 为 `src/gateway_runtime/src/governance/routing/`，CLI 与 embed 共用同一条执行链。未引用新策略的旧配置不访问绑定缓存或 SQLite。

## 行为

- 默认绑定键是认证主体（租户 + 凭据 ID）和公开模型的稳定 scope，不保存原始请求或聊天历史。
- 本地 access / Portal 使用认证后的主体 ID。单 Key 认证使用数据库盐保护的凭据摘要注册稳定编号，不按配置数组下标识别凭据。
- 相同公开模型在不同入口共享绑定，因此其 deployment 集合必须一致；模型之外还有显式 namespace 和认证模式隔离。
- 无默认绑定时才执行策略，确认权威存储没有记录后原子创建；每次成功持久化后才允许 dispatch。
- `x-restai-upstream: a` 仅选择已配置且被授权的逻辑 deployment，不接受任意 URL，不转发此请求头，不覆盖默认绑定。
- 手动请求命中已有缓存项时也更新时间及 MRU；若没有默认项，不因手动请求创建默认绑定。
- 短时并发/RPM/TPM不足不自动迁移。配置 `circuit_open` 后，后续请求可在熔断时迁移；已发送的请求从不自动重放。
- `deployment_invalid` 允许在目标移除、上游身份改变时版本化迁移。配置中的 Key 引用不变但实际 Key 轮换，也会改变上游身份。

## 配置

参考 `src/core/examples/routing-bindings.toml`。核心新增字段：

```toml
[routing.binding]
path = "state/routing-bindings.sqlite3"
namespace = "default"
capacity = 100000
queue_capacity = 1024
max_inflight_loads = 1024
max_waiters_per_key = 64
store_timeout_ms = 1000
batch_size = 64
manual_channel_header = "x-restai-upstream"

[[routing.policies]]
name = "key-model-sticky"
selector = "weighted"
binding = "api_key_model"
migrate_on = ["circuit_open", "deployment_invalid"]

[[routing.models]]
path = "/v1/chat/completions"
model = "chat-default"
deployments = ["a", "b"]
strategy = "key-model-sticky"
```

配置还需原有 `routes` 和 `routing.deployments`。`strategy` 仍兼容 `weighted / least_inflight / priority` 和旧 `DeploymentSelector` 名称。

固定渠道用命名策略：

```toml
[[routing.policies]]
name = "only-a"
selector = "fixed"
options = { deployment = "a" }
```

对应 model rule 设置 `strategy = "only-a"`。固定策略不允许 `binding` 或 `migrate_on`，也不接受手动选择其他渠道。

### Embed / HostManaged

SQLite 路径必须绝对，或由显式 `base_dir` 解析。纯 HostManaged 模式需要设置 `routing.binding.host_managed_identity = true`，并由经过认证的宿主在每个请求 extension 中注入：

```rust,ignore
request.extensions_mut().insert(restai_embed::RoutingIdentity {
    tenant_id: authenticated_tenant,
    credential_id: authenticated_credential,
});
```

缺失身份返回 401，不从不可信 HTTP 头或可变 metadata 推导主体。没有该显式配置时，HostManaged 不能启用绑定。

BYOK 沿用原有同协议/同 origin 限制；绑定身份额外混入上游用户凭据的带盐 HMAC，避免不同凭据混用本地绑定。数据库、日志不保存原始上游 Key。

## 严格 LRU 与时间

- 全实例一份精确 LRU，不按 worker 分片，不做 CLOCK、TinyLFU、采样更新时间或异步 touch。
- 每次已认证并完成模型解析的缓存命中，都在互斥临界区内读取实际单调时钟并写访问时间。并发访问按该临界区线性化。
- 已是 MRU 的节点只更新时间，不重复摘链。失败的推理请求仍算访问；认证失败、模型发现、token counting 不刷新推理绑定。
- 缓存节点为连续预分配数组，64 字节/节点（当前 64 位目标），哈希表仅保存整数节点索引。64 字节不包含索引、分配器和整体实例开销。
- 命中后只复制 16 字节绑定句柄，不克隆请求级 Arc、不创建 String、不调用插件、不访问数据库。
- 容量淘汰只删内存副本；下一次 miss 查询 SQLite 恢复渠道，不能把 miss 或数据库错误直接当成“从未绑定”。
- 访问时间仅在内存，不逐请求写数据库。重启后 LRU 顺序和历史访问时间不恢复，但默认渠道绑定恢复。
- `GatewayControl::binding_cache_status()` 返回 entries/capacity/hits/misses/evictions/node_bytes。hits/misses 是内部查找次数，含冷协调中的复查，不应不加区分地当成逻辑请求命中率。

## 冷路径和持久化

同 Key 的冷读取/创建/迁移通过有界 singleflight 协调；等待者恢复后各自更新时间。正常命中不获取 singleflight 锁。

SQLite 使用 bundled SQLite、WAL + `synchronous=FULL`，单个有界 actor 复用连接和 prepared statements，自然合批而不强制增加等待凑批。独立线程执行 PASSIVE checkpoint，不在正常请求线程中执行存储操作。

冷 future 独立装箱，避免把 SQL 消息和协调状态放入每个热请求的 future；命中路径本身无新增堆分配。持久化期间不持有上游并发/配额许可。选择归属时看只读可用性，最终发送仍以实际准入为准；若提交后容量因竞争耗尽，返回不可用而不是隐式重绑。

首次创建使用数据库唯一键，迁移使用版本 CAS。重载发布和持久化提交通过冷路径 generation gate 协调，旧代不得在新代发布后提交旧绑定。普通成功响应和旧请求完成事件不回写渠道。

超时可能表示操作仍在存储 actor 中完成，因此下一次冷请求重新查询权威存储，不用缓存缺失推断提交失败。队列/等待上限耗尽立即拒绝，不创建无界队列。

## 插件

新增 `RoutingStrategyFactory / RoutingStrategy / RoutingContext / RoutingCandidate / CandidateOrder`，通过 `Registry::register_strategy` 注册。工厂在 prepare 解析 options，策略返回最多 64 个、无重复的候选顺序。

新策略只看到授权候选；索引越界、重复、错误或 panic 失败关闭。插件是可信原生代码，必须有界且不阻塞，并不是隔离沙箱。内核仍统一执行权限、熔断、半开、并发、RPM、TPM和 origin 准入。

旧 selector 保持“起点 + 循环扫描”语义，不强制迁移 SDK。MCP 首轮使用绑定，后续轮次直接准入固定渠道，不在每轮重新触碰请求 LRU。普通独立 operation、原生 WS 保持既有边界。绑定不提供供应商状态 ID 的资源归属仓库；依赖 previous_response_id、conversation 等上游状态的流量应使用专用固定路由，不能把可迁移绑定当成跨账号状态恢复。

## 运维和限制

- 首版只支持单实例多 worker，本机数据库不是跨机器共享存储。没有隐式分片近似 LRU。持久化超时不取消已入队事务，最终实例释放时会等待存储线程排空；不承诺磁盘卡死时仍能满足固定退出时限。
- cache/store 容量、路径、namespace 和限额修改需要新实例；兼容 reload 复用状态。数据库路径不能与资金 journal、日志、报告文件或其已知别名相同。
- 实例持有旁路 `.binding-lock` 文件；第二实例拒绝打开相同路径。异常退出可能留下锁文件，核实旧实例已退出再人工移除。正常退出回收 actor 和锁文件。
- 新数据库/锁文件在 Unix 创建为 0600；既有文件权限和目录信任由管理员维护。不要在不可信目录、网络文件系统或不受控的路径别名上运行；硬链接数据库别名不构成多实例支持。
- LRU 内存有界不等于数据库绑定总量有界。持久化记录没有空闲 TTL，管理员需要监控数据库磁盘容量；当前未提供自动历史绑定清理和远程管理重绑端点。
- 不宣称上游 prompt cache 必然命中；本地绑定命中与上游 cached tokens 是两个指标。
- 严格全局 LRU 包含串行修改，不宣称多核线性扩展。benchmark 报告包含争用退化，不只列最好样本。

复现命令与测量结果见 `docs/routing-bindings-performance.md`。本地合成用例不代替 Linux/Windows、真实 TLS/H2、生产模型与长时压力验收。
