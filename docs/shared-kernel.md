# 一份共享内核，三种运行入口

## 1. 实际依赖关系

```text
                         ┌──────────────────────────┐
                         │ restai-kernel            │
                         │ 唯一 protocol / JSON/SSE  │
                         │ buffer / usage / pricing │
                         │ ledger / client Session  │
                         └───────────▲──────────────┘
                                     │
                    ┌────────────────┴─────────────────┐
                    │                                  │
       ┌────────────┴────────────┐        ┌────────────┴───────────┐
       │ restai-gateway-runtime  │        │ restai-client-embed    │
       │ 唯一原生请求编排与预算   │        │ Rust/WASM 客户端入口    │
       │ native/JS SDK、HTTP I/O │        │ JS 传输适配、C FFI      │
       └──────▲──────────▲───────┘        └────────────────────────┘
              │          │
       ┌──────┴────┐ ┌───┴──────────┐
       │ restai    │ │ restai-embed │
       │ core/CLI  │ │ 宿主网关入口 │
       └───────────┘ └──────────────┘
```

这里的“一份”是同一个 Cargo crate 中的同一份实现和 Rust 类型，不是源码快照、同步脚本、私有 `include!`，
也不是通过 localhost 代理共用一个运行中的网关。CLI 与 embed 进一步共用唯一 `PreparedGateway`，不再各自维护
`execute`/SSE/资源回收管线。

`src/core` 在本次目标下参与了职责拆分；此前“不改 core”的同步副本方案已被替换。

## 2. 每层的责任

| 层 | 拥有 | 明确不拥有 |
|---|---|---|
| kernel | 转换模型与状态、原始 JSON 改写、SSE framing、fused 转换、usage 归一化、精确估价、有界账本、客户端 Session | 网络、Tokio、QuickJS、文件配置、系统时钟、全局日志 |
| gateway-runtime | 一套原生 HTTP 请求引擎、Buffer/Body 生命周期、准入/预算/offload、Filter/Registry、可选 JS、密钥、嵌入控制面 | 监听端口、进程信号、控制文件、全局日志初始化 |
| core/CLI | socket/Hyper、worker、连接级超时、信号、文件 reload 控制、healthz、兼容 SDK 门面 | 第二套协议转换或请求执行引擎 |
| embed | 宿主接入门面、Axum 挂载；转发共享 Body/Builder/Control/Tower | 独立 engine、usage 提取副本、额外 HTTP listener |
| client_embed | Rust 门面、WASM 导出、fetch/XHR、原生 C ABI 与平台绑定 | 网关运行时、自动网络请求、可信账单结算 |

Server 的 Filter/async 插件必须在原生层运行，不能为了接口统一把 QuickJS 或 Tokio 带进浏览器。
客户端 Session 与原生网关拥有不同的 **I/O/生命周期策略**，但不会另写协议转换、usage 或定点计费算法。
原生网关需要使用估价时，直接调用 `restai::kernel::Pricing::estimate(&context.billing)`；不会自动为未配置价格的路由扣费。

源码物理归属已按职责收敛，两个 `lib.rs` 继续保留旧 SDK 门面；详见 [目录说明](source-layout.md)。

## 3. 性能上的约束

1. **原生直通路径保留**：同协议、无 JSON/SSE hook、无 billing 观察时不增加解析。已知长度的 JSON 仍可直接流式转发。
2. **不引入统一 JSON RPC 中间层**：CLI/embed 使用直接 Rust 调用与共享数据类型；只有 JS/C ABI 边界负责字符串或字节信封。
3. **保留借用解析与输出**：raw scan、cached splice、SIMD tape、`push_bytes_into`、fused `transcode_into`，不强制经过 owned canonical delta。
4. **BufferChain 不提前拼平**：scatter/gather 与消费游标、返回 buffer pool 的时机保持；Bytes adapter 仍携带所有权 guard。
5. **协议在配置时选择**：三个入口共用 kernel 的 builtin factory；无逐 token 注册表查找。
6. **异步是原生适配能力**：内置协议仍直接同步执行；只有 async/JS adapter 才需要对应 future/foreign runtime 路径。
7. **时钟只在创建时注入**：时间戳在响应/stream encoder 初始化时取一次，不在每个 token 读取系统时钟。
8. **资源按实例持有**：共享实现不等于全局共享可变状态。连接池/预算在各自实例内复用，并在 reload 时保持既有约束。

### 本机对照记录（2026-10-17）

相同机器、Rust release、默认三协议与 thin LTO；重构前二进制保留后，交错运行 7 轮、每轮 2,000,000 个 SSE 事件：

| 路径 | 重构前中位 events/s | 重构后中位 events/s | 差异 |
|---|---:|---:|---:|
| slice SSE decoder | 7,451,620 | 7,398,925 | 约 -0.7% |
| Bytes + reused output SSE decoder | 12,095,037 | 12,203,617 | 约 +0.9% |

分配检查：cached scan/splice = **0 allocations/op**，warm borrowed tape = **0**，
fused 转换 = **4**，复用输出容器的 fused 转换 = **3**；重构前后分配次数不变。

这是局部 codec 微基准，不是整体 HTTP RPS、移动端或浏览器性能认证；不能据此承诺所有场景更快。
本次目标是移除重复实现且不增加 codec 热路径成本。原生例子的 encoder 现在显式传入宿主时间，
避免用默认时间 0 缩短输出导致误报分配字节减少。

复现命令：

```sh
cargo run --locked --release -p restai --no-default-features --features protocols --example json_allocations
cargo run --locked --release -p restai --no-default-features --features protocols --example codec_bench -- 2000000
```

原始对照日志位于开发工作区 `target/shared-kernel-baseline/`，不是发布产物或提交内容。

## 4. WASM 兼容边界

- 只构建 `restai-kernel` + `restai-client-embed --features wasm`，不通过 core/embed 间接拉入 native runtime。
- kernel 使用 `url::Url` 而不是依赖 reqwest；这与 reqwest 对 URL 的类型重导出兼容。
- kernel 不使用 `SystemTime::now`。底层协议默认时间戳 0；客户端传 created_at，原生引擎/JS host helper 注入宿主 epoch 秒。
- `clock::with_created` 是同步作用域并在 panic unwind 后恢复，不可以将它当作跨 await 的上下文。
- 默认 WASM 不额外开启 simd128；可单独构建 opt-in SIMD 版本，由宿主能力检测选择，并保留 baseline fallback。
- 这不是 no_std，不代表已验证每个 WASI、嵌入式 OS 或硬件；WASM 也不提供 CORS 绕过、密钥保密或可信扣费。

```sh
cargo check --locked -p restai-kernel -p restai-client-embed --all-features --target wasm32-unknown-unknown
CARGO_NET_OFFLINE=true bash src/client_embed/scripts/build.sh
CLIENT_EMBED_PROFILE=release CLIENT_EMBED_SIMD=1 bash src/client_embed/scripts/build.sh
RESTAI_WASM_ARTIFACT="$PWD/target/client_embed/release/simd" node --test src/client_embed/tests/js.test.mjs
```

两个构件使用同一套转换/billing/取消/背压测试；Node 运行真实 WASM 并初始化 web glue，并非真实浏览器设备认证。

## 5. API 与 feature 迁移

- 原 `restai::{protocol,json,sse,buffer,billing,Error,Result}` 路径继续有效，全部转发同一个 kernel。
- `restai::plugin`、`javascript`、`state`、`config` 转发同一个 gateway-runtime；embed 的 Builder/Body/Control/SecretProvider/Tower 也转发同一类型。
- client_embed 的 Session 配置、WASM 类、JS 接口与 C ABI v1 不变；源码现在实际位于 kernel，而非本地同步副本。
- **时间戳调整**：直接调用底层 `encode_response`/`stream_encoder` 现在默认 0；用 `_at` 方法传宿主时间。原生入口和客户端 Session 已适配。
- **HTTP 错误调整**：共享 `Error::Http` 保存不透明 boxed source，不再内嵌 reqwest 类型。native 调用原来的 `reqwest_result?`
  需要改为 `reqwest_result.map_err(Error::http)?`。只在出错时 boxing，不影响成功路径；源错误仍可通过 source/downcast 查看。
- feature 是 additive，三入口都转发 kernel 的 `protocol-*`。编译能力由 kernel 的 `WireProtocol::is_enabled()` / `compiled_protocols()` 给出，
  不从当前入口的局部 cfg 猜测；某个入口可使同 binary 内其他入口看到已编译的协议。`Registry::default()` 仍为空，路由和插件仍须显式安装。
- native JS 的编译能力同样可能由其他 native 入口启用；它不进入 kernel/client WASM，且不会在没有脚本配置的路由自动运行。

## 6. 回归防线

- `scripts/check_shared_boundaries.py`：检查客户端/WASM 的 normal dependency graph，不允许 native runtime/网络/VM 回流；检测旧副本目录重新出现。
- `src/core/tests/shared_kernel.rs`：编译期类型相同；实际 localhost CLI/embed 与客户端 Session 的 JSON 内容、原始上游 usage 一致。
- kernel 测试：协议矩阵、工具参数/SSE 拆包、数值精度、零分配/原始内存共享、资源限制、时钟嵌套与恢复。
- native 回归：原网关/embedding 的热更新、准入、预算、数据所有权、取消、脚本隔离与 HTTP 行为。
- JS 测试：真实 WASM，fetch/XHR mock，分块/中断/重入/账单；Go/Swift smoke 单独链接本机原生库。
- CI 加入 workspace 全功能测试、共享 kernel release 检查和独立 WASM job（含 SIMD 构件）。

统一验证：

```sh
CARGO_NET_OFFLINE=true VERIFY_CROSS=1 bash scripts/check_shared.sh
```

`VERIFY_CROSS=1` 要求已安装 iOS/Windows Rust targets；只是 cargo check，不是设备链接/签名测试。
Android JNI、.NET、实际浏览器与移动设备认证仍需要对应工具链和环境，不能由本机 cargo check 替代。
