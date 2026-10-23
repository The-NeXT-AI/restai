# JavaScript 插件优化：实现及前后配对实测

日期：2026-10-21，Asia/Shanghai。该文档补充原 moejs benchmark，不覆盖或替换旧成绩。

## 1. 本次已实现

1. **脚本代际直接持有编译产物引用**：安装时计算源码摘要并解析缓存；缓存命中的新 VM 不再哈希源码或查询全局索引。128 项索引改为可淘汰；活跃代际自己的产物不受索引淘汰影响。新增超过 128 代及活跃代际被索引淘汰后的回归测试。
2. **标准库/loader 预构建**：标准库模块描述、别名 resolver 与桥接模块的 Program 引用只准备一次，内部 JS shim 每个固定调用点持有自己的缓存引用。具体模块仍在当前 VM 内惰性初始化，未共享可变 JS global/closure。
3. **不可变配置预计算**：配置通过 Arc 共享；网络策略和解析后的 origins 按脚本代际准备；process 的授权环境/平台信息在安装时准备。网络次数、并发、文件操作及取消计数仍每会话独立。
4. **context 直接 Serde 桥接**：投影在安装时准备；inline 序列化借用 view，isolated 只复制被选字段到拥有所有权的 typed snapshot，不再经过完整中间 JSON DOM。保留每次新快照、动态 billing/phase、JS 修改不写回 Rust，以及 serde_json 两种 Map 实现的键顺序。
5. **调用路径减分配**：内部 group/method 改用静态标识，移除每次两个 String 分配；inline 直接调用已有 session；isolated dispatch 使用泛型 future，少一层 BoxFuture。没有重写 actor，也没有变更默认线程数/有界队列/清理保留槽。
6. **bridge 局部优化**：数字预算长度使用不分配字符串的 Display 计数，保持原预算语义；小对象结果键用 SmallVec，避免常见小对象的一次 Vec 分配。

未新增依赖或 unsafe。保留请求独立 runtime/context、state 合并预算、超时/interrupt、网络/文件授权、取消安全及默认 isolated。

### 明确保留的限制

- **没有声称实现可回收 bytecode**：runtime crate 禁止 unsafe，rquickjs 的安全 Bundle loader 需要 static bytecode。累计 16 MiB bytecode 仍保留到进程退出；索引淘汰不返还该预算。预算耗尽的新脚本仍需源码编译。每产物元数据另计，不是整个进程 RSS 上限。
- **没有实现跨请求可变 VM 池、完整惰性对象桥接、raw/patch filter 新 API、executor 驻留会话重构或精确阶段 profiler**。这些仍需独立设计/验证，不能从本次结果推断收益。
- 用户 hook 仍动态查找；没有把用户函数永久缓存而破坏运行时替换方法的语义。

## 2. 发现退化后撤回的尝试

曾把字符串转义预算改为单趟逐字节计数。预检发现 256 KiB no-op 请求/context 由约 60–80 µs 增至 310–330 µs，已恢复原有 memchr/向量化友好实现。最终测试与表格使用回退后的二进制；不把“单趟遍历”当作必然加速。

## 3. 形式与可比较性

- 使用原先相同的 10 个插件、269 个 fixture（46 个预期抛错）及同一个未修改的 Rust benchmark。
- 优化前二进制和 Go 二进制 SHA256 与之前保存的 provenance 一致；非 JS 生产源码与原 benchmark manifest 一致。只比较本批 JS 优化，不夹带不同协议/调度配置。
- Apple M1 Pro，8 逻辑 CPU，32 GiB；macOS ARM64；Rust 1.95.0；Go 1.26.9、PGO off。
- 同样 release profile 和 `--no-default-features --features javascript`。每场景 5 轮，目标 2 秒，优化前/后及 moejs 轮换顺序，串行运行；没有在计量时编译或跑本任务测试。
- **宿主 load average 19.39–51.24，远非独占 CPU**。小幅变化与尾延迟不能认定统计显著；保留所有异常慢样本，不挑最好一轮。
- 共 **100 组、21,734,735 次计时调用**；全部通过 fixture 预检及循环 shape/error 检查，无非预期错误。调用数包含预期抛错，不是 HTTP 成功请求数。
- 表格为各轮统计量中位数，不是合并样本；并发的 ns/op 是吞吐倒数，不当作单调用延迟。分位数、五轮 min–max 和 moejs 同批成绩见 summary.csv / results.json。

## 4. 核心插件套件：优化前后

耗时越低越好，吞吐越高越好。

| 场景 | 模式 | 优化前 | 优化后 | 变化 |
| --- | --- | ---: | ---: | ---: |
| 串行热调用 | inline | 26.847 µs | 25.554 µs | 耗时 -4.8% |
| 串行热调用 | isolated | 40.603 µs | 41.345 µs | 耗时 +1.8% |
| 8 worker 吞吐 | inline | 135,678/s | 141,067/s | 吞吐 +4.0% |
| 8 worker 吞吐 | isolated | 61,105/s | 63,029/s | 吞吐 +3.1% |
| 32 worker 吞吐 | inline | 114,580/s | 117,054/s | 吞吐 +2.2% |
| 32 worker 吞吐 | isolated | 67,920/s | 65,652/s | 吞吐 -3.3% |
| 每次新建 VM | inline | 929.958 µs | 811.092 µs | 耗时 -12.8% |
| 每次新建 VM | isolated | 1038.436 µs | 957.483 µs | 耗时 -7.8% |

**结论**：此批主要改善冷启动和小型 inline 调用的分配成本；默认 isolated 热路径没有一致改善，串行和 32 worker 中位数略降。不能宣称全场景性能提升，也没有追平 moejs。

同批 moejs 的串行均值为 6.438 µs，8 worker 为 533,821/s。前后两版仍有明显差距；不同批次后台负载不同，不能拿旧 moejs 数字替代本批对照来夸大相对分数。

## 5. 现有微基准辅助检查

每模式/构件 3 次完整执行，交替先后，每次保留原微基准内部 7 组样本；下表是这 3 次内部中位数的中位数，单位 µs。不是原始插件套件的单项归因 profiler。

| 场景 | 模式 | 优化前 | 优化后 |
| --- | --- | ---: | ---: |
| 32 B SSE no-op 热调用 | inline | 6.697 | 5.421 |
| 32 B SSE no-op 热调用 | isolated | 20.970 | 20.563 |
| 简单 no-op 首次调用 | inline | 289.207 | 262.106 |
| 简单 no-op 首次调用 | isolated | 271.869 | 237.922 |
| 256 KiB context no-op | inline | 68.424 | 64.933 |
| 256 KiB context no-op | isolated | 81.862 | 81.897 |
| 256 KiB request no-op | inline | 63.138 | 61.321 |
| 256 KiB request no-op | isolated | 79.090 | 79.297 |

大 request/context 的默认模式成本并未消除：本批仍是 eager 对象转换，不能描述成完整惰性/零拷贝实现。微基准中的调用线程 Rust allocation counter 不含 executor 线程和 QuickJS C 堆，不用于宣称全进程分配数。

## 6. 验证

- `cargo test --locked --workspace --all-features --lib --tests --no-fail-fast`：**788 passed，5 ignored，0 failed**。其中忽略项不是本批新增；未把 ignored 计为通过。
- JS 模块 all-features 定向测试：48 passed，含 7 项新增的缓存、桥接预算、context 快照和动态 hook 回归测试。
- gateway runtime all-features lib/tests Clippy `-D warnings`：通过。
- 无 JS feature 构建、共享边界/WASM 依赖图检查：通过。
- benchmark Python 测试：40 passed，包含新增三项配对驱动测试。
- 修改 Rust 文件的 rustfmt check、git diff --check：通过。

新增测试同时覆盖 `serde_json/preserve_order` 启用与关闭的构建；完整 workspace 测试包括 CLI reload、embed JS、WebSocket、取消和资源清理路径。

## 7. 复跑

优化前二进制保存在 `target/js-optimization-2026-10-21/before-moejs_bench`，原样保留。

```sh
cargo build --locked --release --target aarch64-apple-darwin \
  --no-default-features --features javascript --example moejs_bench --example javascript_bench
python3 scripts/benchmark_javascript_compare.py \
  --before target/js-optimization-2026-10-21/before-moejs_bench \
  --seconds 2 --rounds 5 --output target/js-optimization-rerun
```

输出目录必须不存在，脚本拒绝覆盖。旧插件下载/准备及 Go 构建方法沿用 moejs-benchmark.md。其他平台通过 `--after` / `--go-binary` 指定原生可执行文件。

原始结果、全部日志、前后 JS 源码快照、变更补丁、构件/source SHA256 和验证日志在 `docs/benchmarks/javascript-optimization-2026-10-21/`。归档不包含下载的 AGPL 测试插件；旧基准结果不变。
