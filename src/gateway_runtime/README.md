# restai-gateway-runtime

CLI/core 与网关 embed 共用的**唯一原生 HTTP 执行层**。纯协议计算全部依赖 `restai-kernel`。

```text
src/
├── lib.rs                 # 公开 SDK 兼容门面；不执行请求转发
├── config/                # Config/Route、宿主策略、凭据解析
├── gateway/               # 唯一请求引擎、body/数据所有权、阶段状态
│   └── engine/            # HTTP 编排、准入、transport、SSE 与 upstream drain
├── governance/
│   ├── access/            # 租户鉴权、配额、预付费 escrow/journal
│   └── routing/           # 配置/校验、选择器契约、执行与独立测试
├── extensions/
│   ├── plugin.rs          # Module/Filter/Registry/RequestContext
│   └── javascript/        # QuickJS、受限标准库、脚本与测试
├── observability/         # 配置、trace、reports、metrics、异步文件导出
└── integrations/          # EmbeddedGateway/控制面、native/Tower、任务跟踪
```

`lib.rs` 通过编译期 re-export 保留 `config`、`access`、`routing`、`plugin`、`javascript`、
`state`、`telemetry`、`native`、`tower` 与根部 Body/Builder/Control 等 SDK 路径；没有为了目录分层
增加包装调用、运行时分发、动态装载或第二套实现。`telemetry` 是 `observability` 的同一模块别名。

独立入口仍由 `src/core` 管 socket、Hyper 连接超时、worker、进程信号、控制文件和 `/healthz`；
嵌入入口由 `src/embed` 保留 Axum 挂载，并转发这里的 Body/Builder/Control/Tower 接口。
两种网关在同一 `PreparedGateway::handle` 执行，采用不同宿主生命周期，不互相代理或 loopback HTTP。

该 crate **仅用于原生环境**，不承诺编译为浏览器 WASM。WASM 客户端只依赖 kernel/client_embed，
不得通过 core/embed 依赖到这里。feature 为 additive；在同一个 native binary 同时启用 CLI 的 javascript
与 embed 时，它们共享一份 JS SDK 实现与编译能力，但仍须显式配置脚本、registry 和 base_dir，
不会隐式启用一个已配置请求链之外的插件。

资源按实例创建，不是进程全局单例。原生 CLI 的跨 worker/reload 准入由入口共享 Resources；
嵌入实例的 clone/reload 同样保留自己的资源、凭据快照和输出所有权。

认证/限流/本机 escrow：见仓库 `docs/access.md` 与 `src/core/examples/access.toml`。新 `GatewayConfig.access` 使用 `Arc<AccessConfig>`，不与旧 `.auth(...)` 同时设置；未配置时保持原行为。

模型路由/共享供应商准入位于 `governance/routing/`；可选指标/trace/有界观测导出位于 `observability/`。计量请求证明仅由 kernel 的 protocol/metering.rs 持有；原生层维护配额/资金生命周期。完整边界与扩展入口见仓库 `docs/gateway-v2.md`。CLI 另外提供 /readyz 与显式配置、独立鉴权的 metrics；embed 由宿主挂载管理接口。

完整目录职责、API/feature 边界和测试入口见 [源码结构说明](../../docs/source-layout.md)。历史 `src/config.rs.orig` 是用户备份，不参与编译，本次保留不动。

Responses、图片/音频/视频等原生 endpoint 及有限跨协议转换统一位于共享内核与 `gateway/engine/operations.rs`；能力与资源归属/媒体计费限制见 [多模态矩阵](../../docs/multimodal.md)。

`storage/` 提供显式配置的 S3 兼容媒体传输：受限音频预签名 PUT、流式转写与视频 multipart/签名下载链接；见 [S3 媒体接入](../../docs/s3-media.md)。

原生 WebSocket/Realtime 会话与 HTTP 引擎并列，位于 `gateway/engine/websocket/`；纯模态 usage/价格在 kernel，整会话冻结与持久记录复用 access/accounting。仅支持已审核厂商身份与显式范围，见 [WebSocket](../../docs/websocket.md)。
