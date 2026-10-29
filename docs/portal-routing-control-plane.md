# Portal 路由下发与管理面缺口（2026-10-28）

## 已接通的链路

`gateway-routing` 保存策略并在同一事务写 `CATALOG_CHANGED` →
`GET /api/billing/gateway/catalog` 返回 `models[].routing` → 网关校验 →
对当前本地 TOML 的每个 `portal_models = true` 入口编译模型路由 → 准备全部 worker → 原子换代。
旧请求继续使用旧代；非法引用、越界参数、准备失败均保留正在服务的代。

旧 Portal 不带 `routing` 时维持原先每模型一个通道；删除/禁用策略或禁用路由插件后，重新回到默认单通道。
策略被省略不表示禁用模型；模型下架须通过目录模型状态管理。

```json
{
  "version": "content-hash-includes-routing",
  "providers": [{
    "code": "lab", "protocol": "openai",
    "base_url": "https://lab.example/v1/chat/completions",
    "api_key": null, "byok": false
  }],
  "models": [
    {
      "id": "lab/public", "provider": "lab", "upstream_model": "public",
      "client_protocols": ["openai", "openai-responses"],
      "routing": {
        "strategy": "priority", "sticky": false, "migrate_on": [],
        "upstreams": [
          {"model": "lab/backup", "weight": 3, "max_inflight": 32,
           "failure_threshold": 5, "cooldown_ms": 2000},
          {"model": "lab/public", "weight": 1}
        ]
      }
    },
    {"id": "lab/backup", "provider": "lab", "upstream_model": "backup"}
  ]
}
```

- `strategy`：`weighted` / `least_inflight` / `priority`。优先级严格保留列表顺序；最多 16 个不同上游。
- `weight` 1..1000；`max_inflight` 1..65535；`failure_threshold` 1..1000；`cooldown_ms` 1..3600000。后三项缺省/null 使用网关默认值 256 / 3 / 1000。
- 锚点为携带 routing 的公开模型。上游只引用当前 catalog 已有模型，不递归执行被引用模型的 routing。实际请求模型/URL/密钥来自上游模型的 provider；授权和销售计价身份固定为锚点，不能因故障切换改变用户价格。供应商实际成本仍需独立观测/对账。
- 为每个 `(锚点模型, 上游模型)` 生成稳定的 `portal.route.<SHA-256>` deployment；不同策略参数互不污染。通道与默认模型继续共享 provider quota。
- 禁止锚点与上游混用预付费/BYOK；同一 BYOK 路由只能使用一个 origin，防止把调用者密钥发送到其他供应商。
- `sticky = true` 映射为 `api_key_model` 绑定；`migrate_on` 只支持 `circuit_open` / `deployment_invalid`。必须先由节点本地配置 `[routing.binding]` 的可信数据库路径与容量；未配置会拒绝该代，不远程创建任意路径。稳定 deployment ID 保持目录重排/权重修改后的通道身份。
- `client_protocols`（可选）：模型发布的客户端协议白名单，取值 `openai` / `openai-responses` / `anthropic`（不得重复）。声明后模型只挂载到本地 `portal_models` 入口中 client protocol 命中的入口；客户端协议与 provider 上游协议不一致时由网关内核在两种线格式之间自动转换（协议转换）。未声明（旧门户快照）保持挂载到全部本地入口。
- 入口路径、client protocol、脚本/filter 装载和本机资源权限仍归节点配置管理。此改动不是任意 HTTP 入口的远程创建接口——`client_protocols` 只能在节点已声明的入口里做筛选。新协议应先升级网关、后启用 Portal routing；旧网关严格拒绝未知字段。
- 自动目录换代挂在 CLI `run_config` 文件驱动生命周期；直接 SDK `run/run_until` 与 Embed 宿主不会因此自动获取热更新能力，需要宿主显式调用 merge/reload。不能把“共享编译器支持”说成“所有宿主自动同步”。

## 原始缺口清单（实施前）

下表保留首次分析时的状态。上游/身份限额、生效回执、供应商关联、模型能力、通道运维、请求界限和发布/灰度/回滚已补充实现，当前协议与边界以 [动态控制面](portal-control-plane.md) 为准。未完成项不要依据此历史清单推定已经实现。

| 优先级 | 配置/控制项 | 当前状态与缺口 | 建议下发边界 |
|---|---|---|---|
| P0 | 上游共享配额 | catalog provider quota 仍固定并发 256；deployment 原生支持 RPM、TPM、输入/输出界限，但目录没有字段 | provider 级 shared quota + channel 级 rate/tokens；声明多节点分片或中心租约语义，不能每节点复制全局额度 |
| P0 | Key/租户运行限额 | resolve 已有身份、route/model allowlist，grant 已有资金/Token 限额；这些不等于 RPM/TPM/在途并发/读取并发策略 | 在按需 resolve 返回带版本的最小 policy；不下发全量用户或原始 Key 目录。IP allowlist 的可信客户端 IP 传递需明确，不能信任任意转发头 |
| P0 | 配置生效反馈 | 有内容哈希、changes、原子代切换；Portal 不知道每个节点实际采用哪版、拒绝原因或落后多久 | 节点上报 desired/applied version、脱敏错误码、能力/schema 版本、最后成功同步时间；接入 readiness/告警 |
| P0 | 供应商对账关联 | `portal.supplier_routes` 仍以完整实际 URL 在节点本地配置；动态换供应商不会自动补关联 | 从可信 provider/deployment 下发 supplier ID，并固化到请求/财务事件快照；不能由客户端指定或只凭 URL 猜配 |
| P1 | 入口协议和模型能力 | 入口来自本地 TOML；模型已可下发 `client_protocols` 白名单（chat/responses/messages 三协议）筛选本地入口并启用协议转换，但入口路径本身与 media/embedding 等专用端点仍不能按模型分别发布 | 下发经节点 allowlist 允许的 route profile、支持端点、模态/工具/流式能力、模型上下文/输出界限，防止把所有模型盲挂到所有入口 |
| P1 | 通道运维与密钥轮换 | 有目录启停、内存凭据快照、熔断参数；缺独立 drain、临时禁用、密钥版本/轮换反馈 | 只下发认证后的写只密钥/可信引用与版本；不回显日志、审计、浏览器，不远程指定任意 env 名、请求头或文件路径 |
| P1 | 超时和安全的请求策略 | 连接/首包/流空闲/请求大小等由节点配置；filter/plugin 由节点注册 | 发布有界业务策略并受本机硬上限约束；仅引用已安装的插件版本，不执行目录携带的任意脚本 |
| P1 | Token 计数元数据 | tokenizer 文件与模板、count endpoint、BYOK 估算价仍由本地配置 | 下发可信 tokenizer ID/hash、能力和价目版本；文件走独立可信分发；count endpoint 保持同推理 origin |
| P1 | 发布可靠性 | 当前是单一内容快照，没有节点 ACK、灰度/回滚、环境/节点分组；目录读取失败保留旧代 | 环境/节点作用域、单调 revision、签名/有效期和回滚记录；串行/合并更新防乱序；changes 游标缺口需要周期全量校准 |
| P2 | 可观测性策略 | 本地 observability/logging 参数、Exporter 配置与采样未纳入 catalog | 下发采样、脱敏、告警标签等白名单；WAL、日志目录、Exporter 凭据与任意网络目标仍受节点约束 |
| P2 | 媒体任务与语音计费 | Portal 价目协议可表达媒体单位，但视频任务/语音桥接的在线 grant/settle 生命周期尚未完整接通 | 需要任务所有权、跨请求授权、终态幂等与价格快照，不只是给 catalog 再添字段；未完成仍失败关闭 |

## 不应直接远程覆盖

监听地址、worker、全局内存/连接硬上限、本机文件路径、CA 信任、WAL 与服务认证凭据应保留在节点部署配置。
Portal 可以发布目标业务策略，但不能无约束替换整个 TOML，也不能复制钱包余额或把不可变 grant 价格快照改为实时浮动价。

## 验证

网关：`cargo test --offline --locked -p restai-gateway-runtime --features protocols config::catalog --lib`。
真实 HTTP 换代：构建 CLI 后运行 `python3 -B scripts/test_portal_routing.py`（本机 mock Portal/上游，不需要 PostgreSQL）。
Portal：使用 `.node-version`/packageManager 指定版本运行 `pnpm check`；数据库生成/集成必须保持迁移一致性，不能重写已应用 SQL 来绕过检查。完整集成需要显式 `_test` PostgreSQL。

可直接使用 [最小动态配置示例](../src/core/examples/portal-routing.toml)。
