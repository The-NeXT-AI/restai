# QuickJS 输出独占移交：可验证的数据复用与对标进展

> 后续正则优化、完整对标与最新采样见 [QuickJS RegExp优化进展](javascript-quickjs-regexp-optimization.md)；本页历史成绩不改。

日期：2026-10-22（Asia/Shanghai）。**目标仍 active，原始套件尚未追平 moejs。** 本阶段只把经过证明的整根输入输出闭环接通，没有把大型JSON合成加速冒充原始269-case结果。

## 1. 实际实现

- 公开JSON request/response hook使用私有Rust结果类型；只有本次call的完整根节点通过原生属性/后代/原型/toJSON证明，才产生内部Original标记。JS不能伪造该标记；子树、外层Proxy、改动/getter/不安全原型均保守解码。
- 复用输入完整扫描得到的根JSON计量，逐值范围/深度已验证且源DOM不可变；在输出再次检查limit，之后仍检查result+state。-0改成+0必须退回实际解码，避免缓存计量错误。
- 等call-scoped JS根与身份表退出后，原输入Arc独占则移交准备后的DOM；仍被native JS loader持有则复制。保留1.0/-0转整数、f64规范化、整数索引键顺序；null/undefined仍走旧的原输入回退，不错误规范化。
- 新增的规范化和必要复制留在isolated JS worker，不转移到网络reactor。普通替换结果保持旧call_owned行为：原始纯Rust输入随结果返回由调用方析构；没有延后到未计时后台，没有额外deallocation线程或池。
- 小/普通/替换输出不经额外type-erased Box；仅完整根标记使用有TypeId校验的安全Any下转型。未新增unsafe、未改C/FFI、未改默认worker数/隔离/预算/原始语料。

这不是整个请求O(1)：输入clone/map整理/验证仍保留，数值/键顺序规范化仍需遍历。它消除了符合条件时的第二次整树拥有化重建和字符串复制；不是所有结果和子树都能零复制。

## 2. 原始套件：最终同批三轮

串行/冷实例单位µs，越低越好；并发单位calls/s，越高越好，不将吞吐倒数当请求延迟。

| 场景 | 模式 | before | after | 变化 | moejs | 相对moejs |
|---|---|---:|---:|---:|---:|---:|
| suite/1 | inline | 20.218 | 20.424 | +1.0% | 6.538 | 3.12×耗时 |
| suite/1 | isolated | 30.631 | 30.806 | +0.6% | 6.538 | 4.71×耗时 |
| parallel/8 | inline | 194,021.484 | 181,455.744 | -6.5% | 519,270.000 | 34.9%吞吐 |
| parallel/8 | isolated | 78,938.068 | 82,537.377 | +4.6% | 519,270.000 | 15.9%吞吐 |
| parallel/32 | inline | 196,541.317 | 193,173.816 | -1.7% | 532,338.000 | 36.3%吞吐 |
| parallel/32 | isolated | 98,524.770 | 99,129.049 | +0.6% | 532,338.000 | 18.6%吞吐 |
| cold/1 | inline | 776.895 | 638.890 | -17.8% | 41.786 | 15.29×耗时 |
| cold/1 | isolated | 689.682 | 686.226 | -0.5% | 41.786 | 16.42×耗时 |

**没有原始套件全面提速。** 热调用基本不变，8-worker inline下降约6.5%，完整慢轮保留；isolated并发已恢复前版基线附近。冷实例混有慢轮，不能用中位数下降宣称冷初始化已改善。

共60组、16,271,825次计时调用。各Rust进程先验证269 cases/46 expected throws。每组2秒、三轮轮换/反转顺序，期间本任务无构建测试并跑。预设起跑门控：两次相隔10秒的一分钟负载<=12（最多等120秒）。运行负载范围 8.68–31.39，非独占桌面，未做显著性检验。

### 所有原始轮次

| 场景 | 实现 | r1 | r2 | r3 |
|---|---|---:|---:|---:|
| suite/1 | before-inline | 20.218 | 20.325 | 20.209 |
| suite/1 | after-inline | 20.466 | 20.134 | 20.424 |
| suite/1 | before-isolated | 30.631 | 30.992 | 29.974 |
| suite/1 | after-isolated | 30.806 | 30.612 | 30.915 |
| suite/1 | moejs | 6.539 | 6.538 | 6.463 |
| parallel/8 | before-inline | 194,021.484 | 182,044.377 | 194,723.417 |
| parallel/8 | after-inline | 180,504.734 | 181,455.744 | 194,997.670 |
| parallel/8 | before-isolated | 85,319.568 | 73,449.678 | 78,938.068 |
| parallel/8 | after-isolated | 83,272.011 | 81,124.312 | 82,537.377 |
| parallel/8 | moejs | 517,093.000 | 519,270.000 | 521,288.000 |
| parallel/32 | before-inline | 197,380.949 | 196,541.317 | 191,661.021 |
| parallel/32 | after-inline | 186,974.203 | 193,173.816 | 205,533.135 |
| parallel/32 | before-isolated | 102,465.299 | 98,524.770 | 96,280.424 |
| parallel/32 | after-isolated | 101,143.239 | 99,129.049 | 98,613.154 |
| parallel/32 | moejs | 504,870.000 | 543,389.000 | 532,338.000 |
| cold/1 | before-inline | 639.078 | 788.691 | 776.895 |
| cold/1 | after-inline | 634.602 | 638.890 | 791.199 |
| cold/1 | before-isolated | 684.124 | 689.682 | 763.208 |
| cold/1 | after-isolated | 686.226 | 1,382.403 | 664.265 |
| cold/1 | moejs | 41.609 | 41.786 | 43.334 |

## 3. 大型JSON公开Filter合成组

512 messages，含相同输入clone、准备、调度、JS、最终拥有化输出；三轮每case1秒；**不是moejs原始语料，没有Go comparator**。

| 操作 | 模式 | before µs | after µs | 变化 |
|---|---|---:|---:|---:|
| unread | inline | 237.835 | 237.185 | -0.3% |
| unread | isolated | 248.255 | 249.260 | +0.4% |
| read_model | inline | 239.110 | 237.881 | -0.5% |
| read_model | isolated | 249.795 | 248.293 | -0.6% |
| read_one | inline | 255.976 | 261.334 | +2.1% |
| read_one | isolated | 286.318 | 273.807 | -4.4% |
| echo | inline | 474.574 | 255.866 | -46.1% |
| echo | isolated | 499.014 | 284.577 | -43.0% |
| edit_model | inline | 472.665 | 478.208 | +1.2% |
| edit_model | isolated | 485.825 | 502.265 | +3.4% |
| wrap_subtree | inline | 473.586 | 471.771 | -0.4% |
| wrap_subtree | isolated | 484.379 | 488.090 | +0.8% |

整树echo在两模式都有明确局部收益，其他case不宜按同样倍数宣传。修改顶层/包装返回子树仍走旧的拥有化visitor，完整闭环尚未覆盖。

## 4. 实验修正与验证

- 初版把普通替换结果的原始输入析构也搬到4条JS worker，实测isolated并发约下降13%。完整源码、构件哈希和三轮在all-drop-on-worker；它不是最终构件。最终恢复该纯Rust析构的原有位置，但新规范化/必要复制始终在JS worker。
- 最终workspace all-features lib/tests：**833 passed、0 failed、6 ignored**；默认map JS：**90 passed、0 failed、1 ignored**；all-features JS共**93 passed**。严格Clippy通过；无JS构建与WASM/shared边界在本阶段通过。
- 公开Filter inline/isolated均验证了大字符串实际分配地址复用；保留JS输入时地址不同，调用方修改输出不影响随后JS读取或原来的负零。宽数组Vec地址也复用，且无需展开元素。
- 读后原样返回、整数键顺序、浮点/安全整数/极小数、控制字符/NUL/Unicode、精确输出限额、-0到+0计量回退、toJSON只调用一次、null/undefined原输入表示、result+state、取消/保留/cleanup均有回归。
- 最终release在两模式均单独完成269/46原始全验证，计时每进程再次验证。C/FFI逐字节未改，前阶段sanitizer、实际bindgen和布局证据仍对相同C实现有效；没有冒称本阶段改变C后重新生成。
- 一次追加边界测试的脚本因文本匹配失败，未写入文件；之后修正匹配并完成最终完整复测，原始日志/记录保留。未运行完整test262、跨平台真机、LSan。

## 5. 固定来源与证据

moejs pin为648ef97a3a4cdfbfcc070d4f351e9be6a7a1eb11。557个Git blobs再次校验，269 cases/46 throws/10 plugins及shim未改；不复制moejs实现。仍是两套宿主集成路径，不是纯解释器：moejs原适配器native helpers/shared frozen intrinsics/MemoryLimit默认项与restai不同。默认isolated4条worker、完整隔离/超时/预算保持；cold是编译预热后新VM+call+close，无VM池。

归档：docs/benchmarks/quickjs-output-ownership-2026-10-22/。baseline-source、final-source、changes.patch、freeze-audit、paired-final、public-filter-final、validation-evidence、completion-audit均保留。before是前一原生容器阶段最终版的独立副本，构建target与after隔离。计时后608份冻结源码再校验一致；第三方AGPL插件仍只在ignored target，没有归档。

## 6. 下一步

原始套件热调用仍约3.1倍、默认isolated约4.7倍于moejs，尚未验收。下一步从采样命中的RegExp flags路径减少重复Atom查找和原生getter回调：仅在真实RegExp、无实例覆盖、原型getter都仍是正确原生函数时直接读取内部flags，任何自定义getter/Proxy/原型变更均退回原路径。该项尚未实现或计入本报告成绩。
