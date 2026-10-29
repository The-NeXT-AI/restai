# 路由绑定性能与验证（2026-10-25）

## 范围与环境

MacBookPro18,3，Apple arm64，8 核，32 GiB；macOS 27.0.1；Rust 1.95.0。CLI release 使用 `--no-default-features --features protocols`、2 worker、原有 loopback Go fixture/loadgen。正式 benchmark 串行运行，不与编译/回归并行。

三组独立进程：`before` 为修改前冻结二进制（包含任务开始时用户原有未提交修改）；`legacy` 为新二进制但不启用绑定；`binding` 启用严格全局 LRU + API Key/model 绑定。三组认证、候选与请求体一致。完整 body drain，不用返回缓存、不重试上游来提高 RPS。HTTP 测量固定为一个 API Key + 一个 model 的热点请求，两候选共享相同 mock origin 以固定网络条件；真正双上游的行为由独立端到端用例验证。它不代表高基数 HTTP 冷流量。

每场景 3 轮、每轮预热 0.3 秒、正式 2 秒；并发 1/32。轮次轮换/反转顺序。闭环 HTTP/1.1，存在 coordinated omission 限制；P99 是各轮 P99 的中位数，不是合并全部请求后的 P99。

## 1. 完整 HTTP 结果

每格为 **RPS / P99 ms**，3 轮中位数。初轮的异常/回退样本不删除。

| 场景 | 并发 | before | legacy | binding |
|---|---:|---:|---:|---:|
| JSON 直通 | 1 | 6,834 / 0.232 | 6,802 / 0.240 | 6,719 / 0.264 |
| JSON 直通 | 32 | 33,495 / 1.866 | 27,050 / 2.243 | 33,687 / 1.745 |
| JSON 转换 | 1 | 6,704 / 0.226 | 6,718 / 0.224 | 6,693 / 0.228 |
| JSON 转换 | 32 | 32,729 / 1.787 | 32,702 / 1.847 | 32,553 / 1.816 |
| SSE 直通 | 1 | 5,872 / 0.241 | 5,843 / 0.243 | 5,884 / 0.237 |
| SSE 直通 | 32 | 29,513 / 2.273 | 30,122 / 1.957 | 30,523 / 1.867 |
| SSE 转换 | 1 | 5,080 / 0.272 | 5,067 / 0.288 | 5,076 / 0.284 |
| SSE 转换 | 32 | 26,394 / 2.241 | 26,468 / 1.994 | 26,377 / 2.048 |

CPU/请求与 RSS 同样保存在原始 JSON：启用绑定的 RSS 包含 SQLite、索引和相关线程，不能把只访问一个 Key 的 RSS 当作缓存填满 10 万条时的内存上限。单并发 JSON 直通 P99 从 0.232 ms 增加到 0.264 ms，明确保留开销；不能宣称“所有路径零退化”。

### JSON 直通独立复测

初轮 legacy 的并发 32 吞吐在 26,800～33,580 RPS，三轮中位数明显低于 before。追加独立 5 轮、每轮 3 秒、仅并发 32 的复测，不替换原始数据：

| 组 | RPS 中位数 [min–max] | P99 ms 中位数 |
|---|---:|---:|
| before | 33,854 [33,272–34,572] | 1.682 |
| binding | 34,154 [33,018–34,701] | 1.628 |
| legacy | 34,213 [33,170–34,552] | 1.633 |

复测未复现持续的 legacy 吞吐回归；这不是严格证明系统噪声是唯一原因，也不消除初轮记录。报告不把 mock 网络端到端差异全部归因于缓存 CPU。

## 2. 缓存组件：相同哈希器对照与快速哈希参考

容量 1,024 / 100,000；1/2/4/8 线程；hot/uniform/skewed/churn；每线程 150,000 次；各 3 轮，共 288 条测量。延迟每 64 次操作采样一次，但 **每次缓存访问都更新真实时间和精确 LRU**，采样仅用于 benchmark 计时。

- `compact`：紧凑 64 字节节点、索引哈希表、锁外 std RandomState 哈希。
- `reference`：通用 `lru::LruCache`，同样使用 std RandomState，同样写真实时间。
- `reference_fast_hash`：通用 LRU 的默认快速哈希配置。不能把不同哈希配置的差异单独归因于数据布局。
- churn 每次访问新 Key，包含淘汰和插入，不包含数据库；compact 的 miss 查询与发布是两个临界区，反映实际接口成本。

以下为 10 万容量时各轮 **百万操作/秒中位数**：

| 负载 | 线程 | compact | reference（同哈希器） | reference_fast_hash |
|---|---:|---:|---:|---:|
| hot | 1 | 16.73 | 22.93 | 26.82 |
| hot | 8 | 7.56 | 9.40 | 11.30 |
| uniform | 1 | 9.26 | 6.24 | 15.56 |
| uniform | 8 | 3.67 | 3.09 | 4.20 |
| skewed | 1 | 13.44 | 11.53 | 21.10 |
| skewed | 8 | 6.07 | 5.74 | 8.42 |
| churn | 1 | 11.23 | 4.17 | 11.76 |
| churn | 8 | 2.91 | 1.90 | 3.36 |

结论有边界：紧凑结构在大工作集随机访问和持续淘汰中优于同哈希器参考；纯热点并不更快。8 线程没有线性扩展，严格全局 LRU 的互斥竞争仍存在。不能据此宣称自定义缓存全面优于通用库。P99/P99.9、全部轮次和容量见 component.json/summary.json。

节点大小断言为 64 字节；它不包含哈希索引、预留容量、分配器、实例共享状态或数据库页缓存。纳秒数受本机时钟粒度与调度影响，不作为稳定 CI 墙钟阈值。

第一轮探索测量使用不同哈希器和较短操作数，且可能与编译/回归重叠，只作校准，不纳入正式结论；保存在 component-exploratory.json。

## 3. 持久化与完整路由组件

每阶段 1,000 次，严格 LRU 容量 64；SQLite WAL + FULL；创建阶段全新 Key，evicted_read 阶段循环恢复已被淘汰的绑定，warm 阶段重复命中同 Key。包含模型定位、绑定解析、deployment 准入和许可释放，不包含 HTTP/TLS。

| 阶段 | 操作/秒 | P50 μs | P99 μs |
|---|---:|---:|---:|
| create | 11,142 | 73.709 | 287.458 |
| evicted_read | 116,377 | 8.208 | 13.125 |
| warm | 4,286,492 | 0.208 | 0.250 |

这是单次串行存储组件样本，不是多租户批量写入上限；FULL 是 SQLite 配置级确认，不等于已经验证掉电、文件系统或硬件故障恢复。数据库操作不持有上游并发许可。

## 4. 验证

- 全工作区 `--all-features --all-targets`：975 项通过、9 项默认忽略、1 项已知基线失败被显式过滤；新增两个 ignored benchmark 已另行实际执行。
- 原始完整运行保留失败：`provider_http_failures_are_sanitized_and_never_retried`。同一用例在任务开始前源码快照中复现相同断言，属于已有上游错误展示实现与测试的矛盾；没有修改该用户实现或把完整测试描述为全绿。
- 全 feature 和 `--no-default-features` 的全 target Clippy（`-D warnings`）、全工作区格式、kernel/WASM 边界检查通过。
- 端到端覆盖认证、手动渠道、JSON/SSE、reload、完整实例重启、可信宿主身份、BYOK Key 隔离与数据库不含原始 Key。
- LRU 与通用参考做 10,000 步状态对照；每请求时间更新、MRU、并发创建、淘汰恢复、版本迁移和旧代写入拒绝有回归。
- 暖缓存以及暖绑定解析+目标准入有零新增堆分配断言；不代表完整 HTTP/JS/TLS 或冷插入零分配。
- HTTP 主测 + 复测：87 条正式记录、51 次语义检查、4,132,392 次请求，错误 0，全部验证每请求恰好一次上游调用。

## 5. 复现与证据

```sh
cargo clippy --offline --locked --workspace --all-features --all-targets -- -D warnings
cargo clippy --offline --locked --workspace --no-default-features --all-targets -- -D warnings
cargo test --offline --locked --workspace --all-features --all-targets -- --test-threads=1 --skip provider_http_failures_are_sanitized_and_never_retried
cargo fmt --all -- --check
python3 -B scripts/check_shared_boundaries.py

RESTAI_BINDING_BENCH_OUTPUT=/absolute/output/component.json RESTAI_BINDING_BENCH_OPS=150000   cargo test --offline --locked --release -p restai-gateway-runtime --features protocols --lib   governance::routing::binding_bench::compact_lru_benchmark -- --ignored --nocapture --test-threads=1
RESTAI_BINDING_STORE_BENCH_OUTPUT=/absolute/output/store.json   cargo test --offline --locked --release -p restai-gateway-runtime --features protocols --lib   governance::routing::binding_bench::durable_binding_benchmark -- --ignored --nocapture --test-threads=1

# Before 必须从 before-source.tar.gz 独立构建，不能拿 after 二进制改名。
go build -o /absolute/output/gateway-bench scripts/gateway_bench.go
python3 -B scripts/benchmark_routing_bindings.py   --baseline /absolute/before/restai --restai /absolute/after/restai   --bench /absolute/output/gateway-bench --output /absolute/new/http.json   --rounds 3 --duration 2 --concurrency 1,32 --workers 2
```

每次 HTTP 输出目录必须新建，脚本拒绝覆盖既有 artifacts。基线源快照依赖仓库中未修改的 vendor 路径和 lockfile，重建时需保留它们。原始数据与日志在 `docs/benchmarks/routing-bindings-2026-10-25/`，二进制保留在本机 `target/routing-binding-2026-10-25/{baseline,after}/`，角色与 SHA-256 见 binaries.json。

正式测量后仅将两个测试辅助方法的 `cfg(test)` 收窄为 `cfg(all(test, feature="protocol-openai"))`，修复纯核心测试构建的 dead_code lint；没有改变生产热路径。最终 release 二进制与实测构件 **SHA-256 完全一致**，结果见 final-binary-verification.json；实测源版本单独归档。

## 6. 未覆盖

没有 MSRV 1.88 真机编译、生产供应商缓存命中率、真实 TLS/H2、Linux/Windows 真机、开放流量尾延迟、长期 RSS/磁盘 soak、掉电恢复或跨节点协调验收。当前默认 SQLite actor 串行执行数据库查询和自然批次写入，未实现独立多读连接池；若冷 miss 成为瓶颈，应根据单独 profile 再扩展。未实现分片近似 LRU、JS 调度插件和远程管理重绑端点，不能将它们算作已交付。
