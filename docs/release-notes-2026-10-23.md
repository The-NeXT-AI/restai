# 2026-10-23 发布说明

本次版本由 main 的完整 CI 成功后自动生成，版本号遵循 `docs/releases.md`，不在工作区手工递增。

## 本次正式代码与文档

- 原生 Responses WebSocket、OpenAI Realtime、Gemini Live 会话，以及限定范围的 Realtime ↔ Live 手动回合转换与 Rust／JS WS filters。原生会话、实时转换和本机计费仍保留文档列明的状态与 usage 证据限制；不是完整供应商功能对等实现。见 [WebSocket](websocket.md)。
- 视频与实时用量计费、本机余额冻结、幂等结算及恢复测试。Portal 中心媒体结算等未完成能力不作已支持声明。见 [视频计费](video-billing.md)。
- provider／model 配置简写、可选本地 tokenizer、计数接口及相关示例。见 [模型配置](providers-models.md) 和 [Token 计数](token-counting.md)。
- access／error 结构化日志、输出与轮转、配置重载及嵌入式接入测试。见 [日志](logging.md)。
- 已落地的 QuickJS 原生按访问惰性转换、可信进程内字节码缓存及宿主桥接改进。默认隔离、取消、实例限制、VM 内存及结果／state 预算保留；不宣称已追平 moejs。
- JS 清理：移除闲置 Rust state 参数和字段，合并重复取消／派发逻辑，将宿主 JSON 转换独立成模块，新增状态连续性与取消回收回归。
- 发布修复：source SDK 包含实际依赖的 vendored QuickJS／rquickjs 源码和许可证，缺失时阻止打包；本地用户备份不纳入本次提交或 SDK。

## 性能与已知限制

网关复测并非整体加速证明。JS 四项主测吞吐差异约在 ±1%；小 JSON／短 SSE 原生直通五轮复测分别低约 4.3%／6.0%。宿主负载较高，具体原因尚未定位；部分 JS 首批 p99 升高，不能宣称所有尾延迟零回归。完整主测和独立复测分别保留，见 [网关 benchmark](benchmarks/gateway-rebenchmark-2026-10-23/README.md)。

`javascript-native-input` 与 `javascript-owned-subtrees` 两项实验已撤回，不属于本次可启用功能。历史实验报告仅作为带状态标记的历史文档；大体积源码／实验快照、生成用例、二进制和 target 目录保留在本机，不随本次新提交上传。

发布仍以 Linux／macOS／Windows、协议 feature 矩阵、实际 WASM ABI、源码 SDK 解包编译和各平台解包 smoke 为门禁。只通过本机检查不代表已经公开发布，实际产物与状态以对应 GitHub Actions 和 Release 为准。
