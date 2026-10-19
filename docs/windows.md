# Windows 平台适配

## 运行时与性能边界

- Linux / macOS / Windows 复用同一套 Tokio/Mio、HTTP 状态机、SSE、协议转换、SIMD JSON 和借用缓冲区实现；Windows 底层为 IOCP 适配，不手写第二套业务状态机。
- 保留每 worker 独立 current-thread runtime、上游连接池和 buffer pool；连接/在途请求信号量仍全局共享。未额外引入单 acceptor、无界分发队列或热路径 channel。
- 监听 socket 先克隆，后在所属 runtime 注册；连接始终由接收它的 reactor 读写，不在多个 runtime 之间迁移已注册 I/O。测试覆盖两个 reactor 各自的 accept、从空闲到就绪，以及其中一个 clone 关闭后剩余 clone 继续工作。
- 这些测试必须在 Windows runner 上实际执行才构成 IOCP 验证；本机 macOS 的测试或 Windows 类型检查不能替代。
- 没有 Windows 性能/RPS/长流 soak 数据，也不宣称 Windows 与 Linux 的吞吐或内核拷贝次数相同。

## 监听绑定策略

`src/core/src/runtime/platform.rs` 将平台差异限制在启动/控制路径：

- Unix：保留 `SO_REUSEADDR`。
- Windows：显式禁用 `SO_REUSEADDR`，避免本项目原先允许重用活跃端口的错误策略；同时对监听 socket 设置 no-inherit。
- 所有平台：非阻塞、绑定后监听；不启用 `SO_REUSEPORT`。

这里选择与 Rust std / Mio 一致的默认 Windows 复用策略。**禁用 SO_REUSEADDR 不等于设置 SO_EXCLUSIVEADDRUSE**，不宣称可以阻止另一个显式启用复用的恶意进程抢占地址。当前 socket2 版本没有该选项的安全 API；没有为它引入本项目自己的 unsafe FFI。受同机不可信进程威胁的部署还需操作系统隔离/访问控制，或后续引入经审计的独占绑定接口。

Windows 快速重启也不应依赖 Unix 的 TIME_WAIT 重绑定语义。smoke 为先后启动的网关和插件分配不同端口，而不是重新打开监听复用。

## 退出控制

控制台模式监听以下事件，并在启动 worker、暴露 healthz **之前**注册：

| 平台 | 退出来源 |
| --- | --- |
| Unix | SIGINT / SIGTERM |
| Windows | Ctrl-C / Ctrl-Break / Ctrl-Close / Ctrl-Logoff / Ctrl-Shutdown |

收到事件后：停止 accept → 连接 graceful_shutdown → 等待已有响应/SSE → 超过 `shutdown_timeout_secs` 后中止剩余连接 → join 所有 worker。

注意：

- 关闭窗口/注销/关机由 Windows 施加强制退出期限，可能早于配置的 drain 超时；不保证长流一定完成。
- `Stop-Process`、Python `terminate()` / `kill()`、任务管理器结束进程不能验证优雅退出。
- Windows Service 的 SCM STOP 不是 console event；当前二进制不包含 SCM dispatcher，不能当作已实现完整 Windows Service 安装/管理。
- 嵌入式或服务宿主应使用 `runtime::run_until`，在自己的服务控制回调中触发取消。例如：

```rust,no_run
use restai::{config::Config, plugin::Registry};
use tokio_util::sync::CancellationToken;

async fn serve(config: Config, service_stop: CancellationToken) -> restai::Result<()> {
    // SCM 宿主自己注册 dispatcher；在 SERVICE_CONTROL_STOP 中 cancel 此 token。
    restai::runtime::run_until(config, Registry::builtins(), async move {
        service_stop.cancelled().await;
        Ok(())
    }).await
}
```

`run_until` 不安装 console handler；控制源返回错误仍会 drain/join。调用方应触发并等待返回，而不是直接 abort 外层 Future；直接 drop 只保证触发 worker 取消，不提供异步 join 完成通知。

## 配置重载

在配置目录运行 `restai.exe` 默认读取 `restai.toml`；修改后在另一终端、同目录运行 `restai.exe -s reload`。自定义路径用 `restai.exe -c C:\path\gateway.toml -s reload`。控制使用带随机令牌的 loopback TCP，并不依赖 Unix 的 SIGHUP 或 Windows console events；退出事件仍专门负责 drain。

配置旁的 `*.control.json` 含控制令牌，Windows 下继承父目录 ACL，配置目录必须可写且仅向可信用户开放。正常退出清理；强杀后不要直接抢占其他实例的控制文件，核实旧进程已退出再删除残留。路由和 JS 等按请求快照更新，监听地址/worker/全局并发额度变更被拒绝并要求重启。跨平台进程回归位于 `src/core/tests/reload.rs`，仍需 Windows runner 实际执行验收。

## Windows 本机验收（PowerShell）

安装 stable Rust 的 MSVC 工具链及 Visual Studio C++ Build Tools/Windows SDK，并安装 Python 3。

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo test --locked --release --test json
cargo build --locked --bins --examples
python -m unittest discover -s scripts -p "test_*.py"
python scripts/smoke.py
```

smoke 的 Windows 行为：

1. 识别 `.exe`，支持 `CARGO_TARGET_DIR`，临时 TOML 使用 UTF-8。
2. 若 CI 未附着控制台则临时分配一个，在所有子进程清理完毕后释放；不脱离原有控制台。
3. 每个子进程使用 `CREATE_NEW_PROCESS_GROUP`，Ctrl-Break 定向发送给它的进程组，不广播给整个 CI runner。
4. 子进程日志写临时文件，避免并发请求日志写满 pipe 后死锁。
5. 双 worker 和插件分别执行 24 次混合 JSON/SSE 请求；再开启一条 SSE，首个文本 token 后发送退出事件，要求剩余文本和 `[DONE]` 完整到达且退出码为 0。
6. ExitStack 清理所有自建子进程；超时后的 kill 仅用于清理，不作为测试通过依据。

`.github/workflows/ci.yml` 已纳入 `windows-latest`；远端 CI 的实际运行结果需另外查看。macOS → Windows 全项目交叉编译还需要目标 C 工具链/SDK，因为 rustls 的 ring 后端包含 C/汇编；仅安装 Rust target 不足以保证完成。
