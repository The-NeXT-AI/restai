# HTTPS 上游：有界自适应连接池

该模式为显式开启的 **worker-local、按上游 origin 计量的请求池调度**；不改变全局、路由、origin 的请求准入，也不通过重试 POST 或关闭 TLS 验证获得吞吐。默认配置仍使用此前的固定分片路径。

## 开启方式

以下是 CLI TOML 根级配置，放在 `[[routes]]` 等 table 之前：

```toml
upstream_pool_shards = 1
upstream_pool_max_shards = 16
upstream_pool_target_requests = 100
upstream_max_connecting = 16
```

| 配置 | 默认值 | 作用与范围 |
|---|---|---|
| `upstream_pool_shards` | `1` | 固定模式的池数量；自适应模式的起始可选池数量，1..=16 |
| `upstream_pool_max_shards` | 未配置 | 配置后启用自适应；起始数量..=16，每 worker 的独立 Client 数量上限 |
| `upstream_pool_target_requests` | `100` | 每池在途交换的扩容目标，1..=65536；不是 peer 的 HTTP/2 SETTINGS，也不是硬准入配额 |
| `upstream_max_connecting` | `16` | 每 worker 同代所有 Client/origin 共享的 DNS/TCP/TLS 建立并发限制，1..=256 |

嵌入式 `GatewayConfig` 具有同名字段：`upstream_pool_max_shards: Option<usize>` 和 `upstream_pool_target_requests: usize`。取消配置 `upstream_pool_max_shards`（嵌入式设为 `None`）即可回到固定模式。普通 HTTP 上游始终使用第一个池，不启用此调度。

## 实现与生命周期

1. **准备阶段**创建最多 `max_shards` 个独立 reqwest Client，统一加载 CA、统一 connector 并发限制；未使用的 Client 不主动建立连接。没有在请求/每个 token 的热路径构造 Client 或读取 CA。
2. 每个 worker 的相同 origin（scheme/host/有效端口）共用一个 `OriginPool`。路由和流式/非流式 URL 在准备时直接绑定该状态，热路径不解析 origin 字符串、不查全局表、不获取该表的锁。
3. 请求到来时，扫描当前已激活池，选择在途交换最少者；同等占用优先较低编号。当最小占用也达到目标，且未触及上限时，原子激活下一个池。扩容上限并发竞争使用 CAS，目标占用仅是估计，不是额外排队/拒绝机制。
4. 占用覆盖请求发送、等待头、整个响应 body。`PoolLease` 随 body 流移动：EOF、错误、取消、未消费响应被丢弃均释放；协议完成后的有界尾部 drain 继续持有占用，直到尾部结束或被取消/超时。
5. 兼容 reload 复用原池、origin 计数与已激活状态。连接超时、CA 内容、分片/上限/目标、建连上限变化会创建新的 transport；已有请求仍保有旧代际，不抢占长流。
6. 未启用自适应时没有新的选池计数原子、origin 热路径锁或额外排队；固定多池仍轮询，默认单池仍直接使用首个 Client。流包装也用于默认路径，但没有额外堆分配或有效的 pool lease。

代码位于 `src/gateway_runtime/src/gateway/engine/transport.rs`，CLI 与嵌入式共用同一个请求引擎。没有把已注册的 TCP/TLS I/O 跨 reactor 迁移。

## 预算的准确含义

- **上限是独立连接池/Client 的数量，不是硬 socket/FD 上限。** reqwest 的单个 Client 可以持有多个 H1 连接，断连/重连、并发连接竞速也不等于“一池恰好一条 TLS”。真实连接数必须由上游观测，不能用配置推断。
- 每个 origin 最多使用这 `max_shards` 个 Client；多个 origin 复用同一组 Client，但分别计量负载。所有 worker 的 Client 数量、JS 独立 fetch、不同实例和不兼容 reload 代际不能算成同一个全局连接预算。
- 本版本不会读取或学习实际 peer SETTINGS，因此 `100` 是可配置的调度目标。若已确认上游每连接只有 32 个 H2 stream，可另测目标 `32`；这可能显著增加连接资源，不保证小请求更快。
- 激活状态保留高水位，不做后台收缩或定时重建；已经空闲的物理连接由原有 90 秒 idle timeout 回收，Client/计数槽位保留。持续有少量并发时，已激活池仍可能被复用。
- 这是 **worker 内最少占用选择＋按该 worker 实际负载扩池**，不是跨 worker 共享活跃连接或在 worker 间迁移请求。它让较忙的 worker 不再固定卡在 4 个分片，但仍有每 worker 上限。
- 达到扩容上限后，仍使用原有有界请求准入、上游头超时和 reqwest/H2 自身的流名额等待；没有新增无界用户态队列，也不绕过服务商的连接/账户限制。

严格的实例级物理连接硬上限、跨 worker 统一池预算、peer SETTINGS 感知和闲置 Client 收缩尚未实现，不能将本版本宣传为具备这些能力。

## 验证与性能

单元测试覆盖：上限/错误配置、同 origin 多路由复用与不同 origin 隔离、最少占用选择、多线程扩容上限及计数归零、兼容/不兼容 reload、EOF/错误/取消释放、尾部 drain 持有、CA 轮换和共享 connector 限额。

同负载 HTTPS A/B 使用 `scripts/benchmark_adaptive_https.py`，复用既有 Go fixture、证书验证、语义检查、计量循环和错误排除规则。它同时显示优化前默认、优化前固定4池、优化后默认、自适应及 agentgateway，避免只比较改变资源预算后的最好分数。实测及失败/退化项见 [自适应池 HTTPS benchmark](adaptive-https-benchmark.md)。
