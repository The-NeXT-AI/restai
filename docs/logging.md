# Access log 与 Error log

日志模块位于 `src/gateway_runtime/src/observability/logging/`，独立 HTTP 服务和嵌入网关共享请求日志实现。它与 `[observability]` 的计量报告独立，不要求开启指标、usage 解析或财务记账。

设计借鉴 Nginx 的 access/error 分流、严重程度过滤、多输出目标与 syslog 转发；不解析 Nginx 配置，也不声称实现其全部 `log_format` 变量。默认两类日志都关闭，保持已有运行行为；CLI 原有的非阻塞 tracing 控制台输出仍保留。

## 配置

```toml
[logging.access]
enabled = true
format = "json" # json 或 combined（隐私收敛的 combined 扩展格式）

[logging.access.output]
queue_capacity = 4096
flush_interval_ms = 100

[[logging.access.output.targets]]
type = "file"
path = "logs/access.log"
max_bytes = 104857600  # 100 MiB；0 表示关闭大小轮换
interval_secs = 86400 # 打开文件后经过的时间；0 表示关闭时间轮换
keep = 7             # access.log.1 最新，最多保留到 .7；0 不保留历史

[logging.error]
enabled = true
level = "warn"
format = "json" # json 或 text

[logging.error.output]
queue_capacity = 4096
flush_interval_ms = 100

[[logging.error.output.targets]]
type = "file"
path = "logs/error.log"
max_bytes = 104857600
interval_secs = 86400
keep = 7

# 同时发送到本机 collector；也可用于 access.output.targets。
[[logging.error.output.targets]]
type = "syslog"
address = "127.0.0.1:514" # 必须是 IP:port，IPv6 使用 [::1]:514
facility = 23           # local7，范围 0..=23
tag = "restai"         # 1..=48 个 ASCII 字母/数字/_/-
```

独立服务的相对文件路径以配置文件所在目录为基准；父目录在准备阶段自动创建。嵌入 API 中必须使用绝对日志路径，避免隐式依赖宿主当前目录。文件默认使用 Unix `0600` 创建，已有文件不会擅自改权限。启用的日志必须配置 1..=8 个目标，队列容量为 1..=65536，刷新间隔为 1..=60000 ms。目标还支持 `{ type = "stdout" }` / `{ type = "stderr" }`。

`level` 使用 Nginx/syslog 顺序：`emerg`、`alert`、`crit`、`error`、`warn`、`notice`、`info`、`debug`。阈值包含自身和所有更严重的级别。CLI tracing 的 ERROR/WARN/INFO/DEBUG/TRACE 对应 error/warn/info/debug/debug；其控制台 `RUST_LOG` 过滤与 error log 阈值独立。

## Access 字段与生命周期

JSONL 每个终结请求一行：

- `log_type = "access"`，`time_unix_ms` 为开始时间。
- `request_id`：网关生成的标识，与响应 `x-request-id` 一致（不是信任客户端传入的标识）。
- `remote_addr`：可信传输扩展中的直连 IP；不读取 `X-Forwarded-For`。宿主不提供 `TransportPeer` 时为 null。
- `method`、`uri`（仅路径）、`protocol`、`status`。
- `phase`：`completed` / `cancelled` / `failed`。
- `request_time`：秒，包含处理及响应体生命周期，不只是上游响应头耗时。
- `request_bytes`：实际消费的请求 body 帧字节数，不含 HTTP 头；提前拒绝而未消费时可为 0。
- `body_bytes_sent`：交给下游传输的响应 body 帧字节数，不含 HTTP 头，**不代表 socket ACK、内核写入或客户端已消费的字节**。

普通 JSON、未知路由、鉴权/限流拒绝、操作端点和 SSE 都走同一记录路径。CLI 的 health/readiness/metrics 端点也记录。响应头之前取消使用 499；响应头之后取消/流错误保留实际响应状态（如 200），由 phase 区分结果。空 body 能完成，固定长度 body 不依赖额外一次 EOF poll；日志在响应 body 生命周期结束时提交。宿主/实例生命周期或宿主元数据校验等引擎入口之前的拒绝、HTTP 解析失败和嵌入实例停机后拒绝不属于引擎 access log；连接级错误由运行日志处理。WebSocket 升级按 HTTP 握手记录，不计入升级后的双向消息流量或整个会话时长。

不记录 Authorization、Cookie、查询参数、请求/响应体、referer 或 user-agent；路径仍可能包含业务 ID，请按业务需要设置采集端脱敏和留存。路径最多 1024 UTF-8 字节、消息最多 2048 字节，单记录最多 16 KiB；超限记录整条丢弃，不输出损坏 JSON。JSON 使用标准转义；text/combined 转义控制字符、引号和反斜杠，避免换行注入。

combined 使用 UTC `dd/Mon/yyyy:HH:mm:ss +0000` 时间，并附加 `request_id`、`request_time` 和 `phase`；远端用户、referer 和 user-agent 固定为 `-`，因此它是 combined 风格而非 Nginx 字节级兼容格式。

## Error 字段与宿主边界

错误 JSON 包含 `log_type = "error"`、`time_unix_ms`、`level`、`target`、`message`、可选 `request_id` / `status`。请求取消和 4xx 默认为 warn，5xx 与响应体错误为 error；使用静态分类描述，不序列化原始请求或上游错误对象。

CLI 安装额外 tracing layer，将本项目运行事件路由到当前配置的 error sinks（如启动、重载、连接失败）。只提取有界 message 与数字 request_id，不把任意 tracing 字段或原始 error Debug 值转存。应用自行写入 message 的内容仍由应用负责脱敏。配置尚未成功准备的启动错误只能到原有 stderr/console。

嵌入模式不安装/替换进程全局 subscriber；请求错误仍自动记录，宿主其他运行事件应由其自己的 tracing/日志系统处理。`restai::logging` / `restai_embed::logging` 暴露配置类型，内置日志 sink 状态通过现有 `control.metrics()` 查看。

## 轮换与多 worker

- 大小和时间条件任一满足即在**下一条记录前**轮换，整条记录不会拆开。单条超过 max_bytes 时允许独占一个文件，避免无限轮换。
- 时间使用打开文件后的单调时钟，不保证自然日零点轮换；重启/重开会重新计时。空闲文件不会单独生成空归档。降低 keep 后，旧配置遗留在新保留范围之外的归档需管理员另行清理，避免误删新的其他输出文件。
- 内置轮换无需外部工具。Unix 上同时支持外部 rename/create，最迟下一次刷新检测 inode 后重开；copytruncate 也会重新同步大小，但不提供跨进程轮换原子性。Windows 内置轮换会先关闭文件；外部改名检测不承诺与 Unix 等价。
- 同一实例中的 worker 与重载代际复用单个文件写入线程，不让多个线程各自重命名同一文件。不同进程/不同嵌入实例应使用不同文件，或通过 stdout/syslog 汇聚。
- access、error、各自数字备份、telemetry report 和财务 journal 不能互相覆盖；检查规范路径及 Unix inode 别名。
- 开关、格式、错误级别及新目标可以重载；旧 SSE 保留原配置。已有且仍存活文件的 rotation/queue/flush 参数不能原地重载，需改用新文件路径或重启。重载失败继续使用旧快照。

## 接入日志平台

1. **文件采集**：推荐 JSONL，交给 Fluent Bit / Vector / Filebeat / OpenTelemetry Collector，再由采集器负责协议转换、TLS、认证、重试和持久化。适用于 Elasticsearch/OpenSearch、Loki、Splunk 及云日志服务。
2. **容器标准流**：目标选择 stdout/stderr，由容器日志驱动或 sidecar 转发。CLI 原有 tracing console 仍输出到 stdout；严格 JSON-only stdout 采集时设置 `RUST_LOG=off`，access 用 stdout、error 用 stderr。嵌入模式没有内置 console subscriber。
3. **Syslog**：RFC 5424 UDP，每条一数据报，包含 facility/severity、tag 和进程 ID；timestamp/hostname 用标准 NILVALUE `-`，事件时间保留在 JSON 中。默认推荐发往本机 collector，由 collector 做持久化、TLS/TCP 与远端平台认证。

本版本**没有**平台专用 API、原生 OTLP/HTTP、syslog TCP/TLS、磁盘 spool 或 exactly-once 保证。UDP 可丢包或乱序，内核接受数据报不等于平台收到；公网传输请通过受控 collector。

## 故障与验证

每个目标独立有界队列与后台线程，生产请求只 try_send，慢目标不会阻塞请求或其他目标。队列满、超长记录、写入失败均 best-effort；失败后继续尝试后续记录，不无限重试旧记录。刷新只到操作系统，不执行 fsync，不替代财务 journal。

现有 metrics 导出额外包含：

- `restai_log_sink_healthy{sink="0"}`：最近操作结果。
- `restai_log_sink_dropped_total{sink="0"}`：入队失败/超长/直接写失败。
- `restai_log_sink_write_errors_total{sink="0"}`：写/刷/重开错误次数。缓冲区刷盘失败无法逐条精确统计丢失数量，应同时监控这个计数。

sink 顺序为 access targets 后接 error targets；重载可能改变编号。关闭时按共享截止时间进行有界刷新，不 join 可能阻塞的写线程；崩溃、磁盘故障或持续堵塞都可能遗失日志。

```sh
cargo test -p restai-gateway-runtime --lib observability::logging
cargo test -p restai-embed --test logging
cargo test -p restai --test logging
```

设计参考：Nginx 官方 `ngx_http_log_module`（access_log/log_format）、`ngx_core_module`（error_log）和 syslog 文档。这里只复用设计语义，不依赖 Nginx 运行进程。
