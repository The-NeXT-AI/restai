# 撤回原生输入和输出子树移交实验

日期：2026-10-23。按用户要求撤回最近两轮实验，不继续推广或调优。

- 已精确恢复 12 个原有文件，删除 4 个新增源文件及其空目录。
- 删除 javascript-native-input、javascript-owned-subtrees 两个 Cargo feature，移除对应 Rust/C/FFI 实现和实验测试。
- 当前 609 份基线源码与两轮实验之前的归档逐字节一致；保留此前优化及无关用户修改，没有 git reset 或全仓 revert。
- 当前使用文档已移除实验入口；三个历史报告均明确标记实验已撤回。历史源码、性能记录和构件保留，不属于当前可启用代码。

## 验证

- 默认 JS：91 passed / 0 failed / 1 ignored。
- workspace all-features lib/tests：834 passed / 0 failed / 6 ignored，49 组。
- 严格 Clippy、无 JS 构建、共享/WASM 边界、C ASan/UBSan 均通过。
- Cargo metadata 确认两个 feature 不再存在；活动代码中没有新实验 API 或条件编译入口。

restoration-audit.json 记录准确文件列表和基线；before-removal.tar.gz 保存撤回前文件以便审计，不用于当前构建。未重新运行 benchmark，未改变测量历史。
