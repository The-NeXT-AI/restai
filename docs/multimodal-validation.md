# Responses / 多模态实现验证

日期：2026-10-18。测试在当前 macOS 开发环境执行；不等于 Windows/真实浏览器/移动设备或所有线上模型认证。所有 HTTP 集成测试使用本地 mock，没有真实凭据或付费模型调用。

## 验证结果

| 检查 | 结果 |
| --- | --- |
| workspace all-features / all-targets | 413 passed，4 ignored |
| workspace no-default-features / all-targets | 150 passed，3 ignored |
| release kernel：json / metering / protocols / multimodal / operations / session | 95 passed |
| OpenAI-only / Anthropic-only / Gemini-only / JS-only | 各自严格 Clippy 与测试通过 |
| all/no-default 严格 Clippy，cargo fmt | 通过 |
| kernel / client_embed WASM all/no-default | 通过 |
| 实际 WASM/Node/fetch/XHR（含 Responses） | 20 passed |
| 严格 rustdoc | 通过 |
| Python 脚本回归 / shared boundaries | 52 passed / 通过 |
| CLI、插件、JS/Rust 协议、并发与 SIGTERM smoke | 通过 |
| CLI routing/metrics/readiness/report smoke | 通过 |
| CLI 双 worker、凭据原子轮换、精确账务/journal smoke | 通过 |
| multimodal.toml --check | 通过 |

ignored 项为原有显式忽略的测量测试，不把它们计入 passed。单协议回归发现并修复了三项既有跨 Anthropic 测试缺少 feature 门控的问题。

## 重点新增覆盖

- 内核：17 项 Responses/多模态测试，11 项 operation 测试，以及 JSON model 改写和客户端 Session 回归。
- 网关：15 项本地 HTTP 多模态集成测试，覆盖二进制状态/类型、SSE、上传、Imagen、PCM→WAV、视频创建/列表/查询/删除/内容、Veo 创建/显式轮询、Responses JSON/SSE、cancel/remix、认证与共享资源隔离。
- 无参工具调用、并行工具参数、事件身份/序号/done/terminal 一致性、拒答、未知字段不丢失/不伪转换。
- 未消费帧即使到 EOF 也保留并发容量；取消、大 JSON 真实 CPU job 的预算归属沿用共享引擎。
- 大上传改写共享原始文件存储，不分配一个同样大小的二进制副本。

## 分配测量，不是吞吐证明

`cargo run --release -p restai --example json_allocations`：

| 路径 | allocations/op | allocated bytes/op |
| --- | ---: | ---: |
| scan_and_cached_splice | 0 | 0 |
| warm_borrowed_tape | 0 | 0 |
| fused_anthropic_to_openai | 4 | 345 |
| fused_reused_output | 3 | 217 |

没有新的正式吞吐/尾延迟压测，不据此宣称所有媒体负载“极端性能”。既有 benchmark 文件未重写。

## 可复核证据

工作区日志位于 `target/multimodal-validation/`：`tests-all.log`、`tests-none.log`、`release-kernel.log`、`clippy-*.log`、`wasm-*.log`、`rustdoc.log`、`*-smoke.log`、`release-allocations.log`。`summary.json` 汇总计数，`final-source-manifest.json` 记录源码哈希；这些 target 文件是本地构建证据，不作为已提交制品保证。

公开 SDK/文档来源与 SHA-256 见 `docs/multimodal-sources.json`。变更前源码档案保留于 `target/multimodal-before/`。已有用户备份 `src/gateway_runtime/src/config.rs.orig` 与任务前档案逐字节相同。

实现能力和未实现边界以 [能力矩阵](multimodal.md) 为准。特别是：完整原生透传不等于完整跨协议特性对等；尚无内置多租户资源归属库、媒体单位计费或全供应商/托管工具转换。
