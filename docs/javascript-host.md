# Rust 宿主 JSON、标准协议与流式状态 API

## 1. 原则与导入

私有协议的 envelope、字段命名、业务规则由用户维护；OpenAI Chat Completions、Anthropic Messages、Gemini 的标准语义交给 Rust。只取需要的字段，不为了改一个字段反复 `JSON.parse` / `JSON.stringify` 整段内容。

```javascript
import json from 'restai:json';
import protocols from 'restai:protocol';
import {append} from 'restai:state';
// 也可以：import {json, protocols, state} from 'restai';
```

这些是内置白名单模块，不依赖 npm/Node。不会替换全局 `JSON`：原生 `JSON.parse` 仍由 QuickJS 执行，用户选择何时调用宿主 SIMD 路径。宿主完整 parse 仍需生成 JS 对象，并非任何输入都比 JS 原生更快。

## 2. JSON API

JSON 输入接受 UTF-8 string 或 Uint8Array/Buffer（尊重 byteOffset/byteLength），暂不接受任意 ArrayBuffer/DataView。JSON Pointer 为 RFC 6901：`''` 表示整个文档，`/a~1b/~0key/0` 表示键 `a/b`、`~key` 下的数组第 0 项。

| API | 返回值及用途 |
| --- | --- |
| `json.parse(input)` | simd-json 借用 tape 解析后直接创建 JS 值 |
| `json.stringify(value)` | JS 值直接经 simd-json 写入有界 UTF-8 输出，不先建立 Rust DOM |
| `json.get(input, pointer = '')` | 只物化选中的子树；缺失返回 undefined，JSON null 保持 null |
| `json.raw(input, pointer = '')` | 返回所选值的原始 JSON 文本，不解码/规范化该子树；缺失返回 undefined |
| `json.pick(input, pointers)` | 单次扫描选择多棵子树，返回以 pointer 为键的无原型对象 |
| `json.pickRaw(input, pointers)` | 单次扫描返回多个原始文本 span；输出 JS string 仍需复制 |
| `json.replace(input, pointer, value)` | 替换已有且无歧义的 span，其他字节原样保留；缺失路径报错，不自动创建父节点 |
| `json.wrap(input, key)` | 验证并包裹为 `{key: <raw JSON>}`，不构造原 payload 的 DOM |

```javascript
const raw = '{"payload":{"model":"m","unknown":9007199254740993},"meter":{"cost":"0.01"}}';
const fields = json.pickRaw(raw, ['/payload', '/meter/cost']);
// unknown 的整数词法保持精确，而不是先变成 JS Number。
const model = json.get(fields['/payload'], '/model');
const changed = json.replace(raw, '/meter/cost', '0.02');
const envelope = json.wrap(fields['/payload'], 'data');
```

### 校验与预算

- get/raw/pick/pickRaw 仍验证**完整文档**的语法、UTF-8、Unicode surrogate、尾部垃圾与深度；只跳过不需要物化的子树。扫描仍为 O(n)，不是 O(1) 搜索捷径。
- 每次最多 64 条 pointer；pointer 最长 4096 字节、最多 64 段。raw 扫描器验证深度上限 128，物化到 JS/JS 值输出及 state 的桥接深度上限 64。pick 的 pointer 应唯一。匹配前缀上的重复键（包括转义别名）拒绝，防止选取/替换歧义。未选择字段的重复键不进行全局去重。
- parse/get/pick 转成 JS Number 时拒绝不安全整数；raw/pickRaw/replace/wrap 可保留未解释子树里的大整数/指数原文。需要精确数值就保留 raw 或使用十进制字符串。
- stringify 和 Rust 返回值桥接支持 `toJSON(key)`，对象的 undefined/function/symbol 值省略、数组中的这些值变为 null。有限数值和安全整数约束仍生效，BigInt/循环/过深值拒绝。stringify 根值不能是 undefined/function/symbol；不支持 replacer/space，不能宣称完整 JSON.stringify 替代品。
- 输入、选中输出及最终替换/包裹文本分别受 `max_value_bytes` 限制。JS 字符串跨语言、最终目标格式和必要的输出存储仍有复制，不能称为端到端零拷贝。
- TypedArray 的同步宿主操作借用有效 slice；simd-json 必须解转义时复制到可复用 Rust scratch，借用不跨 await 逃逸。

## 3. 标准协议 API

协议名只接受 `openai` / `anthropic` / `gemini`。标准 canonical 结构及支持的文本/工具子集见 [javascript.md](javascript.md)，不把供应商所有扩展自动降级成文本。

| API | 语义 |
| --- | --- |
| `protocols.decodeRequest(from, input, path = '')` | wire JSON → GenerateRequest |
| `protocols.encodeRequest(to, request)` | GenerateRequest → 目标 wire JS 对象 |
| `protocols.convertRequest(from, to, input, path = '')` | 原生完成标准请求转换，返回目标 wire JS 对象 |
| `protocols.decodeResponse(from, input)` | wire JSON → Completion |
| `protocols.encodeResponse(to, completion)` | Completion → 目标 wire JS 对象 |
| `protocols.convertResponse(from, to, input)` | 原生完成普通响应转换 |

wire input 可为原始 JSON string、Uint8Array/Buffer 或 JS JSON 对象；优先传 raw，以免先在 JS 物化整棵树。Gemini 请求从 path 提取模型/流式元数据，因此需要提供实际请求 path（不是 JSON Pointer）。

```javascript
export const protocol = {
    decode_request(raw) {
        return protocols.decodeRequest('openai', json.raw(raw, '/payload'));
    },
    encode_request(request) {
        return {payload: protocols.encodeRequest('openai', request)};
    },
    // 其他必需协议方法见完整示例。
};
```

配置 `raw_protocol = true` 时，`decode_request` / `decode_response` 接收 JSON 文本而非完整对象。未设置时保留旧对象输入。已有可变 JSON filter 时传入的是 filter 改写后的 JSON 再编码文本，不能假称保持客户端原字节；SDK 中只有 Value 的入口同样需要再编码。

完整示例：[../src/core/examples/host_protocol.js](../src/core/examples/host_protocol.js)、[../src/core/examples/host_protocol.toml](../src/core/examples/host_protocol.toml)。用户定义的 `{payload: ...}` 只存在于示例，不进入核心协议枚举。

## 4. 请求局部原生 SSE codec

```javascript
const decoder = protocols.createDecoder('anthropic');
const encoder = protocols.createEncoder('openai', {model: 'client-model', include_usage: true});
const transcoder = protocols.createTranscoder('anthropic', 'openai', {
    model: 'client-model', include_usage: true
});
const events = transcoder.push(event); // Event[]；native/native 借用融合转换
const tail = transcoder.finish();     // 验证 EOF，随后关闭
```

- Decoder：`decode(event)` / `push(event)` → Delta[]，`finish()` → 最后 Delta[]。
- Encoder：`encode(deltaOrArray)` → Event[]。流式 End 作为 delta 编码；使用 `close()` 释放。不调用 encoder.finish()，该方法需要 decoder。
- Transcoder：`push(event)` → Event[]，`finish()` → 最后 Event[]。
- `complete` 表示 decoder 已见终止，或 JS wrapper 已关闭；不是“HTTP 请求成功/账务已结算”。`close()` 可提前放弃，但不会替代成功路径的 EOF 校验。
- Event 是完整 SSE 事件，不是 TCP 分片；Rust 仍负责分帧。data 是字符串，metadata 结构与现有 JS SDK 一致。
- 每 VM 最多 32 个活跃宿主 codec；每 codec 使用有界协议状态和输出限额。错误会移除/毒化 codec，不能错误后继续拼接假成功流。
- codec 对象不是 JSON；放在**请求隔离的模块局部变量**，不要放进 state。请求/响应转换和不同流 codec 的 VM 彼此独立，不保证跨这些 VM 共享变量。
- Rust codec/scratch/cache 的内存不属于 QuickJS heap；`memory_limit` 不等于整个会话 RSS 上限。

## 5. VM-local JSON state 与 append

state 只留在当前 VM，不再每次回调都序列化并传回 Rust。每次修改按编码字节增量计量，并在回调结果解码后校验结果 + 当前 state 总预算（包括 getter/toJSON 的再入修改）。

```javascript
import {append} from 'restai:state';
export const hooks = {
    on_event(event, state) {
        // 如果确实需要保留全文；只转发 token 时不要累计。
        append(state, 'text', event.data);
    }
};
```

`append(stateOrNestedObject, key, chunk)` 只对新 chunk 计算编码大小，返回累积字符串的 JS length。仅适用于非数组 state 节点上的字符串字段。它避免重复从 Rust 扫描全部累计文本，但引擎字符串拼接/分配仍有成本，不保证累计操作严格 O(n)。

state 是受限的 JSON 树：

- 外部对象赋值时复制 JSON 快照，防止后续外部 alias 绕过预算；`const x={n:1}; state.x=x; x.n=2` 不会改动 state.x。
- 在树内进行 `state.x.n=2`、push/pop、删除或缩短数组可增量计量。数组不允许稀疏写入、扩长 length、改变原型或设置访问器；删除元素写入 null，不制造 hole。
- 对象写 undefined 相当于删除；数组写 undefined 相当于 null。循环、非有限数、不安全整数、函数、Date、Buffer、CryptoKey、codec 等非普通 JSON 值不可直接存入 state。用模块局部变量保存运行资源，显式映射 JSON 字段保存元数据。
- 赋入的子树可含 getter，取快照时执行；state 本身不接受 getter/setter。不要依赖副作用 getter 来实现协议逻辑。

## 6. 批量回调、上下文投影与计费订阅

```toml
[[javascript]]
name = "private"
path = "private.js"
filter = true
execution = "isolated"       # 默认；trusted 且极短的钩子才考虑 inline
context_fields = ["request_id", "billing"] # 省略 = 全部；[] = 不构造上下文数据
billing_events = ["message_start", "message_delta"] # 省略 = 所有 SSE；[] = 不订阅 SSE
```

- context_fields 可选 request_id/route/client_model/phase/billing/metadata；仅过滤器的 RequestContext 快照受此投影，protocol encoder 的 model/include_usage context 保持原语义。 inline 用直接 Serde 视图，isolated 用选定字段的拥有所有权快照；两者都不把 JS 对 context 的修改写回 Rust，也不复用上一次可变 JS context。
- billing_events 是**精确 SSE event 名称**，未命名事件用 `''`。只影响 JS SSE on_billing；普通 JSON 响应仍调用 on_billing，Rust 内置 usage 观察仍覆盖所有事件。
- 用户自行负责订阅完整性；若供应商在未订阅事件返回费用，该 JS 插件不会提取它。不是宿主暗中按关键词丢掉计费事件。
- await 计费 fetch 仍产生背压；网络白名单/配额不变，没有后台可靠投递或 exactly-once 扣款。

```javascript
export const hooks = {
    on_events(events, state, context) { return events; }
};
export const protocol = {
    // 七个原方法仍保留；可额外提供批量 encoder：
    encode_deltas(deltas, state, context) { return encoder.encode(deltas); }
};
```

存在 on_events 时优先处理现成的有界事件批次，undefined/null 保留原批次、[] 丢弃。存在 encode_deltas 时一次处理当前 decoder 输出的 Delta[]；否则兼容逐 delta。不会等待定时器攒 token，不为了吞吐引入隐式 flush 延迟。批次/膨胀受事件数量和字节限额约束。

## 7. 执行、缓存与真实性边界

默认 isolated 将初始化、JS CPU 与同步宿主工作放到共享专用 executor（按可用 CPU 取 1..4 线程）。每线程排队及在途任务各最多 128，满时 fail-fast，等待/执行受 timeout 与取消约束。单 session 保留线程亲和性，async fetch 等待时可让其他 session 执行。

inline 在调用方 runtime 执行，减少极短钩子调度开销，但 CPU/同步宿主函数会阻塞该网络 worker。隔离不等于硬实时：原生同步函数内部不能被 QuickJS interrupt 抢占，单线程上不同 JS 会话也没有同步 CPU 公平调度保证。

进程只缓存本机当前引擎刚编译的不可变 bytecode：累计 16 MiB bytecode 预算（另有每产物元数据和最多 128 项查找索引）。脚本代际直接持有产物，建 VM 的缓存命中路径不再计算源码 SHA256/查全局表；索引淘汰不会使活跃代际失效，也不会阻止新脚本在剩余预算内缓存。安全 Bundle API 需要 static 数据，因此 bytecode 有意保留至进程退出，索引淘汰不回收累计预算；16 MiB 耗尽后仍走源码编译。标准库 loader/桥接模块描述只准备一次，具体模块和全局对象仍在各自 VM 内初始化。没有磁盘/网络/用户提供的 bytecode，没有复用可变 context/closure。每个 session 仍创建新 runtime/context 并执行模块顶层；不包含完整 VM 池；CLI reload 重新安装脚本并切换请求快照，不修改正在使用的 VM。

标准库按 import/首次全局访问惰性加载；只声明空钩子不会先编译所有 crypto/fs/xml/zlib JS。未配置 JS 的路由不创建 VM，原生/native SSE 融合路径保留。

大请求／响应 JSON 的输入桥接共享原始 Rust DOM，不先复制完整 arena；宿主保留内存与 QuickJS heap 分别有界。只有身份可验证、完全未读、原型链没有 `toJSON` 钩子的子树，才直接交给 Rust 输出 visitor；读取／修改后的容器保守回退，未读子树仍可复用。JS 保留旧输入不影响以后 hook 的原始输入；undefined/null 仍保留 Rust 原值，最终输出仍有自己的分配。typed SSE/protocol/context 仍使用有界 arena 所有权路径，但与 JSON 路径一样改用原生惰性数据属性，不再包输入 Proxy。历史共享优化见 [javascript-shared-optimization.md](javascript-shared-optimization.md)，当前引擎补丁和量测见 [javascript-quickjs-native-optimization.md](javascript-quickjs-native-optimization.md)。

性能样本与计量局限见 [performance.md](performance.md)，验收见 [validation.md](validation.md)。

标准协议宿主 API 仅能访问已编译启用的 `protocol-*` 模块。`javascript` feature 不会自动启用三协议；例如仅使用 OpenAI 宿主编解码时可构建 `--no-default-features --features javascript,protocol-openai`，访问 Anthropic/Gemini 会明确报错而非静默回退。
