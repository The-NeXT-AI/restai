# 网关直连 PostgreSQL 计费

同一组网关可以只依赖 PostgreSQL 和本地配置完成鉴权、预留、扣款、退款及对账。启动、授权和结算均不调用 Portal。适合需要共享预付账户，又希望网关能在 Portal 停机期间独立工作的部署。

## 选择账本

| `[billing_backend]` 的 type | 配置来源 | 余额与结算记录 |
|---|---|---|
| `local` | `[access]` 和 `[access.accounting]` | 本机独占日志 |
| `postgres` | 同上，加数据库连接密钥引用和账本 ID | PostgreSQL 中的 `restai_ledger`，各节点各有一份持久待提交文件 |
| `portal` | `[portal]` | 原 Portal HTTP 授信、结算和重投协议 |

原配置可以省略选择器。直连和本机模式使用相同的 Key、账户、租户、计价合同与模型权限。多节点要对齐 ID、Key 密钥、价格版本、上游与租户归属。RPM、并发以及网关进程的 TPM 限制仍按实例执行，账户余额、日月消费和 Token 限额按共享账本执行。

**一个账户只选择一个扣款来源。** 直连模式使用独立的数据库表和本机鉴权。现有 Portal 的 Key、模型目录、余额和订单不会自动导入或同步。即使共用同一台 PostgreSQL 服务器，Portal 的 `BillingAccount` 仍是不同的账本。原 Portal 模式不会在请求失败后自动切换到新账本。需要使用新账本的充值服务可以调用下文的数据库函数。

## 初始化

1. 用仓库锁定的 Rust 工具链编译。直连功能依赖 SQLx 0.9，要求 Rust 1.94 或更高。常规本机和 Portal 构建不需要该功能。

   ```sh
   cargo build -p restai --release --locked --features postgres-ledger
   ```

2. 用数据库所有者执行 [SQL 迁移](../src/gateway_runtime/sql/postgres-ledger.sql)。使用已经选定的 PostgreSQL 数据库，命令从标准 PostgreSQL 环境变量读取连接参数。

   ```sh
   psql -X -v ON_ERROR_STOP=1 -f src/gateway_runtime/sql/postgres-ledger.sql
   ```

3. 创建长期使用的逻辑账本。网关不会自动创建根记录。以下假定已配置独立的网关登录角色 `gateway_writer` 和可信的充值服务角色 `billing_credit`。

   ```sql
   INSERT INTO restai_ledger.roots(ledger_id) VALUES ('example');
   GRANT USAGE ON SCHEMA restai_ledger TO gateway_writer;
   GRANT SELECT, UPDATE (head) ON restai_ledger.roots TO gateway_writer;
   GRANT SELECT, INSERT ON restai_ledger.events, restai_ledger.receipts TO gateway_writer;
   GRANT SELECT, INSERT, UPDATE (spent_quanta, held_quanta)
       ON restai_ledger.accounts TO gateway_writer;
   GRANT USAGE ON SCHEMA restai_ledger TO billing_credit;
   GRANT EXECUTE ON FUNCTION restai_ledger.credit(text,numeric,text,numeric,text)
       TO billing_credit;
   ```

   写入角色在此数据库内是受信任的账本写入方，表权限涵盖同一 schema 的所有账本。互不信任的环境使用独立数据库和凭据。网关不需要数据库所有者、建表、删除事件或调用充值函数的权限。

4. 从[完整配置](../src/core/examples/postgres-ledger.toml)开始。把 `RESTAI_LEDGER_URL` 配置在 SecretProvider 或环境变量中。非回环 TCP 连接使用 `sslmode=verify-full`，部署对应的可信证书。连接字符串不得复用为推理、鉴权或遥测密钥。为每个实例提供独立、持久、可写的待提交文件，保留相同的 `ledger_id`。

   ```toml
   [billing_backend]
   type = "postgres"
   url_secret = "RESTAI_LEDGER_URL"
   ledger_id = "example"
   lease_quanta = 240000
   lease_tokens = 240

   # 修改已有 [access.accounting] 段中的 journal
   # 节点 A 使用 "node-a.pg-outbox"，节点 B 使用 "node-b.pg-outbox"
   ```

   示例还需 `RESTAI_ACCESS_PEPPER` 和 `RESTAI_CLIENT_SECRET`。示例的 Key ID 为 7，后者为 32 个随机字节的 64 位十六进制编码，客户端凭据形如 `Bearer 7.<secret>`。示例价格、上游和模型上限只用于本地验证。

5. `--check` 做静态校验。正式启动还会验证数据库版本、账本身份、节点文件和账户策略。账户只在首次加入该账本时使用 `initial_quanta`，修改初始额度重启会被拒绝。不要删除根记录、历史事件或复用其他账本的文件。

## 额度、入账和恢复

- 金额以十亿分之一货币单位计入余额，`1 USD = 1000000000 quanta`。结算记录保留原来的十进制 `charge_peta` 精度，按原规则向上取整到 quanta。
- 账户的 `grant_quanta` 是所有节点尚未核销的冻结总上限。每个节点按 `lease_quanta` 和 `lease_tokens` 分批申请。补充时可以为一笔更大的合法请求申请足够的额度，仍受全局余额和限额约束。Token 分配适用于配置了日或月 Token 限额的账户。预热额度会占用可用余额，建议按并发节点数和请求上限设置，避免首个节点占满额度。
- 网关只使用数据库已提交的本节点额度。热请求沿用内存预留和后台批量结算。冷账户或需要补充额度时可能先返回 `grant_not_ready`，这类请求尚未发往上游。不同节点不能借用仍在另一节点手中的额度。
- 后台线程独占数据库连接。启动时先分页重放不可变历史记录。修改时对指定账本根行加锁，同步新增事件，检查余额、日月限额和授权，再把事件、幂等回执、余额更新和账本位置一起提交。单个账本的写入按批次串行，历史重放耗时随事件数量增长。此版本没有历史归档或快照压缩。
- 本机文件在数据库模式下保存账本标识及一批待提交记录。写入线程先同步文件，再提交数据库，提交成功后清除这批记录。重启时按 `boot + sequence` 比对指纹。未提交则重投，完整匹配则清除，冲突或部分匹配则停止启动。重复的普通推理调用仍可能产生新的费用。异步视频使用原有创建幂等键和任务归属规则。
- 上游断流、usage 冲突和未决任务继续保留冻结。可用原有 `reconciliation_file` 提供可信回执，多个实例处理同一回执只核销一次。分段增额仍仅限支持相应协议的 Portal 模式。
- 直连模式依赖 PostgreSQL。网关能尝试重连断开的空闲连接。账本事务失败时停止新的付费准入，恢复数据库后以原文件和配置重启。突然断电时尚未进入持久文件的用量、旧进程未能证明空闲的授信仍被冻结。不得仅凭过期、进程退出或缺失用量自动释放。正常停机会排空结算并归还可证实的空闲额度。

## 充值与查询

可信充值服务在确认外部支付成功后，用稳定的外部订单号调用函数。首次返回 true，完全相同的重放返回 false，订单号相同而账户、币种或金额不同则整笔回滚。示例为给账户 42 增加 1 USD。

```sql
SELECT restai_ledger.credit('example', 42, 'USD', 1000000000, 'payment-001');

SELECT account_id, currency, funded_quanta, spent_quanta, held_quanta, available_quanta
FROM restai_ledger.accounts
WHERE ledger_id = 'example' AND account_id = 42;

SELECT position, recorded_at, payload::jsonb
FROM restai_ledger.events
WHERE ledger_id = 'example' ORDER BY position DESC LIMIT 20;
```

`available_quanta = funded_quanta - spent_quanta - held_quanta`。冻结包含正在使用和空闲的节点授信，以及未核销的 UNKNOWN。充值增加余额，不绕过原有日月消费与 Token 限额。

## 切换与验证

切换已有账户前，先停止旧入口的新准入并排空在途请求、WAL 和异步任务。核对余额及未决冻结，确认旧入口不能再从同一资金来源扣款。仅迁移已核实可用的余额，旧未决账单继续在原账本核销。没有自动跨账本双写。回切同样需要先停止新入口并核对账本。

测试使用隔离的、名称以 `_test` 结尾的本机 PostgreSQL 数据库。配置 `RESTAI_LEDGER_TEST_URL` 为测试管理员连接，使用 `127.0.0.1`。可选 `RESTAI_LEDGER_GATEWAY_TEST_URL` 为同一数据库的受限网关连接。测试创建独立的随机账本，保留记录供核验。

```sh
cargo test -p restai-gateway-runtime --lib --all-features --locked postgres_ledger -- --include-ignored
cargo build -p restai --locked --features postgres-ledger
python3 src/core/tests/postgres_ledger.py
```

集成脚本启动两个独立的网关进程和一个模拟上游，验证并发扣款、余额不足时阻止上游调用、重启保持余额、同订单充值去重。
