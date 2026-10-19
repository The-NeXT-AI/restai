# 音频直传与视频下载：S3 兼容存储

2026-10-18。S3 功能只位于原生 `gateway_runtime`，CLI/embed 共用；未配置 `media_storage` 时保持原有协议行为。它不是公开桶，也不把 S3 长期密钥返回客户端。

## 数据路径

```text
音频：客户端 → 网关领取受限 PUT URL → 直接 PUT 到 S3
      客户端 → 转写/翻译接口提交 file.object
      网关 → S3 GET → 流式 multipart → 模型供应商

视频：模型内容 GET → 网关有界 Multipart Upload → 私有 S3 对象
      网关 → 客户端返回 s3:// URI 与短期 GET URL
      客户端 → 直接 S3 GET（下载不再经过模型供应商或网关）
```

**不会**让网关先读完整音频、把媒体塞进 base64 JSON、把视频全量存到内存/磁盘，也不会自动跟随供应商返回的任意下载 URL。视频源必须是配置中的固定 content endpoint。

当前绑定范围：OpenAI-compatible transcription / translation 和 video content；本次不把 Gemini/其他供应商的任务/素材 URL 擅自当作 S3 key。已有 native video create/get/delete/remix 接口不变。

## 配置

完整示例：`src/core/examples/s3-media.toml`。

```toml
[media_storage]
endpoint = "https://s3.example.com"
# 可选：浏览器能访问的 S3 origin；必须指向相同存储服务/桶。
# public_endpoint = "https://media-s3.example.com"
region = "us-east-1"
bucket = "private-ai-media"
path_style = true
prefix = "restai"
access_key_id_secret = "RESTAI_S3_ACCESS_KEY_ID"
secret_access_key_secret = "RESTAI_S3_SECRET_ACCESS_KEY"
# session_token_secret = "RESTAI_S3_SESSION_TOKEN"
upload_ttl_secs = 900
download_ttl_secs = 900
reference_ttl_secs = 86400
max_audio_bytes = 67108864
max_video_bytes = 68719476736
part_bytes = 8388608
max_inflight = 8
io_timeout_secs = 300
audio_routes = ["/v1/audio/transcriptions", "/v1/audio/translations"]
video_routes = ["/v1/videos/{id}/content"]
```

- endpoint 必须显式配置，只有 http(s) origin，不允许用户密码、路径前缀、query/fragment。HTTP 必须显式 `allow_http = true`，仅建议本地测试。
- 兼容自定义 region（例如由存储服务要求的 `auto`）、路径式 / 虚拟主机式寻址、端口和临时 session token。虚拟主机式需要合适的 DNS/TLS 和不含点的桶名。
- `public_endpoint` 用于**签发**外部 PUT/GET 链接；网关内部对象 I/O 仍使用 endpoint。它不是随意替换已签名 URL 的 CDN 地址；代理必须保留所签 Host、path、query。
- 凭据沿用 `SecretProvider`：CLI 为环境变量引用，embed 可用 Vault/宿主 provider；配置中不存明文凭据。使用最小权限，只授予指定桶/prefix 的 GetObject、PutObject 和 multipart/abort 权限；创建桶、CORS、生命周期由部署方管理。
- 此配置不执行云凭据自动发现、实例元数据访问或 STS 自动刷新。会话凭据到期可能早于 URL 标示的最长有效期；轮换用 reload。

## 1. 领取音频上传地址

显式配置本地票据端点：

```toml
[[routes]]
path = "/v1/media/audio/uploads"
client_protocol = "s3-audio-upload"
upstream_protocol = "s3-audio-upload"
# 保留固定路由配置形状；领取票据不会访问这个 URL。
upstream_url = "https://s3.example.com"
upstream_model = "media-audio"
```

POST JSON：

```json
{"content_type":"audio/wav","content_length":12345,"filename":"recording.wav"}
```

返回 HTTP 201，示意结构（URL/token 实际由网关生成）：

```json
{
  "object": "AUTHENTICATED_OBJECT_REFERENCE",
  "uri": "s3://private-ai-media/restai/tenant-42/audio/RANDOM.wav",
  "upload": {
    "method": "PUT",
    "url": "https://S3_OBJECT_ENDPOINT?...X-Amz-Signature=...",
    "headers": {
      "content-type": "audio/wav",
      "content-length": "12345",
      "if-none-match": "*"
    }
  },
  "expires_at": 1792282500,
  "object_expires_at": 1792368000
}
```

然后将**原始文件字节**直接 PUT 到 `upload.url`，不是 multipart/form-data，必须匹配签名约束。签名绑定 Content-Length、Content-Type 和 `If-None-Match: *`，防止越过声明大小或覆盖已上传对象。供应商不支持条件写入时请求应失败；实现不会偷偷移除此条件。

浏览器不能手动设置 Content-Length；使用已知大小的 `File`/`Blob`，由浏览器填写正确长度：

```js
const issued = await (await fetch('/v1/media/audio/uploads', {
  method: 'POST',
  headers: { 'content-type': 'application/json', authorization: gatewayAuth },
  body: JSON.stringify({
    content_type: file.type,
    content_length: file.size,
    filename: 'recording.wav'
  })
})).json();
const headers = { ...issued.upload.headers };
delete headers['content-length'];
const uploaded = await fetch(issued.upload.url, {
  method: 'PUT', headers, body: file,
  credentials: 'omit', redirect: 'error'
});
if (!uploaded.ok) throw new Error('S3 upload failed');
```

S3 桶的 CORS 应允许需要的前端 origin、PUT/GET/HEAD 和 `content-type` / `if-none-match`，而不是让网关开放任意来源代理。S3 预签名 URL 属于 bearer 权限，不要写入业务日志、分析系统或公开页面。

## 2. 提交转写 / 翻译

绑定的 audio_routes **只接收 JSON 对象引用**，原有内联 multipart 会在读体前拒绝；未绑定的其他路由保持原行为。

```json
{
  "file": { "object": "AUTHENTICATED_OBJECT_REFERENCE" },
  "language": "zh",
  "response_format": "json"
}
```

网关验证对象引用签名、租户、过期时间、大小/类型，之后才访问 S3；核对 GET 状态、Content-Length、Content-Type 后流式封装供应商要求的 multipart。provider model 始终来自路由配置。支持文本 language/prompt/response_format、temperature、stream、字符串 chunking_strategy、timestamp_granularities；未映射参数明确拒绝。

返回的 `uri` 供识别对象使用；API **不接受客户端任意 s3:// URI、bucket、key、HTTP URL 或文件路径**，避免成为读取私有对象/SSRF 的代理。对象引用覆盖 tenant/key/MIME/size/filename/expiry，使用独立域分离 HMAC。相同存储配置和凭据的 reload 保持引用有效；更换存储、prefix、region、access key ID 或 secret 后旧引用失效。

`object_expires_at` 是**网关引用授权有效期**，并不代表 S3 自动删除对象；对象保留策略由桶生命周期管理。

## 3. 获取视频 S3 下载链接

将原有 `openai-video-content` 路由列入 video_routes 后：

```text
GET /v1/videos/video_123/content
```

不再返回 mp4 字节，而是 HTTP 200 JSON：

```json
{
  "object": "media.asset",
  "storage": "s3",
  "uri": "s3://private-ai-media/restai/host/video/RANDOM.mp4",
  "download_url": "https://S3_OBJECT_ENDPOINT?...X-Amz-Signature=...",
  "content_type": "video/mp4",
  "size": 123456789,
  "expires_at": 1792282500
}
```

使用 `download_url` 直接下载；使用 S3 SDK 时也可由宿主凭据通过 uri 访问。网关只在 multipart completion XML 确认成功后发布链接，HTTP 200 内含 `<Error>` 同样视为失败。视频下载地址过期不删除已保存对象；当前再次请求 content 会重新复制，不提供素材去重/永久索引或链接续期 API。

此响应变化是 **video_routes 的显式 opt-in**；需要原始二进制的旧客户端请保留另一条未绑定路由。绑定场景只接受 video/mp4、video/webm、video/quicktime，不把 thumbnail 图片伪装成视频。

## 隔离、容量与失败处理

- 租户身份来自现有 access ticket，不从请求 JSON 读取。对象 key 使用受控 prefix、tenant ID（或单主体 host namespace）和安全随机 ID；上传引用不能跨租户。
- **已有视频 provider 资源归属限制仍然生效。** Config.access 共享 provider 凭据时不能直接暴露 `{id}` 视频内容接口；本次 S3 不替代持久化 provider-job ownership 库。资源接口仍须由宿主做归属授权，或在单主体 API-key 部署中使用。签名下载链接本身可被持有人转发，不能再依赖网关租户检查。
- 全局/路由/供应商准入、独立 S3 准入、配置的大小/总超时保持有界；S3 准入在读取视频前获取。大音频走流式 body；视频最多按 part_bytes 聚合一片，逐片背压提交，没有全视频内存副本。
- `max_inflight` 限制网关执行的 S3 操作，不限制客户端已拿到 URL 后直连 S3 的并发/总存储量；直传流量配额、磁盘容量和带宽由对象存储/IAM/部署策略负责。
- 请求取消/分片失败/完成失败后，通过共享有界 drain 容量执行至多 5 秒的 best-effort AbortMultipartUpload，并纳入 shutdown 跟踪；不重放模型生成、不自动重试 S3 multipart completion。
- 无法保证进程崩溃、网络失联或“创建分片请求成功但尚未收到 UploadId”时立即清理。因此生产桶**必须配置过期未完成 multipart 的生命周期规则**，并配置已完成音视频对象的合理保留时间。
- private/no-store 响应，S3 与模型凭据不混用、不转发 S3 auth 到模型，错误不暴露完整对象 URL/私有 S3 错误；禁止自动重定向和继承 HTTP_PROXY。
- 媒体费用与 token 财务/TPM 不是同一计费单位。严格 token-only 计费配置仍拒绝这些媒体操作；本次不自动创建免费额度或媒体扣费算法。

## 验证

本轮完整回归结果和证据范围见 [S3 验证记录](s3-validation.md)。

```sh
cargo test --locked -p restai-gateway-runtime --all-features storage::
cargo test --locked -p restai-embed --all-features --test s3
```

覆盖 AWS 已发布 GET 签名向量、路径/虚拟主机/STS/内外 endpoint、受限 PUT、对象引用篡改/过期/跨租户、音频流式转写、超过 JSON 限制的视频分片、S3 HTTP-200-error、取消 abort 和字节预算释放。

本轮未使用真实云 S3 凭据。若本机 Docker 不可用，mock/向量测试不冒充真实 MinIO/R2/AWS 集成认证；部署前请针对实际服务执行上传/分片/条件写入/下载与 CORS 验收。
