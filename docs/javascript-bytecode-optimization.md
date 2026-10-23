# QuickJS 可信字节码优化与对标结果

> 后续原生容器阶段见 [原生容器优化进展](javascript-quickjs-container-optimization.md)；本页成绩保持为历史阶段数据。

日期：2026-10-22（Asia/Shanghai）。**目标仍在进行，未达到 moejs 性能。** 本轮正式成绩仅来自 packed 版本的 `paired-final` / `public-filter-final`，不混合实验快轮。

## 1. 保留与撤回

- 保留：自编译可信字节码预存 Atom 操作数位置，装载/销毁不再全指令扫描；索引表位于函数分配尾部，计入 VM 堆，函数头仍为 136 字节且原字段偏移不变。分步加载只释放已拥有的 Atom；普通旧格式继续支持。
- 保留：checksum 四 word 等价批处理，原多项式、尾部、源码及调试信息均保留，没有跳过校验或共享 mutable realm。
- 撤回：强 shape 属性读取缓存会延长 prototype/Symbol 生命周期；弱 slot hint 虽通过测试，筛查收益不可靠。最终无读取缓存。
- 撤回：allocator usable-size 缓存增加 VM 空间且并发收益不可靠；最终仍使用系统真实 usable size，无该缓存。

## 2. 原始 269-case 套件，三轮中位数

串行/冷实例：µs，越低越好。并发：calls/s，越高越好（不是单请求延迟）。

| 场景 | 模式 | before | after | 变化 | moejs | after / moejs |
|---|---|---:|---:|---:|---:|---:|
| suite/1 | inline | 20.080 | 20.486 | +2.0% | 6.737 | 3.04× 耗时 |
| suite/1 | isolated | 30.328 | 32.035 | +5.6% | 6.737 | 4.76× 耗时 |
| parallel/8 | inline | 162,848.778 | 180,406.978 | +10.8% | 494,753.000 | 36.5% 吞吐 |
| parallel/8 | isolated | 73,982.648 | 73,808.520 | -0.2% | 494,753.000 | 14.9% 吞吐 |
| parallel/32 | inline | 185,449.966 | 176,622.183 | -4.8% | 442,507.000 | 39.9% 吞吐 |
| parallel/32 | isolated | 95,914.495 | 98,231.185 | +2.4% | 442,507.000 | 22.2% 吞吐 |
| cold/1 | inline | 783.812 | 625.050 | -20.3% | 41.230 | 15.16× 耗时 |
| cold/1 | isolated | 810.720 | 672.785 | -17.0% | 41.230 | 16.32× 耗时 |

**结论：冷实例明显改善，但热调用未改善，32 worker inline 吞吐中位数下降约 4.8%。** 不能用冷启动的收益代替整体达标。8 worker 吞吐波动较大，不能视为确定稳定收益。

共 60 组、15,685,505 次计时调用。各 Rust 进程先验证 269 cases/46 expected throws。每组目标 2 秒、三轮轮换/反转顺序，未与本任务构建/测试并跑。桌面非独占，1 分钟 load average 范围 3.60–36.98；未进行显著性检验。

### 全部轮次（不筛慢轮）

| 场景 | 实现 | r1 | r2 | r3 |
|---|---|---:|---:|---:|
| suite/1 | before-inline | 20.080 | 20.046 | 23.316 |
| suite/1 | after-inline | 20.262 | 20.486 | 22.039 |
| suite/1 | before-isolated | 30.178 | 30.328 | 33.702 |
| suite/1 | after-isolated | 32.035 | 28.690 | 37.205 |
| suite/1 | moejs | 6.538 | 6.737 | 7.439 |
| parallel/8 | before-inline | 188,483.549 | 151,056.293 | 162,848.778 |
| parallel/8 | after-inline | 180,406.978 | 175,929.051 | 187,776.567 |
| parallel/8 | before-isolated | 73,982.648 | 72,556.937 | 83,546.914 |
| parallel/8 | after-isolated | 76,862.346 | 72,522.314 | 73,808.520 |
| parallel/8 | moejs | 373,647.000 | 494,753.000 | 534,624.000 |
| parallel/32 | before-inline | 184,784.407 | 185,449.966 | 193,824.273 |
| parallel/32 | after-inline | 181,180.426 | 176,622.183 | 174,199.885 |
| parallel/32 | before-isolated | 75,675.362 | 95,914.495 | 98,371.803 |
| parallel/32 | after-isolated | 98,231.185 | 98,242.102 | 78,790.348 |
| parallel/32 | moejs | 442,507.000 | 391,208.000 | 510,083.000 |
| cold/1 | before-inline | 946.278 | 783.812 | 760.599 |
| cold/1 | after-inline | 620.922 | 627.120 | 625.050 |
| cold/1 | before-isolated | 810.720 | 806.394 | 897.664 |
| cold/1 | after-isolated | 663.504 | 672.785 | 677.231 |
| cold/1 | moejs | 41.487 | 40.653 | 41.230 |

## 3. 公开 Filter 大 JSON 合成组

512 messages，三轮每 case 1 秒，含输入 clone、整理与最终输出拥有化；不是原始 moejs 语料，**没有 Go comparator**。全部轮次在 public-filter-final，不据此宣称对标。

| 操作 | 模式 | before µs | after µs | 变化 |
|---|---|---:|---:|---:|
| unread | inline | 236.345 | 238.731 | +1.0% |
| unread | isolated | 261.021 | 255.020 | -2.3% |
| read_model | inline | 237.255 | 237.200 | -0.0% |
| read_model | isolated | 255.552 | 247.756 | -3.1% |
| read_one | inline | 256.335 | 253.809 | -1.0% |
| read_one | isolated | 274.213 | 265.933 | -3.0% |
| echo | inline | 481.216 | 479.030 | -0.5% |
| echo | isolated | 489.783 | 490.229 | +0.1% |
| edit_model | inline | 498.721 | 503.104 | +0.9% |
| edit_model | isolated | 504.785 | 512.799 | +1.6% |
| wrap_subtree | inline | 511.582 | 508.987 | -0.5% |
| wrap_subtree | isolated | 506.954 | 513.629 | +1.3% |

## 4. 验证

- packed 最终工作区：826 passed、0 failed、6 ignored；JS all-features：86 passed、0 failed、1 ignored；默认 map：83 passed、0 failed、1 ignored。
- ASan/UBSan、严格 Clippy、无 JS 构建、WASM/shared boundaries、独立下游消费端、45 项 Python benchmark tests、修改 Rust 文件格式检查均通过。
- 在 target 隔离副本实际运行 bindgen + update-bindings 生成（不是仅开 feature 使用 bundled bindings），最终 packed C 同步并再次生成成功。
- 原 workspace 中途发生 reload CLI 端口占用失败，失败日志保留；单独复验13/13、完整复验826/826，packed 再完整复验同样通过。未改无关 reload 代码。
- 未运行完整 test262、跨平台真机、LSan；sanitizer 不是内存安全证明。

## 5. 固定版本与证据

- moejs 固定 commit：648ef97a3a4cdfbfcc070d4f351e9be6a7a1eb11，557 个 Git blobs 再校验；269 原始 cases、46 expected throws、10 plugins 和 shim/harness 未改。
- before/after 独立 target；最终 after SHA256：e9c93f1f4454af0d2299f15a5c6c792cd417a7684a0715994d910f1301424b06。计时后全量 final-source.json 再校验一致。
- 宿主集成路径比较，不是纯解释器：restai 公开 Filter、clone/context/预算/隔离调度仍保留；moejs 原适配器 native Go helpers/shared frozen intrinsics/默认 MemoryLimit 不同。cold 是编译缓存预热后新 VM+call+close，无 VM 池。
- 归档：docs/benchmarks/quickjs-read-cache-2026-10-22/。baseline-source.tar.gz、final-source.tar.gz、changes.patch、freeze-audit.json、paired-final、public-filter-final 是本轮主证据。header-growth 保留上一版结果；各 *-probe 是筛查，不混入正式成绩。
- cpu-suite.txt / cpu-cold.txt 是有符号诊断采样，只用于定位，非正式计时；function-layout-proof.json 记录编译器实际布局。validation-evidence.tar.gz 保留所有构建、测试与失败日志。

## 6. 继续推进

下一轮重点是匹配 moejs 的常量开销容器占位符，首次需要 own properties 时只展开一层，避免预建所有惰性槽。必须覆盖 get/set/define/delete/keys/descriptors/Array/GC/OOM，并保留隔离、超时、堆及 host 预算。热调用仍约为 moejs 的 3–5 倍，冷实例约15–16倍；**此报告不表示完成整体目标**。
