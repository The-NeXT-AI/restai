# GitHub CI 与 main 自动发布

## 触发与发布门禁

`.github/workflows/ci.yml` 对分支 push、pull request 和手动 `workflow_dispatch` 运行检查。只有 `refs/heads/main` 的 push / 手动运行，且以下所有 job 成功后，才调用 `.github/workflows/release.yml`：

- Linux/macOS/Windows 的 `check`（fmt、Clippy、全 workspace 测试、无默认 feature 测试与 HTTP smoke）以及独立并行的 `release-contracts`（原 Release profile 下的内核契约和 modules 分配预算测试）；
- CLI 协议 feature 矩阵与 kernel 契约矩阵；
- baseline / SIMD 的实际 WASM ABI 与 JavaScript 测试；release job 先显式 fetch 已锁定的 workspace 依赖，再进行离线共享边界检查，不依赖 CI 缓存恰好存在；
- 固定版本、校验 SHA256 后执行的 actionlint。

Rust 工具链固定为 **1.95.0**，CI 与 release job 显式使用相同版本，仓库及 source SDK 的 `rust-toolchain.toml` 也同步固定。升级时应同时修改工具链文件与两个工作流，并重新验证全部矩阵；不跟随 `stable` 自动漂移，也不放宽 `-D warnings`。

CI 的 Debug/test 构建不保留完整调试符号与增量编译对象，并将 Cargo 构建并行度限制为 4，降低多 feature 矩阵的磁盘／内存压力；测试断言、溢出检查、Clippy 严格级别和测试范围不变。Linux 综合检查前后记录磁盘与内存状态。正式 release workflow 的 profile 与优化配置不受这些仅用于 CI 的设置影响。

### CI 提速与缓存边界

- `check` 与 `release-contracts` 分别保留 Linux/macOS/Windows 三系统矩阵，彼此没有 `needs`，避免 Debug 与 Release 编译全部串行。发布调用同时依赖两者及其余全部质量门禁。原有 Release 测试命令、默认 features、thin LTO、`codegen-units=1` 和分配断言不变；这主要缩短关键路径，不承诺减少总 runner 分钟。
- 11 组 CLI feature 与 8 组 kernel feature 覆盖和并行执行保持不变。CLI 依赖缓存按 native / JavaScript 分桶，仅 main 的 `protocols` / `javascript,protocol-openai` 两个代表组合各自写入；kernel 缓存仅由 main 的 `protocols` 写入。其他组合与 PR 只恢复对应缓存，避免多个 job 争抢同一个不可变缓存，也不为 19 组 feature 各复制一份完整 target。缓存仍由 Cargo 校验，不能当作测试结果复用。
- CI 与 release 共用 `.github/actions/setup-wasm-bindgen`，独立缓存源码安装的 **wasm-bindgen-cli 0.2.129**。工具缓存只包含独立 install root，不包含 Cargo 凭证或项目 target；key 包含工具版本、OS、架构、runner image，不随项目 lockfile/profile 变化。使用固定 SHA 的官方 cache action，只允许 main 保存；每次实际运行 `--version`，缺失、不可执行或版本错误时按 `--locked` 重新安装并再次校验，验证失败不加入 PATH。
- 首次拆分／切换缓存仍可能冷构建，真实提速要在同一提交的冷／热缓存和实际并发额度下评估。本轮没有用专用低优化 profile 替代正式 Release，也没有取消源码 SDK 的独立空 target 解包构建或发布附件校验。

每次 main 更新分别构建、分别发布，不用会取消或替换待执行更新的全局 concurrency group。PR、非 main 分支和失败的 CI 不会创建版本或 Release。手动重跑同一 workflow run 不会生成第二个版本。

## 自动版本规则

读取 `src/core/Cargo.toml` 的 `MAJOR.MINOR.PATCH`，发布版本为：

```text
MAJOR.MINOR.(PATCH + github.run_number)
```

例如基线 `0.1.0`、CI run number `42`，发布 tag 为 `v0.1.42`，CLI `--version` 为 `restai 0.1.42`。run number 也包含其他 CI 运行，因此版本不保证连续。主/次版本由维护者按兼容性调整 manifest 基线。已有 tag 指向别的提交时失败，不强制移动或覆盖。

仅在临时 release checkout 内同步六个 Rust package、Cargo.lock 中的本地包和 JS bindings package.json；不写回 main、不额外提交、不触发版本机器人循环。tag 指向经 CI 校验的原始提交；GitHub 自动生成的 source zip/tar 仍是该提交的版本基线。需与二进制版本一致的源码时，使用单独附带的 **restai-sdk source 包**。

## 平台与产物

| 系统 | 架构 | Rust target | GitHub runner |
|---|---|---|---|
| Linux | x64 | `x86_64-unknown-linux-gnu` | `ubuntu-22.04` |
| Linux | ARM64 | `aarch64-unknown-linux-gnu` | `ubuntu-22.04-arm` |
| macOS | Intel x64 | `x86_64-apple-darwin` | `macos-15-intel` |
| macOS | Apple Silicon ARM64 | `aarch64-apple-darwin` | `macos-15` |
| Windows | x64 | `x86_64-pc-windows-msvc` | `windows-2022` |
| Windows | ARM64 | `aarch64-pc-windows-msvc` | `windows-11-arm` |

每个平台发布三份独立的包，Unix 使用 `.tar.gz`，Windows 使用 `.zip`：

1. **`restai-v<VERSION>-<TARGET>`**：Release 优化的 CLI 二进制（Windows 为 `.exe`）、默认配置、README、LICENSE。CLI 仅启用默认的三协议和 JavaScript，不含 `local-tokenizers`；本地 tokenizer 需自行显式启用 feature 构建。CLI 与下述全功能 SDK 使用独立 Cargo 调用，避免 SDK 的 `--all-features` 通过共享依赖合并回 CLI。
2. **`restai-embed-v<VERSION>-<TARGET>`**：网关 Rust Embed 的 `librestai_embed.rlib`、传递依赖 rlib/rmeta、所需的过程宏动态库、目标架构的原生链接库和编译器说明。全部 gateway/embed features 启用；它不是稳定 C ABI，不是可被任意语言直接加载的网关 `.so`。
3. **`restai-client-embed-v<VERSION>-<TARGET>`**：客户端转换/用量引擎的 C ABI v1 动态库、静态库、C 头文件及已有语言 bindings 源码：
   - Linux：`.so` + `.a`；
   - macOS：`.dylib` + `.a`；
   - Windows：`.dll` + `.lib` + `.dll.lib` 导入库。

另有两个跨平台包：

- **`restai-client-embed-v<VERSION>-wasm32-unknown-unknown.tar.gz`**：baseline / simd 两组 Node 和 Web 生成物、TypeScript 声明和 JS adapters；baseline 是不具备 SIMD 的宿主回退，不会自动替宿主选择。
- **`restai-sdk-v<VERSION>-source.tar.gz`**：保留 workspace/path dependencies 的 Rust SDK 源码，包含 kernel、gateway runtime、gateway Embed 和客户端 Embed / FFI。普通 Cargo 项目应优先使用这个包，以宿主自己的工具链、features 与依赖图重新编译。

source SDK 同时包含已跟踪的 `vendor/rquickjs-core`、`vendor/rquickjs-sys`、QuickJS C 源码、原始许可证与补丁来源记录，保留相对 path dependency。缺少 vendored manifest 或必需许可证时打包直接失败，不能只打包 workspace 后在下游静默改用未打补丁的 registry 依赖。 解包源码的 smoke 使用独立空构建目录，避免复用其他 checkout 的 Cargo 指纹而误判通过。

共 **20 个产物压缩包**，外加 `release-manifest.json` 与统一 `SHA256SUMS`。每个包内有 `build-info.json`，记录版本、提交 SHA、target 和 `rustc -Vv`。未包含未跟踪文件、本地 .env、账本、target、用户 `.orig` 备份或大体积 benchmark archives。

Windows 使用单一 async acceptor，将已注销 reactor 的非阻塞连接通过有界队列分发到各 current-thread worker；不把共享监听句柄同时放进多个 worker reactor。Unix 保留共享 listener 的 worker 拓扑。

Linux 为 GNU/glibc 构建，不是 musl 静态包；以 Ubuntu 22.04 / glibc 2.35 环境构建。macOS 最低 deployment target 为 11.0。Windows 使用 MSVC。二进制尚未做 Apple notarization 或 Windows Authenticode 签名；运行策略/SmartScreen/Gatekeeper 仍由部署者处理。

## Embed 使用边界

### Rust 网关 Embed

source SDK 解压后，以 path dependency 接入，例如：

```toml
[dependencies]
restai-embed = { path = "../restai-sdk-v0.1.42-source/src/embed", features = ["protocols", "axum"] }
```

预编译 rlib 仅适合同一 `rustc -Vv`、target、依赖身份与 feature 配置；不能把一个 rlib 当作通用的 Cargo 替代。独立 rustc 链接时需同时提供 `-L dependency=<SDK>/lib/deps` 和 `-L native=<SDK>/lib/native`，并匹配 `-C lto=thin -C opt-level=3`。原生库依据本次成功 Cargo 构建的 `build-script-executed.linked_paths` 收集，保留例如 Windows 的 `windows.0.52.0.lib`，不借用本机 Cargo registry 的链接路径，也不混入宿主架构的 build-script 产物。Windows 宿主仍需匹配 target 的 MSVC/Windows SDK 系统库。CI 会解压这个包，使用包内依赖编译并运行一个真正调用 Embed API 的 Rust 程序。

### 客户端 C ABI

将 `include/restai_client_embed.h` 和相同架构的 `lib` 交给宿主构建系统。动态加载时配置 rpath / loader path；所有返回 buffer 必须由 `restai_client_buffer_free` 释放。现有 bindings 的开发路径不等于安装路径，应按宿主项目设置 include/library 搜索路径。原生包不等于 iOS XCFramework、Android AAR 或 NuGet 包。

## 完整性、安全与失败恢复

- release jobs 在实际目标架构构建；必须通过提取后 CLI `--version` / 配置校验、原生 C ABI 转换以及 Rust Embed 链接测试。
- publish job 必须收齐六个平台三个组件及 WASM/source SDK，核对每包 SHA256 和内置提交/版本/组件/target；任何缺失、错版本、错提交都不发布。
- 只有 publish job 获取 `contents: write`；build jobs 为只读。使用当前 workflow run 的 artifact，不从其他 workflow 或不受信 PR 下载产物；第三方 Actions 固定完整 commit SHA。
- 先创建 Release draft，上传全部附件，确认完整后才公开。网络/上传失败保留 draft，重跑替换本流程的 draft assets；有无关附件时拒绝删除。已公开版本不修改、不覆盖。标准 Release draft 不是私人存储保险箱，不要向任何 artifact 上传秘密。
- `make_latest = legacy` 让 Latest 按语义版本决定，避免较旧 main 更新因构建较慢而最后完成时覆盖新版本。
- 无需额外 PAT 或发布 secret，使用当前仓库的 `GITHUB_TOKEN`。仓库/组织必须允许 GitHub Actions、这些 hosted runner 和 `contents: write`；tag 保护策略需要允许本流程创建版本 tag。发布只在配置提交并 push 到 main 后实际发生；本地验证不创建远端 tag/Release。

下载后可核验：

```sh
# 在所有 Release 附件所在目录
sha256sum --check SHA256SUMS
# macOS 如无 sha256sum 可用：
shasum -a 256 --check SHA256SUMS
```

## 本地维护与验证

```sh
python3 -B -m unittest discover -s scripts -p 'test_release.py'
# 已安装 actionlint 时：
actionlint
# 不发布，只构建和测试本机 target 的包：
cargo build --locked --release --target aarch64-apple-darwin \
  -p restai-embed -p restai-client-embed-ffi --all-features \
  --message-format=json-render-diagnostics > target/release-build.jsonl
cargo build --locked --release --target aarch64-apple-darwin \
  -p restai --bin restai \
  --message-format=json-render-diagnostics >> target/release-build.jsonl
python3 scripts/release.py native --version 0.1.0 --target aarch64-apple-darwin
python3 scripts/release.py smoke-native --version 0.1.0 --target aarch64-apple-darwin
```

`stamp` 会修改本地 manifest/lock，只应在临时 checkout 或工作副本执行；日常验证不需要调用它。`publish_release.py` 是唯一会写远端的脚本，不应在本机验证时携带真实 token 运行。
