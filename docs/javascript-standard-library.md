# JavaScript 内置标准库：njs 常用 API 子集

默认 `javascript` feature 提供这些能力，不依赖 Node.js，也不加载本机 njs 动态库。支持默认导入、具名导入及 `node:` 别名：

```javascript
import { Buffer } from 'buffer';
import crypto from 'crypto';
import fs from 'fs';
import qs from 'querystring';
import xml from 'xml';
import zlib from 'zlib';
import process from 'process';
import { TextEncoder, TextDecoder } from 'util';
```

`Buffer`、`TextEncoder`、`TextDecoder`、`crypto`（WebCrypto）、`process` 也作为全局提供。`import crypto from 'crypto'` 是传统 createHash/createHmac 模块；**全局 `crypto` 是 WebCrypto 对象**，等于模块的 `crypto.webcrypto`。

这些模块可用于全部 JS 自定义协议方法、JSON/SSE hooks 和 `on_billing`。原生路由不会创建 JS VM；`--no-default-features` 不引入这批可选依赖。

**这是明确范围的兼容子集，不是完整 Node.js/njs/WHATWG 实现。** 不提供 npm、require、任意文件/URL 模块加载、动态库、shell、spawn、进程退出或任意环境变量。

## 支持矩阵

| 模块 | 已实现 | 明确不支持 / 差异 |
| --- | --- | --- |
| Buffer | from、alloc、allocUnsafe/Slow、isBuffer、isEncoding、byteLength、concat、compare；toString/toJSON、slice/subarray、copy、fill、write、equals、indexOf/includes；Int/UInt 8/16/32、Float/Double 的常见 LE/BE 读写 | allocUnsafe **仍清零**；没有 pool、swap、BigInt/任意字节宽度数字读写、反向搜索等完整 Node API。合法 base64/base64url 支持空白和无 padding；畸形编码可能比 Node 更严格 |
| 编码 | UTF-8、UTF-16LE/UCS-2、ASCII、Latin-1/binary、hex、base64、base64url | 字节和字符串转换均受大小预算约束；hex 在无效字符或半字节前停止 |
| TextEncoder | UTF-8 encode、encodeInto、encoding | encodeInto 统计 UTF-16 code units 的 read 和字节数 written，不写入半个 Unicode 标量；孤立代理项替换为 U+FFFD |
| TextDecoder | encoding_rs 支持的 WHATWG 标签、encoding/fatal/ignoreBOM、decode 的 stream 选项 | 每 VM 同时最多 64 个未 flush 的流式 decoder；decode() flush/重置；解码错误/预算溢出抛错 |
| crypto 模块 | createHash、createHmac、增量 update/digest；randomBytes、randomFillSync、timingSafeEqual；webcrypto | SHA-1/256/384/512；不支持 MD5、createSign/Verify、非对称密钥或 Node 流式 crypto 对象。SHA-1 仅为兼容旧协议，不能作为新安全设计的默认算法 |
| WebCrypto | getRandomValues、randomUUID；subtle.digest、importKey/exportKey(raw)、generateKey、HMAC sign/verify、AES-GCM encrypt/decrypt | secret keys；AES 128/256、12 字节 IV、128-bit tag；HMAC 为上述 SHA 系列及整字节密钥。没有 RSA/ECDSA、JWK/PEM/DER、HKDF/PBKDF2、derive/wrap/unwrap；不伪装为成功，也不保证 DOMException 类型 |
| querystring | parse/decode、stringify/encode、escape/unescape；重复键数组、自定义 separator/equal、maxKeys、自定义编码/解码函数 | parse 返回 null-prototype 对象；默认 maxKeys=1000，0 取消键数量上限但不取消字节/VM 预算；畸形百分号保留、畸形 UTF-8 替换 |
| xml | parse(string/BufferSource)、doc.$root/doc.tag；只读 $name/$ns/$parent/$text/$tags/$attrs、$tag$name/$tags$name/$attr$name；getChildNS/getAttributeNS | 只读树；DTD/外部实体禁用。**没有 C14N、exclusiveC14n、serialize/serializeToString、XPath、签名或修改 API**；规范化/序列化入口明确抛 NotSupported 错误，不用普通 XML 序列化冒充 C14N |
| zlib | deflateSync/inflateSync、deflateRawSync/inflateRawSync；额外 gzipSync/gunzipSync；level、maxOutputLength；常用 compression level constants | 不支持 dictionary/windowBits/memLevel/strategy/chunkSize/流式对象；未知 option 报错。inflate/raw 要求完整流并拒绝 trailing bytes；gunzip 支持完整串联 gzip members |
| fs | promises.readFile/writeFile/appendFile/stat；对应 callback 接口；stat 的 size/时间戳/isFile/isDirectory/isSymbolicLink | 仅授权的**已有普通文件**；无 open fd、创建、目录递归授权、unlink/rename、同步磁盘 I/O。*Sync 明确报错，改用 promises；不提供完整 errno/Stats |
| process | env（授权快照）、pid、platform、arch、version、versions | 不暴露 argv/execArgv/ppid/cwd/exit/chdir/kill、全量环境或 OS 命令。version 是 restai 版本而非 Node/njs 版本，versions 标识 restai/rquickjs |

支持上表中列出的常见参数组合，而非每一种 Node.js 重载。未声明的接口不应依赖。`xml.$attrs` 和 `$attr$name` 用于无 namespace 属性；有 namespace 的属性使用 getAttributeNS。XML namespace/name 均由 Rust XML parser 验证。

参考接口语义：NGINX 官方 [njs Reference](https://nginx.org/en/docs/njs/reference.html)。这里明确区分本项目子集和 njs 本身的完整实现。

## 二进制与加密示例

```javascript
import c from 'crypto';
import zlib from 'zlib';

export const hooks = {
    async on_billing(packet, state, context) {
        // 若只要指纹，就不必为整个事件 JSON.parse / stringify。
        const fingerprint = c.createHash('sha256').update(packet.data).digest('hex');
        const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(packet.data));
        if (fingerprint !== Buffer.from(digest).toString('hex')) throw Error('digest mismatch');
        return { metadata: { fingerprint } };
    }
};

// 用户私有 envelope 可自行解压缩后解析必要内容：
// const text = zlib.gunzipSync(Buffer.from(wire.payload, 'base64')).toString('utf8');
```

HMAC 原始密钥：

```javascript
const key = await crypto.subtle.importKey(
    'raw', Buffer.from(secret, 'base64'), { name: 'HMAC', hash: 'SHA-256' },
    false, ['sign']
);
const signature = await crypto.subtle.sign('HMAC', key, new TextEncoder().encode(payload));
```

`CryptoKey` 密钥字节保存在 JS 闭包内的 WeakMap，不是可枚举对象属性；algorithm/usages/extractable 为只读。操作验证 algorithm、usage 和 extractable，不能把 sign-only key 用于 verify。加密/随机底层使用 ring/OS CSPRNG，不自制算法。AES-GCM IV 必须在同一密钥下保持唯一，宿主不会替用户跟踪 IV 重用；不要使用示例测试向量的全零 IV 处理实际数据。

## fs 与 process 显式授权

```toml
[[javascript]]
name = "billing"
path = "billing.js"
filter = true
allow_env = ["BILLING_TENANT"]        # 默认 []，启动时复制，不动态读取整个环境

[javascript.filesystem]
read_files = ["secrets/signing.key"]  # 默认 []；相对于此配置目录
write_files = ["audit.log"]           # 默认 []；文件必须事先存在
max_operations = 64                  # 每 VM 生命周期；越权尝试同样消耗额度
max_concurrent = 4                   # 此脚本跨 VM/worker 共享；满时 fail-fast
```

JS 必须用**配置中的精确名字**访问：

```javascript
import fs from 'fs';

export const hooks = {
    async on_request(request, state) {
        const secret = await fs.promises.readFile('secrets/signing.key', 'utf8');
        // 按需在当前请求内保存必要状态，不把 secret 回传给客户端或日志。
        state.tenant = process.env.BILLING_TENANT ?? 'unknown';
        return request;
    }
};
```

文件在安装配置时预打开，只有显式 read/write 权限，没有目录 grant、相对路径拼接、glob 或运行时 path resolve。`'./secrets/signing.key'` 与 `'secrets/signing.key'` **不是同一授权名**。配置路径由受信任管理员维护；允许启动时将符号链接明确授予其目标文件，后续替换该链接不会使已经打开的 handle 转向其他文件。它不是针对本机恶意管理员/挂载点/启动时文件竞态的完整 OS 沙箱。

- readFile 无 encoding 时返回 Buffer；字符串或 `{encoding}` 返回文本。writeFile/appendFile 接受 string/BufferSource，不接受 flag/mode 等未实现选项。
- writeFile 覆盖已有文件、appendFile 有界追加；不原子替换、不 fsync、不保证并发账务事务或可靠日志。该 API 不等于持久化结算存储。
- stat 只报告被授权的预打开普通文件，isSymbolicLink 为 false，表示 handle 的目标而非路径的 lstat。
- I/O 经 Tokio blocking pool，不在 worker/reactor 同步读盘；同一个预打开 grant 内串行处理。同一文件的多个别名/外部进程仍可能并发修改，调用方需管理一致性。
- 初始化 / `--check` 阶段禁止读写，只做文件预打开和环境快照/导出校验。不要在模块顶层发起 fs 或 fetch。
- 钩子取消后，不再启动已排队但尚未操作的文件任务；**已经执行的 OS 写操作不可撤销，可能仍然完成**。它继续占用脚本级并发 slot，直到 OS 任务结束。不要用请求取消模拟事务回滚。
- 必须 await 所有异步工作，callback 接口也要用 Promise 等待完成；不提供后台定时投递或 detach。

## 性能、内存与资源边界

1. UTF-8 字符串 update 直接桥接 Rust 哈希，不分配中间 JS Buffer；UTF-8 byteLength 不先编码整个输出缓冲。哈希/HMAC 为 Rust 增量 context，不把历史 update 字符串串联缓存在 JS；每 VM 最多 64 个活跃 context，digest 后回收。二进制搜索用 memchr::memmem 的优化路径，不逐字节走 JS 循环。
2. 原生函数读取 TypedArray 的有效 slice（包含 byteOffset/byteLength），同步期间借用；不把二进制 stringify 成 JSON 数组，也不在 JS↔Rust 间走 base64 传输。
3. 原生输出复制一次进入 QuickJS 管理/计量的 ArrayBuffer。**不以外部 Vec-backed buffer 绕过 VM heap 预算换取表面零拷贝**。Buffer.from(ArrayBuffer) 和 slice/subarray 共享现有存储；Buffer.from(Buffer/TypedArray) 复制。
4. 异步 fs 在 await 前复制必要输入，不能跨 await 保存 JS 原始指针；读文件和解压输出有界。输入/输出、字符串转换、随机数、文件和解压预算受 `max_value_bytes` 约束；解压缓冲按几何扩容并限制容量，最多读取预算 + 1 字节以检测膨胀，而不先构造完整炸弹数据；maxOutputLength 在原生解压阶段生效，不是等完整解压后才检查。
5. XML 输入用 SIMD UTF-8 校验；DTD 禁用、节点最多 8192、元素深度最多 16（根为 0），树转换有额外结构预算。只在脚本显式 xml.parse 时解析；$text 按访问计算，不为每个祖先预先复制子树文本。
6. 原生压缩/加密/解析函数是**有界同步操作，但不能被 JS interrupt 在函数内部抢占**；timeout/heap 不是硬实时或全进程 RSS 沙箱。对长 SSE 应避免逐 token 做高压缩等级压缩、磁盘读写或不必要的 JSON.parse，合理降低 max_value_bytes。
7. 标准库按模块惰性初始化，并缓存可信进程内 bytecode（128 项/16 MiB 上限）；每会话仍有独立 VM，不是可变 context 池。默认 isolated executor 将同步 CPU 工作移出网络 reactor，但不使原生函数可抢占；inline 模式会阻塞调用 worker。未宣称完整 stdlib benchmark、njs/Node API 全兼容或 Rust 原生吞吐。
8. 现有 fetch 仍是受限的缓冲 UTF-8 text/JSON 子集；新增 Buffer 不意味着 fetch 自动获得二进制 body、arrayBuffer 或 ReadableStream 支持。
9. 常见 JSON 与标准协议操作优先用宿主 `restai:json` / `restai:protocol`；流式累计可用 `restai:state.append`。API 与 JSON state 限制见 [javascript-host.md](javascript-host.md)。

可运行示例：`src/core/examples/standard_library.toml` + `src/core/examples/standard_library.js`，连接 `mock_upstream` 的 Anthropic endpoint。它只添加审计 metadata，不暴露密钥、不额外解析 billing JSON、不自动扣款。
