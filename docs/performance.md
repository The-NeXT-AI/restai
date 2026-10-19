# JSON / SSE 热路径性能设计与验收

> 2026-10-17 模型路由、观测与统一计量的新功能验收见 [独立性能报告](gateway-v2-performance.md)，含冻结 before/after、开关成本、尾延迟回退与独立复测。本文保留较早阶段记录，不能代替该轮测量。

日期：2026-10-16。实测平台：Darwin arm64，rustc 1.95.0，simd-json 0.18.1，实际后端 `NEON`。

## 1. 避免工作优先于替换解析器

| 路径 | 策略 |
| --- | --- |
| 同协议、无请求 JSON hook | 不建 DOM；只抽取 model / stream / include_usage；其余 JSON 验证语法后跳过，不解析数值、不分配字段/内容 |
| 同协议、model/stream 需改写 | 在启动时缓存 model 的 JSON 字面量；转发原 `Bytes` 切片 + 缓存字面量，显式设置最终 Content-Length |
| 同协议 SSE、无 SSE hook | 原始 Bytes 直通，不做 SSE 或 JSON 解释 |
| 内置协议请求/普通响应转换 | simd-json SIMD stage + 可复用 tape；字符串借用输入 slab；只物化要跨生命周期保留的 canonical 字段/工具参数子树 |
| 跨协议 SSE | 每请求协议状态 + 借用 tape；`transcode_into` 融合读取和编码，文本/参数通过 `&str` 传给 encoder，而非先创建 owned Delta String |
| 有可变 JSON 插件 / 自定义旧式 adapter | 按需构造拥有数据的兼容 Value，经 simd-json 解析/编码，不额外进行一次完整“检查用序列化” |

**保留 `serde_json::Value` 的原因**：公开插件 SDK 和 canonical 工具参数使用它以保持源代码兼容。核心生产路径不存在 `serde_json::from_slice/from_str/from_value` 调用；真正的解析与可序列化输出使用 simd-json。基准/测试中的 serde_json 是对照实现，不是偷偷回退的生产解析器。低频的兼容 DOM 构建仍使用 `json!` 宏，跨协议完整请求/普通响应编码尚未完全消除 DOM；不把这一点掩盖为“所有路径全零分配”。

## 2. SIMD、借用与缓存

- 路由字符串搜索用 `memchr2`，SSE 分隔符/元数据检查用 `memchr2/memchr3/memchr_iter`；这些库按平台选择向量实现。UTF-8 用 simdutf8。
- 无转义大字符串的控制字符检查用无分支 8-byte SWAR reduction，便于编译器进一步向量化，避免逐字节分支。
- 必须解析的 JSON 交给 simd-json。默认保持其运行时后端检测，不为未经验证的收益启用可预测哈希或不兼容 CPU 指令。
- worker 线程本地缓存至多两套 buffers/tape/input scratch，允许工具参数的嵌套解析而不发生 RefCell 重入错误；超过 256 KiB 输入的 scratch 使用后丢弃，避免一个大请求永久放大 worker RSS。
- 唯一所有权的 Bytes 可转为可变 slab 原地解转义；共享/静态 Bytes 永不修改，拷贝到可复用 scratch。借用不能逃逸回调，Rust 生命周期约束不依赖手写 unsafe。
- SSE 完整 data 行直接 slice transport Bytes；跨分片的行才聚合，多行 data 才拼接换行。常见单行 JSON 不再经历“网络 → line → data → JSON String”多次复制。
- OpenAI encoder 缓存流内固定 id/model/created 前缀；只有动态文本/工具参数经 simd-json 转义。不会手工拼接未转义的用户字符串。
- 生产无 SSE filter 的流内复用输入事件 Vec 和输出事件 Vec；`push_bytes_into` / `transcode_into` 避免每个网络分片新建临时容器。插件需要重排事件时依然允许其返回新容器。
- 小 buffer chain 采用内联 SmallVec；限额检查用无分配 `encoded_len`，而不是构造并丢弃一次发送链。

## 3. 正确性边界

“局部解析”不等于仅 `memmem("model")` 后放行：扫描器验证完整语法、SIMD UTF-8、控制字符、Unicode surrogate pair、尾部垃圾和深度上限；字符串里的假字段和嵌套 model 不参与路由。model/stream/stream_options/include_usage 的重复键（含转义键）拒绝，避免别名替换歧义。

原生透传只校验未知数字的 JSON 语法，不把未知大整数/指数强行解释为 u64/f64，也不规范化其原始词法形式。转换 tape 查找按最后键获胜，保持旧 Value 行为；未知转换字段仍明确拒绝。

扫描是 O(n)，因为仍需验证输入；不是只看几个字节的 O(1) 捷径。请求体仍受大小与读取超时约束。跨协议真正改变协议时必须生成目标字节，TLS/网络栈也不能宣称没有复制。

## 4. 可复现基准

```sh
cargo run --locked --release --example json_bench -- 300000
cargo run --locked --release --example json_allocations
cargo test --locked --all-targets
```

`json_bench` 先暖机 1000 次，每项跑 5 轮取中位数。大型请求每轮迭代数自适应，原始样本输出在控制台。request legacy 对照保留优化前流程：完整 owned DOM 解码 + 检查用序列化 + model 改写后再序列化。优化项执行实际生产 scanner / cached splice。SSE 旧二进制基线在改动前运行并保存在本机 target（忽略目录），不能依赖该忽略文件在其他机器重现旧源码。

本次其中一轮结果（不要当作跨机器保证）：

| 操作 | 旧流程中位数 | 优化中位数 | 约加速 |
| --- | ---: | ---: | ---: |
| 256 B content 请求，扫描+model 改写 | 1.750 μs | 0.214 μs | 8.2× |
| 16 KiB content 请求，同上 | 15.439 μs | 1.121 μs | 13.8× |
| 256 KiB content 请求，同上 | 220.829 μs | 15.681 μs | 14.1× |
| Anthropic → OpenAI token，含 SSE chain 编码 | 改动前 1.702 μs | 融合+复用输出 0.383 μs | 4.4× |

请求尺寸是 content 大小，另有少量 envelope 字节。SSE 项不包含真实网络、TLS、调度或上游延迟。不同轮次频率/热状态有波动，不能拿微基准等同于 RPS、TTFT、p99 或 NGINX 对标。

## 5. 分配计数

allocation-counter **仅为 dev-dependency**，生产可执行文件不替换全局分配器。暖机后，在当前线程测量：

| 操作 | allocations/op | 累计 allocated bytes/op |
| --- | ---: | ---: |
| 旧 16 KiB owned request 流程 | 17 | 116531 |
| scanner + 缓存切片改写 | 0 | 0 |
| 暖机 tape 读取 | 0 | 0 |
| 融合 token 转换，返回新事件 Vec | 4 | 345 |
| 融合 token 转换，复用事件 Vec | 3 | 217 |

“0 分配”只描述这里测量的 scanner/拼接或暖机解析阶段，不包括 HTTP body 收集、生命周期、日志、TLS、上游连接等。token 项包含为了重复输入所做的 Event clone；真实网络的 input framing 又有自己的成本。实际 JSON 转换仍需输出存储，不声称整个网关零分配。

## 6. 回归与继续优化方向

新增测试覆盖：指针共享/借用范围、共享输入不可改写、SSE 所有分片点、元数据长度精确计数、500 个生成样本、定点字节变异、所有 ASCII byte/word-offset 控制字符检查、重复/转义字段、surrogate/UTF-8、深度限制、嵌套 scratch、零分配断言、融合三协议矩阵、并行工具和真实 HTTP 字节保真。

尚未进行 Linux AVX2/SSE4.2 实机测试、完整网关并发压测、长时间 RSS/尾延迟验证，也未为所有冷路径重写 typed serializers。后续应以 profiles 决定完整请求/普通响应的 typed 输出、分配器选择与 CPU affinity，而不是在缺少数据时添加风险或声称已经达到理论极限。

最终验收：Debug / Release 均通过 76 个测试，格式检查、严格 Clippy 和独立进程双 worker/插件冒烟通过。同一轮 SSE codec 对照：slice 接口约 700 万 events/s；共享 Bytes + 复用输出接口约 1260 万 events/s，仍只是固定小事件的本机微基准。


## JS / billing 引入后的边界

默认构建现在包含可选 QuickJS feature，但未配置 JS 的路由不创建 VM。原生协议流仍使用融合借用路径；新增 async companion 不为原生 token 构造装箱 Future。原有 21 项 JSON/借用/零分配测试继续参与 Debug/Release 验收。

billing 仅显式启用时旁路观察上游，先 SIMD 搜索 usage，使用复用 scratch 做不可变输入解析；不改变 billing-only 透传字节。JS 输入/结果走有界直接对象桥接，不再 stringify→parse；宿主 JSON/fetch response.json 使用 simd-json，而自写 JSON.parse 仍由 QuickJS 执行。

当前 JS 优化见下一节：可信 bytecode cache 不共享可变 context，独立会话仍执行模块顶层。原生微基准不能拿来代表 JS 转换性能，也不能以“接入 QuickJS”宣称零开销。


## JS 宿主优化与模式取舍（2026-10-16）

### 已落地

- 直接有界 Serde ↔ QuickJS 对象桥接：移除中间完整 Value、检查用序列化 Vec、JS 结果 stringify→Rust parse。保留 toJSON/undefined 规则与安全数字/深度预算。
- VM-local JSON state 按修改增量计量；`restai:state.append` 只计量新 chunk，不反复扫描累计全文。赋值快照语义和支持范围见 javascript-host.md。
- 可信进程内 bytecode cache（128 项/16 MiB）、标准库惰性加载；不复用可变 runtime/context/closure，不读取外部 bytecode。static Bundle 产物有意保留至进程退出。
- 默认 bounded isolated executor（1..4 线程；每线程最多 128 排队 + 128 在途任务），初始化/JS/同步宿主 CPU 离开网络 reactor。可显式 inline 降低调度成本，代价是阻塞网络 worker。
- fetch options/Response 直接桥接；origins 会话内预解析；response.json 使用宿主 SIMD parse。请求专用 filter/无状态协议调用显式等待 VM 释放，避免已完成会话暂占实例额度。
- raw_protocol、context_fields、billing_events、on_events/encode_deltas；现成批次内处理，不等待额外 token，累计输出只计量新增事件，避免二次方反复扫描。
- `restai:json` 的 get/raw/pick/pickRaw/replace/wrap 和直接 simd-json stringify；`restai:protocol` 复用标准三协议请求/响应/原生 stateful SSE codec。用户自定义 envelope 不再需要在 JS 重写标准协议。

### 本机 Release 微基准样本

同机 Darwin arm64、Rust 1.95.0；旧 baseline 取此前审计保留的原始输出。新样本与旧样本不是受控硬件频率/温度实验，只用于确认热点和模式取舍。表中 cold 指新 VM **且进程 bytecode cache 已在注册校验阶段暖机**，不是空进程首次加载时间，也不承诺所有脚本和并发负载同等收益。

| 操作 | 优化前 | 优化后 isolated（默认） | 优化后 inline |
| --- | ---: | ---: | ---: |
| 新 VM noop SSE 生命周期 | 1868.378 µs | 250.336 µs | 273.910 µs |
| 热 noop SSE，32 B | 11.588 µs | 19.750 µs | 6.438 µs |
| 未修改 256 KiB state 的热回调 | 955.639 µs | 20.337 µs | 6.260 µs |
| 普通字符串累计 5000 × 32 B | 1534.106 ms | 217.378 ms | 147.890 ms |
| 新 append API，5000 × 32 B | 无 | 105.959 ms | 38.493 ms |
| 新 VM 协议 decode_request | 2058.044 µs | 334.326 µs | 303.209 µs |
| 热协议 decode_event | 9.659 µs | 17.425 µs | 3.726 µs |

**默认 isolated 不保证每项微基准更快**：空热回调增加一次跨线程调度，约从 12 µs 增至 20 µs。大 state/初始化收益明显；inline 极短热钩子更快但不能隔离 CPU。原生对照 noop SSE 在同一轮约 0.3 µs，因此仍有明显 JS 成本。

1 ms worker timer 与 30 ms CPU JS 并发的五个样本：isolated 约 2.27..2.30 ms；inline 约 29.89..30.03 ms。只是说明 reactor 不再被同线程 JS 直接阻塞，不是硬实时、跨线程公平性或生产 p99 保证；同步 Rust 宿主函数内部仍不可被 JS interrupt 抢占。

### 局部 JSON 与完整 parse

输入包含 1000 个不相关对象，所有方案只返回 usage.input，包含输入 bridge 与 hook 调度：

| 操作 | isolated | inline |
| --- | ---: | ---: |
| QuickJS JSON.parse 全量 | 753.219 µs | 728.281 µs |
| Rust json.get 只物化一个字段 | 142.444 µs | 126.691 µs |
| Rust json.parse 全量 + JS 对象创建 | 574.950 µs | 551.459 µs |

局部选取比“只把解析器换成 simd-json”更重要。get/pick/raw 仍验证整段文档；string/TypedArray 到最终 JS 值有必要的转换/复制。普通协议目标编码仍可创建兼容 Value，非所有冷路径都已改成 typed serializer；不能宣传全量零 DOM。

### 复现和计量边界

```sh
cargo run --locked --release --example javascript_bench
# POSIX shell；PowerShell 使用 $env:RESTAI_JS_EXECUTION = 'inline'
RESTAI_JS_EXECUTION=inline cargo run --locked --release --example javascript_bench
```

每项耗时为 7 轮批次均值的中位数；累计文本项为 3 轮总时长中位数。不是逐请求 latency histogram、p99、HTTP RPS 或 TTFT。缓存按脚本源码摘要区分，空缓存/达到容量后/大模块成本不同。

输出的 `calling_thread_rust_allocs` 只统计**调用线程**的 Rust 分配；isolated 不包含 executor 线程分配，所有模式均不包含 QuickJS 的 C allocator。不能把它当作全进程分配下降比例，更不能将 isolated 与旧单线程数值直接比较。heap 预算不是总 RSS：native codec、复用 scratch、bytecode cache、TLS/HTTP 缓冲都另外占内存。

本机原始对照在忽略目录 target/js-perf-analysis 的 results-locked.txt、final-isolated.txt、final-inline.txt；永久基准代码在 src/core/examples/javascript_bench.rs。未做完整网关吞吐/尾延迟/长流 RSS、全标准库矩阵或 Linux/Windows 真机压测；下一步应依据实际 profiles 决定 typed 协议输出与调度策略，而不是取消隔离/预算来追数字。


## NGINX 风格输出链 / 生命周期优化（2026-10-16）

### 本轮实现

- BufferChain 实现 `Buf`，O(1) remaining/byte_len、跨片 advance 和 vectored slices；完整 SSE 事件仅生成一个 HTTP frame/chunk，payload 仍共享原存储。跨片消费及时释放已用完的 Bytes；多行/元数据和超过内联容量的链同样支持。
- 普通 JSON 响应设置准确 Content-Length。转换/response filter 的输入 slab 在输出发送前回收；原始直通仍保留原 slab。请求 lifecycle 跟随输出数据，不因 Hyper 省略 EOF poll 丢失 Completed，也不在尚有输出未消费时释放 admission。
- 固定上游 URL 及 Gemini 两种方法地址预编译到 PreparedRoute。
- isolated JS 新增独立、预留容量的 cleanup 控制通道；VM 所有权包装覆盖提交失败、取消和已就绪 oneshot 丢弃。默认每 executor 256 个活跃/创建中/待清理 reservation；普通工作仍为 128 排队 + 128 在途。inline 语义不变，不增加无界队列或共享可变 VM。

### 本机实测边界

Darwin arm64，同一轮使用修改前保存的 release 二进制和重新构建的新 release，两个网络 worker，日志关闭，仅 Python loopback mock，无外部模型/TLS。HTTP wire 测试不使用 reqwest body chunk 来猜测网络分块，而是读取原始 HTTP/1.1 chunk framing。

| 固定小响应 | 修改前 | 修改后 |
| --- | ---: | ---: |
| 5 个 OpenAI SSE 事件的 HTTP chunks | 20 | 5 |
| 同一 SSE payload 字节 | 720 | 720 |
| SSE HTTP body 线级字节（不含响应头） | 829 | 754 |
| 普通 JSON payload 字节 | 257 | 257 |
| 普通 JSON HTTP body 线级字节 | 269（chunked） | 257（Content-Length） |

纯代理 payload 字节一致；其 chunk 数由上游网络分片决定，不能承诺一个上游事件对应一个 chunk。chunks 减少也不等于 syscall 按同样比例减少。

合成 burst：每请求 20000 个 6-byte 文本 token，1 次 warmup + 6 次计量，请求顺序执行；old/new/new/old 两轮交错，每轮重启网关。转换路径各轮墙钟中位数旧版 48.614 / 48.187 ms，新版 29.785 / 29.712 ms；子进程总 CPU（包含启动及 warmup）旧版 333.123 / 336.701 ms，新版 201.847 / 200.286 ms。原始路径耗时在 3.019..3.320 ms 波动，没有据此宣称原始转发加速。这是固定本机 mock 样本，不是生产 RPS、p99、真实模型 token 延迟、TLS、慢客户端或 NGINX 同机性能对标。

### 复现

```sh
cargo build --offline --locked --release --bins
python3 scripts/perf_gateway.py
# old executable 必须是修改前独立保留的产物，不能指向同一个新二进制：
python3 scripts/perf_gateway.py --baseline /absolute/path/to/restai-before --tokens 20000 --requests 6 --rounds 2
cargo run --offline --locked --release --example json_allocations
```

脚本只访问 127.0.0.1，配置在临时目录，始终回收自己的网关/mock。Windows 不提供 getrusage 时 CPU 项输出 null；该脚本退出方式不作为 Windows 优雅退出验证，后者继续由 smoke.py 执行。

原生分配基准仍为 scanner+splice / warmed tape 各 0 alloc，融合转换复用输出 3 allocations / 217 allocated bytes；此计量不覆盖新 HTTP transport，也不宣称整网关零分配。SO_REUSEPORT/affinity 和长期 RSS/尾延迟仍待独立 profiling；非阻塞日志、分层 admission 和编码 body 字节预算在下文“上游性能问题修复”落地。


## 上游性能问题修复（2026-10-16）

本轮增加分阶段/分路由/上游 origin admission、128 MiB 默认编码 body payload 预算、有界非阻塞 CLI 日志、64 KiB 阈值的内置无 JSON hook 大包转换 offload、异步有界 HTTP/1 尾部回收和 reload transport 复用。配置默认值、容量分配规则和准确计量范围见 README“上游性能与资源隔离”。

回归覆盖慢上传不占执行名额、读体路由隔离、上游 quota 隔离、body 预算失败/取消回收、大包双向 JSON 转换与错误状态、HTTP/1 错误/SSE 尾部连接复用、尾部 drain 超时/容量/字节上限、无 EOF 时立即完成 SSE、同 worker reload 保留连接而 connect timeout 变化新建连接，以及无人消费 stdout 的整进程测试。日志队列饱和/有界退出另有确定性单元测试。

尾部回收只改善空闲连接之后的可复用性，不保证零间隔串行请求只用一条连接；未 drain 完的连接不能同时承载新的 HTTP/1 请求。body 预算不是总 RSS，也不能约束可信插件先行分配的任意内存；CPU offload 不涵盖所有同步 hook/scanner/SSE 路径。不得以单机 mock 结果宣称真实 TLS/H2、生产 p99 或整体吞吐提升。


已知合法 Content-Length 的无 response/billing hook 同协议普通响应增加 pull-based Bytes 直通，不分配整包 body slab；最终 frame 持有 lifecycle，保持 Completed/Cancelled 与名额释放语义。未知长度或需要转换/观察的响应仍完整读取；直通开始后网络截断/超时只能关闭传输，不能再把已发出的 200 改为 502/504。


## 独立协议模块重构验收（2026-10-16）

### 保持性能的装配方式

OpenAI、Anthropic、Gemini 的 request/response/stream/billing 分别移入独立目录，由 `protocol-*` features 静态裁剪，默认行为仍为三协议 + JavaScript。`Registry::builtins()` 注册具体的零状态 `Adapter`，不在生产路由中再包装 enum facade。`BuiltinAdapter(WireProtocol)` 保留给已有 SDK/宿主用例；其分发发生在请求/codec 工厂调用时，而不是增加每 token 包装层。

每种 SSE codec 只持有本协议需要的字段，不再保留协议 enum、其他协议的 block map、固定前缀或工具参数状态。解码/编码逻辑在创建 codec 时已确定；共享 `Output` 保持 `&str` 借用融合、复用 Vec 和 buffer chain 路径，未增加每 token 注册表查询、锁、队列、异步任务或 Future 装箱。准备阶段缓存 URL 路由元数据和鉴权 HeaderValue，请求仅克隆单个 HeaderValue 到已有请求头集合，不克隆整个 HeaderMap。

### 对照方法

本次改动前先用同一机器/工具链/依赖执行 `cargo build --offline --locked --release --bins --example json_bench --example json_allocations`，独立复制二进制到 `target/modular-baseline/`；新旧版本都采用 workspace 的 thin LTO、单 codegen unit 配置。没有新增生产依赖。

- JSON/SSE 微基准：旧/新、新/旧交错 4 轮，各进程 `json_bench 300000`；每项内部暖机 1000 次并取 5 批的中位数，表格再次取 4 轮结果中位数。大包迭代数仍按基准代码自适应。
- HTTP：两个 worker、日志关闭、Python loopback mock，无外部模型/TLS。每个请求 20,000 个文本 token，每轮排除 1 个 warmup，再取 12 次请求耗时中位数；原始/转换各 4 轮，旧新交错。CPU 是包含启动与 warmup 的子进程总 CPU，不能当作单请求 CPU 或硬件性能计数。
- 分配：同一 `json_allocations` 示例分别运行新旧二进制；包含 Event clone 与 SSE chain 编码，不包含 HTTP/网络栈或 JS C allocator。

| 指标 | 重构前 | 重构后 |
| --- | ---: | ---: |
| 16 KiB 请求 scanner + cached splice | 1107.45 ns/op | 1107.85 ns/op |
| 256 KiB 请求 scanner + cached splice | 15778.60 ns/op | 15728.75 ns/op |
| Anthropic → OpenAI，融合 + 复用输出 | 381.35 ns/token | 374.50 ns/token |
| 同协议 SSE 原始转发，20,000-token HTTP | 3.1835 ms | 3.2130 ms |
| 跨协议 SSE 转换，同上 | 29.5540 ms | 28.9920 ms |
| 原始转发每轮进程总 CPU | 18.8105 ms | 19.0140 ms |
| 跨协议转换每轮进程总 CPU | 369.2505 ms | 366.5255 ms |
| scanner/splice、暖机 tape 分配 | 各 0 | 各 0 |
| 融合 + 复用输出分配 | 3 次 / 217 B | 3 次 / 217 B |

原始路径各轮墙钟旧版 2.943..3.360 ms、新版 3.047..3.295 ms；中位数约 +0.9%，属于本次样本波动范围，**不宣称原始转发加速或严格数学等价**。融合微基准约 -1.8%，HTTP 转换约 -1.9%；没有将其外推为生产 RPS 或 p99 保证。固定小响应的 payload/chunks/线级字节保持一致：原始 SSE 835/1/847，转换 SSE 720/5/754，JSON 257 B 且 Content-Length 257。大原始流的 chunk 边界由网络分片决定，线级字节不要求逐轮相等。

`tests/modules.rs::fused_native_token_conversion_keeps_the_original_allocation_budget` 新增确定性回归：暖机后最多 3 次分配/事件，按平台容量留出最多 256 B/事件预算；Debug/Release 均参与验收。不用不稳定墙钟阈值在 CI 中伪造性能保证。

### 复现与边界

先在改动前的源码上保存独立旧二进制，再在重构后构建：

```sh
cargo build --offline --locked --release --bins --examples
cargo run --offline --locked --release --example json_bench -- 300000
cargo run --offline --locked --release --example json_allocations
python3 scripts/perf_gateway.py --baseline /absolute/path/to/restai-before --tokens 20000 --requests 12 --rounds 4
cargo test --offline --locked --release --test json --test protocols --test modules
```

本机原始结果在忽略目录 `target/modular-baseline/json-comparison.json`、`http-comparison.jsonl`、`allocations-before.txt`、`allocations-after.txt`，不依赖这些本机文件作为仓库测试输入。尚未做 Linux/Windows 实机性能、真实 TLS/H2、完整并发吞吐/尾延迟或长时间 RSS soak；本次证据仅支持已测路径未见实质性性能退化，不能证明所有机器、协议内容与插件组合均不退化。动态 `.so`/WASM 装载未引入。


## 已就绪 SSE 有界合批与受控复测（2026-10-17）

转换/过滤流的当前已就绪事件采用至多 64 KiB 的连续输出批次，不等待未来 token；单事件/大事件保留共享链，raw 透传不变。同场旧/新二进制三轮：长跨协议 burst 29.7 → 71.0 RPS（2.39×），网关 CPU/请求 28.95 → 9.41 ms；同场 agentgateway 35.0 RPS。首文本并非所有项改善，完整 TTFT、raw/JSON 对照、正确性和限制见 [独立报告](sse-batch-benchmark.md)。以上历史章节数字保持原批次，不与本轮混算。
