# S3 音频直传 / 视频下载验证

日期：2026-10-18。本地 macOS 环境，全部媒体 HTTP 集成使用 loopback mock；没有使用真实云凭据或调用付费模型。

## 本轮结果

| 检查 | 结果 |
| --- | --- |
| workspace all-features / all-targets | 434 passed，4 ignored |
| workspace no-default-features / all-targets | 159 passed，3 ignored |
| S3 专项 | 9 存储单测 + 12 embed HTTP 集成测试通过（已包含在 workspace 计数内） |
| OpenAI-only / Anthropic-only / Gemini-only / JS-only | 严格 Clippy、all-targets 测试均通过 |
| workspace all/no-default 严格 Clippy、cargo fmt | 通过 |
| release kernel：json / metering / protocols / multimodal / operations / session | 95 passed |
| kernel/client_embed WASM all/no-default | 通过 |
| 实际 WASM/Node/fetch/XHR | 20 passed |
| Python 回归 / shared boundaries | 52 passed / 通过 |
| 严格 rustdoc | 通过 |
| all-feature CLI build、s3-media.toml / multimodal.toml --check | 通过 |
| CLI 并发/插件/关闭、routing/observability、双 worker/凭据轮换/账务 smoke | 通过 |

ignored 均为原有测量测试，不计入 passed。本轮新增 S3 专项没有 ignored。

## 覆盖重点

- 固定公开 GET 签名向量；PUT 绑定长度、MIME 和禁止覆盖条件；STS 参数、query 编码、内外 endpoint 与寻址方式。
- 租户/过期/篡改引用拒绝；相同配置 reload 保留引用；access key ID 变更令旧引用失效。
- 2 MiB 音频从 S3 流式封装为 multipart（网关 JSON 上限仅 4 KiB）；无授权请求不读上传体。
- 5 MiB + 123 字节视频分两片入 S3，客户端直接 GET 下载链接复核原始字节；未知长度视频同样有界完成。
- 分片完成响应含保活空白和 XML 声明；HTTP 200 内嵌 Error 仍失败且不发布链接；不启用 DTD。
- 取消时 abort、释放字节/并发预算；S3 容量满时在请求 provider 前拒绝；超大小、raw multipart、任意 URI/URL 拒绝。
- 固定配置/SecretProvider 边界、WASM 不引入 S3 网络/签名依赖；未配置存储保留旧路由行为。

## 性能证据与局限

release 分配测量与 S3 增量前相同：

| 路径 | allocations/op | allocated bytes/op |
| --- | ---: | ---: |
| scan_and_cached_splice | 0 | 0 |
| warm_borrowed_tape | 0 | 0 |
| fused_anthropic_to_openai | 4 | 345 |
| fused_reused_output | 3 | 217 |

音频不全量缓存，视频按一片有界聚合、逐片背压；这不是新的吞吐或尾延迟压测证明。未运行真实 MinIO/R2/AWS：本机 Docker daemon 不可用，签名向量和 mock 测试不能替代实际服务认证。还需在部署环境验收条件写入、签名、multipart、外部 endpoint/CORS 与容量。

取消清理为有界 best-effort，生产必须设置未完成 multipart 清理和对象保留生命周期。provider 视频资源归属、媒体单位计费、永久素材索引、自动 STS 轮换不在本轮新增范围。

## 复核材料

- 接入/配置与安全限制：[S3 媒体接入](s3-media.md)。
- 来源与 SHA-256：`docs/s3-sources.json`；原件位于本地 `target/s3-research/`。旧 AWS query-signing 页面为导航 stub，未算作成功复核文档。
- 本轮日志、suite 计数、源码及日志 SHA-256：`target/s3-validation/` 中的 `*.log`、`summary.json`、`final-source-manifest.json`。target 仅为本地证据，不保证作为提交制品存在。
- 增量前源码档案：`target/s3-before/`。已有用户备份 `src/gateway_runtime/src/config.rs.orig` 与档案逐字节一致，未改写。
