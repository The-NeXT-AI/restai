# gateway_runtime / kernel 源码职责与目录

整理日期：2026-10-17。本次是源码归属与模块拆分，不变更网络协议、账务/额度算法、配置格式、Cargo features 或依赖。每个实现只保留一个 owner；不是用 `#[path]`/`include!` 装配旧目录，也没有重新引入跨 crate 源码副本。

## 1. 原生 gateway_runtime

```text
src/gateway_runtime/src/
├── lib.rs                      # 兼容门面：模块装配、re-export
├── config/
│   ├── mod.rs                  # Config/Route、TOML 与 legacy 配置校验
│   ├── policy.rs               # GatewayConfig/AuthPolicy/InstanceLimits
│   └── secrets.rs              # SecretProvider 与安装时凭据快照
├── storage/                    # 原生 S3 兼容媒体数据面，不进入 kernel/WASM
│   ├── mod.rs                  # 客户端准备/复用、对象 URL 与 key
│   ├── config.rs               # 显式存储/路由绑定、大小与并发边界
│   ├── signing.rs              # S3 SigV4 请求/预签名
│   ├── reference.rs            # 租户绑定音频上传引用
│   ├── transfer.rs             # 音频 GET、视频 multipart 与受限 XML
│   └── tests.rs                # 引用、reload、寻址与公开 endpoint 回归
├── gateway/
│   ├── engine/                 # 唯一 PreparedGateway HTTP 执行管线
│   │   ├── mod.rs              # 路由准备、请求编排、响应转换、生命周期
│   │   ├── body.rs             # scatter/gather wire output 与消费生命周期
│   │   ├── operations.rs       # 后续多模态端点编排，复用准入/池/生命周期
│   │   ├── media.rs            # S3 音频流式请求/视频分片编排
│   │   ├── limits.rs           # 读体/执行/编码字节/路由/origin 预算
│   │   ├── transport.rs        # reqwest 池、HTTPS 分片与建连限制
│   │   └── upstream.rs         # 有界尾部 drain
│   ├── body.rs                 # 宿主 GatewayBody/GatewayData/BytesBody
│   └── state.rs                # 请求阶段和合法转换
├── governance/
│   ├── access/                 # 租户鉴权、限流、token 预留、原生 escrow
│   └── routing/
│       ├── mod.rs              # 公开配置/策略门面与 crate 内执行类型
│       ├── config.rs           # deployment/model/shared quota 配置及校验
│       ├── selector.rs         # DeploymentSelector/Candidate 扩展契约
│       ├── execution.rs        # 编译计划、状态 bank、准入、熔断、RAII lease
│       └── tests.rs            # 分布/容量/取消/reload/零分配回归
├── extensions/
│   ├── plugin.rs               # Rust Module/Filter/Registry/RequestContext
│   └── javascript/             # 原有 JS 会话、executor、标准库、脚本与测试
├── observability/
│   ├── mod.rs                  # 唯一 observation owner；telemetry 兼容别名
│   ├── config.rs               # 开关、metrics 密钥和 journal/sink 隔离校验
│   ├── trace.rs                # W3C version-00 identity/parser
│   ├── reports.rs              # RequestReport 与有界 ReportQueue
│   ├── metrics.rs              # striped counters 和请求结束记账
│   ├── file.rs                 # 独立线程 best-effort JSONL exporter
│   └── tests.rs                # 指标/有界导出/零分配回归
└── integrations/
    ├── mod.rs                  # HostContext/Observer、宿主时钟
    ├── control.rs              # Builder/EmbeddedGateway/GatewayControl
    ├── native.rs               # CLI 的内部组合 API，不是第二套 engine
    ├── tower.rs                # 可选 Service 适配
    └── tasks.rs                # 实例在途任务与 shutdown 跟踪
```

文件夹归属是维护边界，不是新的 I/O 层。`gateway/engine` 保留现有热路径状态/所有权，不为了缩短文件而拆开共享私有状态、扩大可见性或改写业务逻辑。

## 2. 可移植 kernel

```text
src/kernel/src/
├── lib.rs                      # 兼容 SDK 门面
├── codec/                      # 字节/缓冲与 framing，非供应商策略
│   ├── buffer.rs
│   ├── json/                   # scanner、borrowed tape/view、切片改写
│   ├── sse.rs
│   └── events.rs               # 有界事件 batch helpers
├── protocol/
│   ├── mod.rs                  # 静态装配及兼容导出
│   ├── adapter.rs              # ProtocolAdapter/StreamDecoder/StreamEncoder
│   ├── builtin.rs              # WireProtocol、builtin factory/legacy facade
│   ├── model/                  # request/response/Delta 与 typed media 数据
│   ├── responses/              # 后续新增 Responses request/response/SSE
│   ├── operations/             # 后续新增媒体端点、转换与 multipart
│   ├── metering.rs             # 借用文本/函数工具 proof
│   ├── transcode.rs            # 同步融合/异步 companion 调度
│   ├── request_support.rs      # 供应商共享请求校验 helpers
│   ├── stream_support.rs       # 供应商共享 borrowed stream helpers
│   └── {openai,anthropic,gemini}/ # 每协议 request/response/stream/billing
├── billing/
│   ├── mod.rs
│   ├── usage.rs                # 累计 usage 快照及归一化
│   ├── pricing.rs              # checked 定点费用估算
│   └── ledger.rs               # host-owned 展示账本，非服务端资金 journal
├── client/
│   ├── mod.rs
│   ├── config.rs               # ClientConfig/Limits 与编译能力查询
│   ├── types.rs                # request/response/usage/billing snapshots
│   └── session.rs              # host-driven Session 状态机
└── support/
    ├── clock.rs                # 宿主注入的同步时钟作用域
    └── error.rs                # 统一 Error/Result
```

协议提升为与 codec 并列的职责；通用 framing/JSON 不知道模型路由、供应商网络或账户。canonical 数据与 adapter 契约、内置装配、异步桥接分开，新增协议只扩展对应模块/注册，不复制 JSON/SSE/usage 内核。

## 3. 源码迁移不要求 SDK 改 import

| 原有 API | 现在的实现 owner | 兼容方式 |
| --- | --- | --- |
| runtime `config::Config/Route` | `config/mod.rs` | 原模块路径 |
| runtime `GatewayConfig/AuthPolicy/SecretProvider` | `config/{policy,secrets}.rs` | 根部 re-export |
| runtime `plugin/javascript` | `extensions/` | 同一模块 re-export |
| runtime `access/routing` | `governance/` | 同一模块 re-export |
| runtime `state`、Body/Data | `gateway/` | 同一类型 re-export |
| runtime `telemetry::*` | `observability/` | `pub use observability as telemetry`，不是另一套模块 |
| runtime Builder/Control/native/tower | `integrations/` | 原根部/模块导出 |
| kernel `protocol::*` | `protocol/` | SDK 名称不变，子文件私有装配 |
| kernel `billing::*`、Pricing/BillingLedger | `billing/` | 原模块与根部导出 |
| kernel Session/ClientConfig/快照类型 | `client/` | 根部 re-export |
| kernel buffer/json/sse/events/clock/error | `codec/`、`support/` | 同一模块 re-export |

这是编译期命名，不是包装函数、trait object 转发、JSON RPC、队列或运行时搜索。没有新增逐 token 查找/锁/分配/时钟，也没有将可选 JS/Tower/协议 feature 强制带入纯核心；kernel/WASM 仍不依赖 native runtime。

Rust 私有模块的 canonical type name/测试名字会随物理 owner 改变，不承诺调试字符串、`type_name` 或测试完整路径保持不变。正常 SDK import、类型身份、serde wire 数据与函数签名保持；实际有跨入口和公开导出编译测试约束。

## 4. 与目录相关的验证防线

- `scripts/check_shared_boundaries.py` 断言新的 owner 存在，旧平铺 `.rs`/旧协议目录不能作为副本返回；继续检查 WASM normal dependency graph 不包含 native runtime/VM。
- `scripts/test_shared_layout.py` 覆盖缺 owner、重复旧目录、平铺文件回流、正常结构和用户备份保留。
- kernel/runtime 新增 `tests/public_api.rs`，覆盖原根部、协议 traits、内置 facade、观测别名和可选 Tower 路径。
- 原有三入口共享类型测试、完整协议矩阵、资金恢复、取消/reload/Body 所有权与分配断言继续执行。
- 账务子进程恢复测试从 `module_path!()` 生成当前子测试名；TLS fixture 通过 `CARGO_MANIFEST_DIR` 定位，避免下次移动目录后失效。

原有 JavaScript 单元测试的 `#[path = "tests/..."]` 仅引用同模块测试文件，JS `include_str!` 只加载随模块移动的静态资源；没有新增 `#[path]` 生产装配或跨 crate `include!`。

## 5. 本轮证据与边界

重构前源码和 SHA-256 manifest 保存在本机 `target/source-layout-before/`；实际验证命令/日志位于 `target/source-layout-validation/`，与之前性能验收 target 分离。没有覆盖历史 `docs/benchmarks/` 内的源码快照、哈希或测量数据，也没有把此前二进制 A/B 当成本次新构件的性能测量。

`src/gateway_runtime/src/config.rs.orig` 是原本存在的未编译备份，未删除、未改写，也不通过 Rust 模块装配进入构建。没有为本次目录整理增加依赖、修改 Cargo feature 或更改服务端配置。

本轮结果：367 项全功能 Rust、142 项纯核心 Rust、53 项 kernel release、52 项 Python 测试通过；完整检查命令和 source audit 见 `docs/benchmarks/source-layout-validation-2026-10-17.json`，同名 `.tar.gz` 保存实际日志。39 个关键叶文件/静态资源/用户备份逐字节不变。

验证结果汇总见 [validation.md](validation.md)。本次以功能、API、feature、WASM 边界和零分配断言约束行为，不承诺仅凭目录重排能获得吞吐提升；真实 TLS/H2、Linux/Windows、长期 RSS 等仍不能由本机编译替代。

2026-10-18 的 Responses/多模态功能增量见 [能力矩阵](multimodal.md)。上文“目录迁移不改变依赖/语义”仅描述 10 月 17 日迁移，不描述后续功能变更。

S3 兼容媒体配置、签名、对象引用与原生传输归属 `gateway_runtime/src/storage/`；不会进入 kernel/WASM。
