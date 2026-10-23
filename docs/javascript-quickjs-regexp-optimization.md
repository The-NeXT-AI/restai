# QuickJS RegExp原生快路径与对标结果

日期：2026-10-22（Asia/Shanghai）。**完整目标仍active，原始套件没有追平moejs。**

## 1. 实现与安全边界

- 仅真实RegExp、无实例flag覆盖、直接原型为当前realm的RegExp.prototype，且八个自有accessor仍是正确native getter和magic mask时，直接读取当前内部标志。逐次检查live属性，不跨JS调用保留property指针，不缓存flags值；RegExp.compile仍正确。其他情况保留顺序Get/ToBoolean和异常传播。
- Runtime只持有8个固定字符串Atom，平衡释放；generic路径也避免6次字符串转Atom。不缓存用户对象或共享可变intrinsics，不改默认4条JS worker、隔离、超时和预算。Runtime请求大小496→528字节，新32字节由原allocator计量；JSObject72、JSProperty16、JSFunctionBytecode136字节不变。
- 新增全Context低内存测试发现旧缺陷：JS_NewContextRaw已将Context加入GC链表，class_proto分配失败却直接释放，后续GC访问悬空节点。修改前引擎同一测试也由ASan复现，补上remove_gc_object修复。422个限额点及失败后同Runtime重新创建realm通过；没有放宽限制。
- 首次新增跨realm测试有脚本语法错误；修正后重跑。所有失败日志（含baseline-oom-reproducer、sanitizer-first-failure、sanitizer-oom-failure）保留。

## 2. 原始269-case套件，同批三轮

串行与冷实例单位µs，越低越好；并发单位calls/s，越高越好，吞吐倒数不是请求延迟。

| 场景 | 模式 | before | after | 变化 | moejs | 相对moejs |
|---|---|---:|---:|---:|---:|---:|
| suite/1 | inline | 20.971 | 20.630 | -1.6% | 6.567 | 3.14×耗时 |
| suite/1 | isolated | 34.506 | 35.386 | +2.6% | 6.567 | 5.39×耗时 |
| parallel/8 | inline | 146,996.965 | 151,258.848 | +2.9% | 414,668.000 | 36.5%吞吐 |
| parallel/8 | isolated | 71,167.836 | 71,272.441 | +0.1% | 414,668.000 | 17.2%吞吐 |
| parallel/32 | inline | 152,394.896 | 157,354.758 | +3.3% | 419,994.000 | 37.5%吞吐 |
| parallel/32 | isolated | 82,155.932 | 88,101.796 | +7.2% | 419,994.000 | 21.0%吞吐 |
| cold/1 | inline | 695.579 | 706.850 | +1.6% | 45.260 | 15.62×耗时 |
| cold/1 | isolated | 772.918 | 780.596 | +1.0% | 45.260 | 17.25×耗时 |

**没有全面提速或达标。** inline热调用约降1.6%，isolated反而约升2.5%；冷实例两模式约慢1–2%。并发部分中位数提高，不忽略其它退化，不宣称统计显著。

60组共13,537,423次计时调用，每进程先验证269 cases/46 throws。两次相隔10秒的一分钟负载<=12起跑门控通过；运行负载范围8.18–48.63。轮换/反转顺序，源码和构件冻结，无本任务构建测试并跑；桌面非独占。

### 全部轮次，无删选

| 场景 | 实现 | r1 | r2 | r3 |
|---|---|---:|---:|---:|
| suite/1 | before-inline | 20.971 | 21.399 | 20.723 |
| suite/1 | after-inline | 20.677 | 20.630 | 20.348 |
| suite/1 | before-isolated | 34.506 | 34.786 | 34.409 |
| suite/1 | after-isolated | 34.909 | 35.392 | 35.386 |
| suite/1 | moejs | 6.512 | 6.609 | 6.567 |
| parallel/8 | before-inline | 146,996.965 | 138,224.555 | 150,885.849 |
| parallel/8 | after-inline | 151,258.848 | 160,755.039 | 150,590.844 |
| parallel/8 | before-isolated | 71,167.836 | 73,007.386 | 70,494.629 |
| parallel/8 | after-isolated | 67,058.135 | 71,883.370 | 71,272.441 |
| parallel/8 | moejs | 387,381.000 | 422,157.000 | 414,668.000 |
| parallel/32 | before-inline | 152,394.896 | 140,281.696 | 154,272.215 |
| parallel/32 | after-inline | 157,354.758 | 141,312.253 | 171,204.541 |
| parallel/32 | before-isolated | 84,657.751 | 82,155.932 | 79,795.303 |
| parallel/32 | after-isolated | 90,376.093 | 72,251.656 | 88,101.796 |
| parallel/32 | moejs | 422,833.000 | 359,747.000 | 419,994.000 |
| cold/1 | before-inline | 665.546 | 1,080.561 | 695.579 |
| cold/1 | after-inline | 695.751 | 788.847 | 706.850 |
| cold/1 | before-isolated | 731.894 | 772.918 | 785.739 |
| cold/1 | after-isolated | 780.596 | 787.797 | 769.477 |
| cold/1 | moejs | 45.186 | 46.770 | 45.260 |

## 3. 定向正则诊断，不是原始语料

独立C驱动JS循环，每case每轮100万次，三轮；没有Go comparator或生产宿主预算。before全部先于after，未轮换；own-getter的547.188ns慢轮保留。只能定位局部收益，不替代原始套件结论。

| 路径 | before ns/op | after ns/op | 变化 |
|---|---:|---:|---:|
| native | 322.322 | 124.674 | -61.3% |
| own-getter | 341.425 | 319.535 | -6.4% |
| generic | 228.004 | 164.185 | -28.0% |

原生循环约快61%，支持保留这个受保护的小优化；它的整套占比不足以消除约3倍差距。

## 4. 大JSON公开Filter回归，非原始语料

512 messages，包含同样clone/准备/调度/JS/输出拥有化，三轮每case1秒，无Go comparator。单位µs。两端已含上一阶段整根独占移交，不能重复计算此前echo约43–46%的收益。

| 操作 | 模式 | before | after | 变化 |
|---|---|---:|---:|---:|
| unread | inline | 258.278 | 245.019 | -5.1% |
| unread | isolated | 288.875 | 280.429 | -2.9% |
| read_model | inline | 259.572 | 246.606 | -5.0% |
| read_model | isolated | 319.674 | 290.531 | -9.1% |
| read_one | inline | 285.896 | 270.378 | -5.4% |
| read_one | isolated | 298.822 | 299.742 | +0.3% |
| echo | inline | 270.614 | 262.461 | -3.0% |
| echo | isolated | 288.553 | 297.963 | +3.3% |
| edit_model | inline | 558.067 | 521.841 | -6.5% |
| edit_model | isolated | 544.976 | 529.865 | -2.8% |
| wrap_subtree | inline | 529.450 | 523.390 | -1.1% |
| wrap_subtree | isolated | 542.738 | 616.929 | +13.7% |

## 5. 验证与证据

- workspace all-features lib/tests：**834 passed、0 failed、6 ignored**，49组；默认map JS：**91 passed、0 failed、1 ignored**；严格Clippy、无JS构建和WASM/shared边界通过。
- ASan/UBSan及对象/Atom泄漏断言通过。覆盖flag组合、named captures、实例/proto覆盖、native magic调换、删除继承、访问顺序/throw、重入/GC/前getter改变后字段或原型、Proxy/revoked proxy、subclass、自定义原型、跨realm及compile。
- 最终release两模式均验证269/46。实际update-bindings在独立副本重新生成并编译，通过；单独bindgen特性曾复用预生成绑定，日志如实保留。公开头文件/FFI签名未改，生成内容和编译器布局归档。
- 609份最终源码及生产构件计时后复核，全部失败/慢轮、源码tar、changes.patch与原始轮次保留。上游固定648ef97a3a4cdfbfcc070d4f351e9be6a7a1eb11的557 Git blobs复核；未改插件/shim、未复制moejs实现。AGPL插件仅在ignored target。
- runtime继续forbid(unsafe_code)，C/unsafe只在vendor；未运行完整test262、LSan或跨平台真机。

## 6. 最新采样与下一步，尚未计入收益

javascript-profile诊断构件独立保留符号，正式成绩无探针。CPU采样5秒；阶段值含探针/验证/初始化，不是纯函数时间，不能混入正式比较。

| 热调用阶段 | 诊断均值µs |
|---|---:|
| call.input | 4.246 |
| call.context | 1.140 |
| call.execute | 10.097 |
| call.output | 2.768 |

热栈仍见allocator/free/malloc_size、string_bytes扫描、Atom查找与解释器；冷栈见GC、模块/函数字节码读取、Atom构造、realm/函数表创建。idle worker的kevent或主线程join不能算执行热点；不同批样本绝对计数不当作精确占比。

后续优先降低字符串预算扫描、通用分配与Atom成本，并继续攻克输出子树移交和realm/模块创建；不是继续堆Proxy，也不靠关闭预算、增加worker、共享可变原型或VM池改口径。值为0的过时JS_READ_OBJ_ROM_DATA不等于已实现零复制。

归档：docs/benchmarks/quickjs-regexp-flags-2026-10-22/。**完整目标未完成，继续优化。**
