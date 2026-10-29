# Portal 动态控制面

实现：2026-10-28。覆盖上游配额、Key/租户运行限额、配置回执、供应商关联、模型能力及发布运维。

## 使用与升级

1. 先在 Portal 按既有迁移流程部署 `20261028130000_gateway_control_plane`，再部署 Portal 代码；不要改写已应用 SQL。测试只在随机 `_test` 库执行过迁移，本次没有修改业务数据库。
2. 升级网关。配置参见 `src/core/examples/portal-routing.toml`；`[portal]` 的 `environment`、`node_group`、`node_id` 是本机部署身份，与管理端作用域一致。
3. Portal「路由调度」页新增「网关控制面」：载入环境/节点组，编辑 JSON，选择目标节点和灰度百分比，发布。空目标列表表示整个节点组；百分比通过环境/组/节点 ID 的稳定 SHA-256 桶选择，不按请求随机。
4. 查看节点 `desired/applied version/revision`、脱敏错误码、能力、凭据版本和最后同步/上报时间。每个 boot 单独保存，同一 boot 内 sequence 单调增长，数据库拒绝迟到序号覆盖新状态。界面同时显示当前期望的非秘密凭据版本，并标记各节点的凭据是否匹配。
5. 回滚选择历史内容，**追加一个更高 revision**，不是降低 revision。界面回滚按钮明确发布到当前组全部节点；API 可指定灰度目标。

无发布记录时不下发 control，旧的 provider/model/routing 行为保留。已启用控制面后，网关拒绝更低 revision；移除限制应发布更高版本的空配置，不通过删除历史来回退。版本失败保留旧代，但 readiness 不再报告配置健康。

## 管理接口

均需正式系统管理员、浏览器会话和既有 Origin/CSRF 校验，写入事务内重新检查角色；bootstrap 凭据不能发布。

- `GET /api/billing/gateway/control?environment=default&node_group=default`：最近 50 个不可变版本和最多 256 个节点 boot 状态。
- `POST /api/billing/gateway/control/publish`：完整配置替换，`expected_revision` 为当前作用域最新 revision（首次为 `"0"`）；并发编辑冲突返回 409。
- `POST /api/billing/gateway/control/:revision/rollback`：从同作用域历史内容追加新版本，亦须 expected_revision。

发布示例（先创建真实 provider/model，Key/租户 ID 取自真实记录）：

```json
{
  "environment": "default",
  "node_group": "default",
  "expected_revision": "0",
  "targets": {"nodes": ["gateway-routing-1"], "percent": 100},
  "config": {
    "limits_scope": "per_node",
    "providers": [{
      "code": "lab",
      "state": "active",
      "limits": {"max_inflight": 32, "requests_per_minute": 1200},
      "supplier_id": "supplier-a"
    }],
    "channels": [{
      "model": "lab/model-a",
      "limits": {"max_inflight": 8, "tokens_per_minute": 100000,
                 "max_input_tokens": 4096, "max_output_tokens": 1024}
    }],
    "models": [{
      "model": "lab/model-a",
      "capabilities": {"client_protocols": ["openai", "openai-responses"],
                       "modalities": ["text"], "streaming": true, "tools": false,
                       "max_input_tokens": 4096, "max_output_tokens": 1024}
    }],
    "keys": [{"id": "7", "limits": {"max_reading": 2, "max_inflight": 4,
                                      "requests_per_minute": 60}}],
    "tenants": [{"id": "1", "limits": {"max_reading": 8, "max_inflight": 16,
                                          "requests_per_minute": 240}}],
    "request_limits": {"max_request_bytes": 1048576, "body_timeout_secs": 20,
                       "stream_idle_timeout_secs": 60, "max_stream_secs": 300}
  }
}
```

`config` 的省略数组/字段使用空配置；不是局部 PATCH。供应商 ID 必须存在于节点运营方的 Portal `SUPPLIER_RECONCILIATION` 可信源配置；仅配置字段不会凭空创建对账连接器。

## 网关服务协议

使用独立 GATEWAY_SERVICE_TOKEN，不接受浏览器凭据或客户 Key。

- catalog 增加经过作用域校验的可选 `control`，仅包含当前节点实际生效的投影：revision、scope、provider/model/channel 策略和请求界限。Key/租户列表**不进入 catalog**。
- resolve 按需返回 `runtime_policy.key` / `runtime_policy.tenant`，每项是 `{revision, limits}`；来自同一作用域命中版本。显式空 limits 可移除先前限制，但不会重置当分钟已用量。
- `POST /api/billing/gateway/status` 上报 node/boot、schema、desired/applied、状态、标准错误码、同步时间和非秘密的凭据版本。状态重试和结算 WAL 独立，不把遥测 ACK 当资金 ACK。
- catalog 按 changes 事件拉取，也按 `catalog_poll_secs`（默认 30 秒）周期校准，避免遗漏事件后永不更新。status 默认每 10 秒发送，单航班、失败后重试。
- 新目录到达会失效认证缓存；可信源 IP 参与 HMAC 缓存键。源地址仅来自 CLI transport 或受信宿主的 TransportPeer，忽略 X-Forwarded-For；代理后的真实 IP 必须由宿主受信边界处理。
- 目录更新用有界 latest-value watch 通道合并，与手动 reload 共用发布锁；准备后再次确认目录仍最新，不能晚到覆盖新代。

## 限额语义与安全边界

- **所有运行额度均为每节点、进程内额度，不是分布式全局限额。** 由管理员按节点/组分配份额；多个节点部署同一数值会各自拥有该每节点份额。节点进程重启会重置运行计数，但不会重置持久化资金、旧 grant 或 UNKNOWN 暴露。
- RPM/TPM 是单调时钟的固定 60 秒窗口，不是滑动窗口。提高、降低或删除限制都保留当前窗口已消耗数；迟到的旧 resolve 不能覆盖较新策略。新窗口才清零。
- Key/租户先限速并获取读取槽，读完再换成在途槽；同一身份的 MCP 多轮共用并发槽，Token 按每轮计入。Provider/channel 限制跨 worker、公开别名和热更新共用实际通道作用域。
- 请求级身份 TPM 和供应商 RPM/TPM/并发在同一临界区校验和扣减；失败不会只扣一半，放弃请求释放并发槽。运行作用域数量受 cache_capacity 约束，满载失败关闭，不通过淘汰有债务的 bucket 重新发放突发额度。
- TPM 保守预留已验证的输入上界 + 显式输出上界；不把字符估算冒充 Token 数，且不按未证实的成功量退款。BYOK 若没有可证明的输入界限则拒绝启用 TPM。供应商违反声明的 Token 界限将导致协议失败；此机制不声称可以在任意不守约上游中做到逐 Token 截止。
- `max_input_tokens` 是可信模型/通道的契约界限，不是自动 tokenizer 精确测量。具体模型的可信上下文界限须由运营者核验；更细输入拒绝需要已配置的计数能力。
- model client_protocols 只能缩小本地 `portal_models` 入口暴露集合，不能新增任意 HTTP 路径或装载插件。公开模型与实际通道能力取交集；streaming/tools 在调用前检查；模态通过现有协议解码器的 canonical Content/MediaKind 校验，不搜索任意 JSON 字符串猜模态。
- `draining` 排除新调用候选，保留已经发送请求的旧快照；`disabled` 可携带 disabled_until_ms，时间到后可恢复；全候选不可用不会尝试拨号。暂时排空与模型下架不同，不删除财务历史。
- supplier_id 固定在所选通道及每轮请求的 Ticket/WAL 事件中；不会修改共享 PortalConfig 或要求重启，也不允许客户指定。销售计价仍固定锚点模型，不改历史价格。
- 凭据继续通过 provider 写只管理接口和受保护 catalog 分发，不写入控制发布历史。credential_version 是服务端生成的 HMAC 标识，ACK 不回传密钥。供应商密钥轮换仍通过原写只接口；灰度配置不等于在发布历史保存多套密钥。
- request_limits 只取远程业务值与本地值的更小者，不能抬高本机硬上限。listen、workers、内存/连接硬上限、磁盘路径、CA、WAL、服务认证和任意脚本不接受远程覆盖。
- desired/applied 不一致或被拒绝时 `/readyz` 不就绪；启用控制面后，超过本地 control_max_stale_secs（默认 120 秒）未成功同步亦不就绪。旧代仍按保留快照处理已有请求；就绪失败不抹去费用或回滚在途响应。

Embed/SDK 可调用 GatewayConfig.apply_portal_catalog，再通过宿主 reload 发布，元数据与内存 secrets 在转换中保留；自动拉取/回执钩子仍由 CLI 文件驱动生命周期安装，其他宿主需显式安排生命周期。

## 验证与未覆盖项

- `python3 -B scripts/test_portal_routing.py`：真实 CLI/HTTP + mock Portal/上游，包含热更新、MCP 共用逻辑之外的请求执行、ACK、drain、模型能力、RPM/TPM、可信 transport 与伪造转发头隔离。
- Rust 单元测试检查多 worker 共享计数、版本变化不重置额度、读取/在途槽释放、TPM 拒绝不消耗供应商 RPM、原生媒体类型校验，以及完整 Key/不同可信来源的缓存键隔离。
- Portal control-contracts 测试检查边界、禁止秘密/路径、稳定灰度桶、凭据版本与状态契约。
- gateway-control.integration 在随机 `_test` PostgreSQL 中实际部署迁移，验证事务、灰度、回滚、CAS、角色复核、audit/outbox 原子性；测试后清理数据库。

未把本次控制面工作等同于全局配额租约、任意远程入口/脚本、签名离线配置包、媒体任务/语音在线资金生命周期、遥测采样下发或 tokenizer 文件分发。这些不受上述接口隐式授权；原失败关闭约束继续生效。
