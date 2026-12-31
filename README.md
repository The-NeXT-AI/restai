# restai

<p align="center">
  <strong>English</strong> | <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg" alt="License: MIT" /></a>
  <img src="https://img.shields.io/badge/Rust-1.88%2B-orange.svg" alt="Rust 1.88+" />
  <img src="https://img.shields.io/badge/unsafe-forbid%20(core%20Rust)-brightgreen.svg" alt="forbid unsafe_code" />
</p>

An **SSE-native AI Gateway** written in Rust. Inspired by NGINX's worker/event loop, explicit state machines, request lifecycle, and buffer/filter chains, `restai` provides built-in protocol conversion across OpenAI Chat Completions / Responses, Anthropic Messages, and Gemini GenerateContent / Interactions, alongside native WebSocket/Realtime, speech, image, video, embedding, rerank, and structured-decision endpoints.

`restai` is runnable and well-tested, though it is not a drop-in replacement for NGINX and makes no claims of matching NGINX's performance or production maturity. All business Rust code enforces `#![forbid(unsafe_code)]`; the optional vendored QuickJS C/FFI patch contains low-level `unsafe` (see [vendor/README.md](vendor/README.md)).

---

## Table of Contents

- [Architecture & Workspace](#architecture--workspace)
- [Quick Start](#quick-start)
- [Supported Protocols & Endpoints](#supported-protocols--endpoints)
- [Routing, Providers & Federation](#routing-providers--federation)
- [Token Counting, Billing, BYOK & Portal](#token-counting-billing-byok--portal)
- [Extensibility: Server Tools (MCP) & Plugins](#extensibility-server-tools-mcp--plugins)
- [Operations, Reloading & Observability](#operations-reloading--observability)
- [Engine Architecture, Performance & Limits](#engine-architecture-performance--limits)
- [Verification & Benchmarks](#verification--benchmarks)
- [License](#license)

---

## Architecture & Workspace

### Shared Kernel & Three Entry Points

- `src/kernel` — Single transport-free implementation of protocols, JSON/SSE codecs, billing/pricing, and client `Session` state machine; compiles cleanly to WASM. See [Kernel README](src/kernel/README.md).
- `src/gateway_runtime` — Shared native request execution engine, plugin SDK, resource budgets, and host controls used by both CLI and Embed. See [Gateway Runtime README](src/gateway_runtime/README.md).
- `src/core` — Standalone CLI/server listener, worker pool, process signals, and control channel; preserves the original `restai::*` SDK facade.
- `src/embed` — In-process host gateway embedding and framework integration (Tower / Axum); shares the runtime engine without duplicating orchestration or usage extraction. See [Gateway Embed README](src/embed/README.md).
- `src/client_embed` — Client-side Rust, WASM/JS, and C ABI FFI entry point with zero dependency on the native gateway runtime. See [Client SDK README](src/client_embed/README.md).

```text
.
├── Cargo.toml           # Cargo workspace & shared release profile
├── Cargo.lock           # Shared workspace lockfile
├── src/
│   ├── kernel/          # Portable protocols, JSON/SSE, billing & client state machine
│   ├── gateway_runtime/ # Shared native request execution & plugin host
│   ├── core/            # Standalone CLI, listeners & compatibility SDK facade
│   ├── embed/           # In-process gateway embedding (Tower / Axum)
│   └── client_embed/    # Client Rust/WASM & ffi/ C ABI entry point
├── docs/                # Design specs, protocol audits & benchmark reports
├── .github/             # CI, release workflows & verification tooling
└── restai.toml          # Default runtime configuration
```

`src/core` is the default workspace member (crate and binary name: `restai`). All commands below run from the repository root with build outputs in `target/`, or target the core crate explicitly via `cargo ... --manifest-path src/core/Cargo.toml`.

### Modular Protocol Compilation & Feature Flags

Built-in protocols live as static Rust modules under `src/kernel/src/protocol/`, controlled by **Cargo features** (not runtime `.so` plugins). The shared layer provides canonical types, SIMD JSON, SSE framing, and borrowed output helpers without branching across all protocols per token.

Default features enable `protocols` (`protocol-openai`, `protocol-anthropic`, `protocol-gemini`, `protocol-typesafe`, `protocol-cloudflare`) and `javascript`. Optional features include `local-tokenizers`, `otel`, and `postgres-ledger`.

```sh
# OpenAI only, no other protocols or JavaScript
cargo build --locked --release --no-default-features --features protocol-openai

# OpenAI + Anthropic bidirectional conversion
cargo build --locked --release --no-default-features --features protocol-openai,protocol-anthropic

# All built-in protocols, native only (no JavaScript)
cargo build --locked --release --no-default-features --features protocols

# Gemini + JavaScript (host protocol APIs also expose only compiled protocols)
cargo build --locked --release --no-default-features --features protocol-gemini,javascript

# Core-only: register custom Rust protocols from an embedded host
cargo build --locked --release --no-default-features
```

> **Note on `--no-default-features`:** Disabling default features removes both JavaScript and all built-in protocols. To keep built-in protocols without JS, pass `--no-default-features --features protocols`. Uncompiled protocols are not registered and fail explicitly when referenced in config or JS.

In the Rust SDK, you can register only the adapters you need:

```rust
use restai::{plugin::Registry, protocol::openai};
use std::sync::Arc;

let mut registry = Registry::default();
registry.register_adapter(Arc::new(openai::Adapter)).expect("unique adapter");
// Pass `registry` to Gateway::new / runtime::run_until.
```

In `Cargo.toml`: `restai = { path = "src/core", default-features = false, features = ["protocol-openai"] }`. Because Cargo features are additive across the dependency graph, `Registry::builtins()` installs only compiled modules. Static modules are not a security isolation boundary.

---

## Quick Start

Requires **Rust 1.88+** (current stable recommended; `Cargo.lock` is checked in).

### 1. Local Demo (No API Key Required)

```sh
# Terminal 1: start the local Anthropic mock upstream
cargo run --locked --example mock_upstream

# Terminal 2: start the two-worker gateway
cargo run --locked -- --config src/core/examples/local.toml

# Terminal 3: send an OpenAI-format streaming request transcoded to Anthropic Messages
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"local-alias","messages":[{"role":"user","content":"hello"}],"max_tokens":128,"stream":true,"stream_options":{"include_usage":true}}'
```

Omit `"stream": true` to test non-streaming JSON conversion. `GET /healthz` checks process liveness without probing upstreams.

### 2. Connecting Real Upstreams

Update the model names in your config to models available on your account (example model names are placeholders and do not guarantee availability).

```sh
cargo run --locked -- --check
export ANTHROPIC_API_KEY='your-api-key'
cargo run --locked --release
```

Starter configurations:
- [`restai.toml`](restai.toml) — OpenAI client → Anthropic, plus native `/v1/messages`, both serving `anthropic/claude-sonnet-5-6`.
- [`src/core/examples/openai.toml`](src/core/examples/openai.toml) — Anthropic client → OpenAI.
- [`src/core/examples/gemini.toml`](src/core/examples/gemini.toml) — OpenAI client → Gemini (automatically switches `:generateContent` / `:streamGenerateContent?alt=sse`; Gemini model is determined by the URL rather than `upstream_model`).

Security & transport defaults:
- `--check` validates syntax, protocols, routes, and budgets without requiring secret environment variables; actual startup verifies them.
- **Loopback-only by default.** Non-loopback listeners **require** `access` or `gateway_api_key_env = "RESTAI_API_KEY"`, otherwise `--check`, startup, and reload fail closed. Legacy single-key clients send `Authorization: Bearer ...`. Terminate downstream HTTPS at NGINX, Caddy, or a load balancer.
- Only set `allow_unauthenticated = true` when a trusted authenticating reverse proxy protects the backend port (default `false`; standalone listener only, never disables configured auth).
- `upstream_url` must be a complete, fixed API endpoint. Upstream keys are read from environment variables; client `Authorization`, `Cookie`, and arbitrary headers are never forwarded. BYOK routes extract only the designated credential and reconstruct target auth headers. Redirects and ambient HTTP proxies are disabled.
- Upstream 4xx/5xx errors preserve HTTP status and `Retry-After`, read up to 16 KiB / 200 ms to extract `error.message`, string `error`, or `message`, redact known secrets, cap length, and emit the client protocol's error format without leaking raw HTML/metadata or blindly retrying billable calls.

### 3. Windows

The same `cargo run` commands work in PowerShell; compiled binaries are named `restai.exe`. Use `curl.exe` instead of PowerShell's legacy `curl` alias, and avoid Bash `\` line continuations.

```powershell
cargo build --locked --bins --examples
python -m unittest discover -s .github/ci -p "test_*.py"
python .github/ci/smoke.py
# Set upstream credentials in PowerShell:
$env:ANTHROPIC_API_KEY = 'your-api-key'
```

Windows disables `SO_REUSEADDR` on listeners and handles Ctrl-C, Ctrl-Break, and console close events for graceful active-SSE draining (tested via Ctrl-Break in a separate process group). Service hosts can wire custom shutdown signals through `runtime::run_until`; the standalone binary is not a native Windows SCM service.

### 4. Prebuilt Releases

Releases are published manually from `main` via `gh workflow run release.yml --ref main -f version=0.2.0` (see [release.yml](.github/workflows/release.yml)). Each release ships verified **Linux / macOS / Windows (x64 & ARM64)** CLI binaries, Rust Gateway Embed rlibs, Client C ABI dynamic/static libraries, baseline & SIMD WASM/JS bundles, and a Cargo source SDK, accompanied by build provenance metadata and SHA256 checksums. For standard Rust/Cargo projects, prefer the Cargo source SDK (the prebuilt Rust Embed archive is compiler-specific and not a stable C ABI).

---

## Supported Protocols & Endpoints

### Protocol Matrix

| Family | Protocols / Endpoints | Key Capabilities & Examples |
| --- | --- | --- |
| **Chat & Responses** | `openai`, `openai-responses`, `anthropic`, `gemini`, `gemini-interactions` | Native JSON/SSE + bidirectional stateless text/function-tool transcoding. `gemini-interactions` (`protocol-gemini`) supports `/interactions`, model/agent JSON, `step.*` SSE, and `get`/`delete`/`cancel` resource routes ([`gemini-interactions.toml`](src/core/examples/gemini-interactions.toml)). |
| **Structured Decisions** | `typesafe-systemone` (`protocol-typesafe`), `cloudflare-clairic` (`protocol-cloudflare`) | Native typed JSON/decision endpoints preserved verbatim without masquerading as chat. TypeSafe supports JSON, image multipart, opt-in headers, BYOK & token cost estimation ([`typesafe.toml`](src/core/examples/typesafe.toml)). Clairic supports `clairic` & `clairic-flash` with inline images/PDFs ([`clairic.toml`](src/core/examples/clairic.toml)). |
| **Realtime & Native WebSocket** | `openai-responses-ws`, `openai-realtime`, `openai-live`, `gemini-live`, `gemini-live-interactions` | Native WS/WSS sessions, optional HTTP+WS sharing on the same Responses path, manual-turn OpenAI Realtime ↔ Gemini Live text/audio/function conversion, and Rust/JS WS filters ([`websocket.toml`](src/core/examples/websocket.toml), [`websocket-cross.toml`](src/core/examples/websocket-cross.toml), [`live-protocols.toml`](src/core/examples/live-protocols.toml)). |
| **Speech (HTTP→WS & Native WS)** | `openai-transcriptions`, `openai-speech`, `gemini-speech` ↔ `dashscope-asr-ws`, `dashscope-tts-ws` | Non-streaming HTTP→WS bridges (PCM16/WAV/MP3/Opus/G.711, JSON/text/SRT/WebVTT) and full-duplex native WS real-time ASR/TTS ([`speech-bridge.toml`](src/core/examples/speech-bridge.toml), [`speech-websocket.toml`](src/core/examples/speech-websocket.toml), [`speech_websocket.py`](src/core/examples/speech_websocket.py)). |
| **Multimodal & Media** | Images (generate/edit), Async Video (OpenAI / Veo), Embeddings & Rerank (OpenAI / Cohere / DashScope) | Typed image/audio/video/document payloads, selective cross-protocol conversions, S3 presigned audio PUT / private S3 chunked video GET ([`multimodal.toml`](src/core/examples/multimodal.toml), [`s3-media.toml`](src/core/examples/s3-media.toml)). |
| **Cloud & Utility Ops** | Completions, Moderation, Bedrock Converse, Vertex GenerateContent, `openai-response-compact`, `deepseek-search`, `deepseek-fetch`, Midjourney Proxy (`mj-*`) | Sync operations for Portal/gateway catalogs; Responses compaction, DeepSeek web tools, and BYOK Midjourney JSON tasks (`mj-imagine`, `mj-blend`, `mj-describe`, `mj-shorten`, `mj-edit`, `mj-retexture`, `mj-action`, `mj-modal`, `mj-video`, `mj-tasks`, max 50 IDs, max 4 MiB JSON). |

#### Quick Example: Cloudflare Workers AI Clairic

Replace `YOUR_ACCOUNT_ID` in [`src/core/examples/clairic.toml`](src/core/examples/clairic.toml), export `CLOUDFLARE_API_TOKEN`, and run:

```sh
cargo run --locked -- --config src/core/examples/clairic.toml
curl http://127.0.0.1:8080/v1/clairic \
  -H 'Content-Type: application/json' \
  -d '{"state":"Invoice INV-2291, total 1080 USD.","fields":{"invoice":{"type":"text"},"total":{"type":"number","unit":"USD"}}}'
```

Clairic pricing uses the final upstream `usage.input_tokens` (which already accounts for repeated state/media passes and retries; `usage.output_tokens` is recorded with zero price). Configure static-key reporting via `[[observability.operation_prices]]` or direct BYOK via `[[byok.prices]]`; local prepaid billing uses separate tariffs in [`billing-multimodal.toml`](src/core/examples/billing-multimodal.toml). Clairic does not support SSE, multipart, or chat/Jev conversion.

### Cross-Protocol Conversion Modes & Request Field Rules

Cross-protocol conversion defaults to **loose mode**: supported parameters are mapped and local compensations applied, while unsupported optional parameters and unknown top-level extensions across the five built-in text protocols are dropped rather than forwarded blindly. Multi-candidate requests emit a single result without duplicating upstream calls. Native passthrough, auth, resource ownership, and billing checks remain strict.

To enforce strict conversion, set `strict_protocol_conversion = true` at the top of your TOML config (before the first table) or on Rust gateway/client configs. See [Loose Mode Errors & Fallbacks](docs/protocol-loose-errors.md) and [Protocol Parameter Errors](docs/protocol-parameter-errors.md#默认宽松转换).

> Loose-mode behavior notes: foreground `store: true` is handled statelessly; image URLs may degrade to inline data; OpenAI speech → Gemini defaults to WAV when unspecified; OpenAI embeddings → Cohere defaults `input_type` to `search_document` (specify `search_query` for query embeddings).

For fixed built-in cross-protocol inference routes, you can explicitly forward or strip provider-specific JSON fields per exact `path` (placed after `[[routes]]`):

```toml
[request_fields."/v1/messages"]
forward = ["chat_template_kwargs"]
drop = [
  "/metadata",
  "/context_management",
  "/system/*/cache_control",
  "/messages/*/content/*/cache_control",
]
```

- `forward`: top-level field names extracted before conversion and re-attached verbatim afterward (rejects collisions with converted fields; cannot override model, streaming, or token-limit controls).
- `drop`: JSON pointer paths (`/`-prefixed; `*` matches array elements, never trailing) deleted before conversion; missing paths are ignored.
- Applies to request JSON only (not headers, responses, or SSE) and cannot be combined on the same route with model scheduling, BYOK, access/Portal billing, or server tools. When a federated edge shares models from the same OpenAI Chat Completions upstream, field rules synchronize automatically with the model catalog across both direct peers and reverse WSS tunnels.

Messages → Chat Completions preserves inline text `messages[].role = "system"` in place (alongside top-level `system`) and maps `is_error: true` tool results to `role: "tool"` JSON `{ "status": "error", "output": ... }`. Gemini GenerateContent and Interactions only support global system prompts and reject requests with non-reorderable inline system messages.

### Coding Agent Integrations

- **Claude Code → Local Qwen**: See [`src/core/examples/claude-code-qwen.toml`](src/core/examples/claude-code-qwen.toml). Strips Anthropic-only cache/context/thinking controls (does not toggle Qwen's own thinking mode). Set `ENABLE_TOOL_SEARCH=false` so full tool definitions are sent (`tool_reference` alone cannot reconstruct schemas). Empty `signature: ""` on thinking history is treated as unsigned while preserving thinking text; vendor signatures and `redacted_thinking` are skipped in loose cross-protocol mode. `safeguards` requires a native Messages route with an upstream permission classifier.
- **Codex CLI → Local Qwen**: Start with [`src/core/examples/codex-qwen.toml`](src/core/examples/codex-qwen.toml) (uses the default JS feature to translate `/v1/responses` → Qwen Chat Completions):

```sh
cargo run --locked -- --config src/core/examples/codex-qwen.toml
```

Save the following to `~/.codex/restai.config.toml` and launch with `codex -p restai`:

```toml
model = "Qwen/Qwen4-35B-A3B"
model_provider = "restai"
model_reasoning_summary = "none"
web_search = "disabled"

[features]
apps = false
plugins = false
multi_agent = false
multi_agent_v2 = false

[model_providers.restai]
name = "RestAI"
base_url = "http://127.0.0.1:18907/v1"
wire_api = "responses"
supports_websockets = false
```

Supports streaming text, standard function tools, and tool results (disable MCP servers that emit namespaced tools).

### Protocol Coverage Audit & Conformance Testing

Native passthrough, cross-protocol conversion, usage reporting, cost estimation, and prepaid tenant debiting are distinct capabilities—native support does not imply cross-protocol parity or prepaid billing.

| Protocol Family | Supported | Out of Scope / Fail-Closed |
| --- | --- | --- |
| Clairic / Clairic Flash, TypeSafe System One | Native structured JSON, shared-key/BYOK cost reporting, explicit prepaid input billing when a trusted request cap exists | Requests without trusted caps; Jev ↔ Clairic conversion |
| OpenAI / Cohere / DashScope Embeddings | Text usage observation, cost estimation, fixed-model single-text prepaid tariffs (Cohere reads `meta.billed_units.input_tokens`) | Mixed-media pricing, batch protocols, generic cross-provider task/encoding conversion |
| Cohere / DashScope Rerank | Native calls; audited text-only Cohere → DashScope conversion | Unified debiting across search units, varying token models, and multimedia units |
| OpenAI Chat / Responses, Anthropic Messages, Gemini GenerateContent / Interactions | Native JSON/SSE, bounded cross-protocol conversion, billable text/tool modes | Bounded prepaid text proofs for Interactions; universal conversion of stateful resources or vendor-specific tools |
| Image, HTTP/WS Speech, Video, Realtime | Native & selected cross-protocol combinations; explicit per-request or per-modality tariffs | Universal settlement across all formats/async jobs/realtime turns; missing billing evidence never settles as zero cost |

Detailed references: [Protocol Parameter Errors](docs/protocol-parameter-errors.md), [Protocol Recheck (46 Adapters)](docs/protocol-recheck-2026-12-23.md), and [Compatibility Reference](docs/protocol-compatibility.md). Run offline contract & fixture checks (not vendor certification):

```sh
python3 .github/ci/check_protocol_fixtures.py
cargo test --locked -p restai-kernel --all-features --test conformance --test operation_conformance
```

---

## Routing, Providers & Federation

### Multi-Provider Configuration & `/v1/models`

Define each upstream provider once and reference `provider/model` pairs across routes (full example: [`src/core/examples/providers.toml`](src/core/examples/providers.toml)):

```toml
[[providers]]
name = "provider"
upstream_protocol = "anthropic"
upstream_url = "https://api.anthropic.com/v1/messages"
api_key_env = "ANTHROPIC_API_KEY"

[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
models = ["provider/modela", "provider/modelb"]
```

Clients request `"model": "provider/modela"`; the gateway routes to `provider` and strips the prefix before dispatching `modela` upstream (Gemini uses `{model}` in `upstream_url`). `GET /v1/models` returns a deduplicated, sorted catalog filtered by gateway auth and model permissions without querying upstream providers.

### Model Routing, Tiered Scheduling & Retries

- **Compiled Model/Deployment Routing**: Shared provider-account concurrency/RPM/TPM, circuit breakers (half-open recovery), and pre-send fallback ([`src/core/examples/gateway.toml`](src/core/examples/gateway.toml)). Unknown models never fall through to hidden defaults.
- **Tiered Scheduling & Traffic Plugins**: Opt-in `selector = "restai.tiered_v1"` evaluates tiers in order with weighted-without-replacement or weighted-least-inflight selection, extensible via Rust or isolated QuickJS plugins. See [Routing Scheduler](docs/routing-scheduler.md), [Routing Plugins](docs/routing-plugins.md), [`tiered-routing.toml`](src/core/examples/tiered-routing.toml), and [`traffic-canary.js`](src/core/examples/traffic-canary.js).
- **Sticky Channel Bindings**: Optional per-(API Key, model) channel affinity with strict instance-level LRU, SQLite persistence, manual overrides, and pluggable selectors ([`routing-bindings.toml`](src/core/examples/routing-bindings.toml)).
- **Transient Rate-Limit Retries (`inference_retry`)**: Disabled by default; merges route → outbound protocol → global defaults. Only retries plain HTTP inference requests that fail pre-generation with HTTP 429 and confirmed transient rate-limit codes, honoring `Retry-After` and cooldowns within an 8-second window (bounded by `upstream_header_timeout_secs`). Tiered policies may explicitly opt into [independent quota-domain failover](docs/routing-scheduler.md).

```toml
[inference_retry.defaults]
enabled = false
max_retries = 2

[inference_retry.protocols."openai-responses"]
max_retries = 1

[[routing.models]]
path = "/v1/responses"
model = "gpt-6-luna"
deployments = ["openai-direct-responses"]
retry = { enabled = true, max_retries = 2 }
```

- **Per-Target Credential Overrides**: Keyed by exact `<full_upstream_url>#<upstream_model>` with credential env-var values: `[upstream_api_key_env]` replaces `api_key_env` for matching routes/deployments; `[upstream_key_env]` adds `X-RestAI-Upstream-Key` on static-credential HTTPS OpenAI upstreams (not BYOK).

### Reverse Federation (NAT / No-Public-IP Edges)

When a center gateway cannot dial an edge node directly, the edge opens outbound tunnels to the center—no `frp`, external relay, or inbound edge firewall port required. Clients continue calling the center's `/v1/models` and `/v1/chat/completions`. Direct (`url`) and reverse peers can coexist on the same center.

**Center** (imports models from `edge-b`; configure normal gateway authentication):

```toml
[federation]
node_id = "center"

[[federation.peers]]
id = "edge-b"
import = true
import_model_alias_prefix = "edge-b/"
dial_token_env = "EDGE_B_FEDERATION_TOKEN"

[federation.peers.reverse]
token_env = "EDGE_B_TUNNEL_TOKEN"
data_connections = 2           # 1–8, default 2; match edge
streams_per_connection = 16    # positive integer, default 16 (excludes control)
```

**Edge** (configure local/LAN upstreams separately and replace `local-model` with a configured model ID):

```toml
[federation]
node_id = "edge-b"

[federation.reverse]
center_url = "wss://center.example.com/_restai/federation/v1/tunnel"
token_env = "EDGE_B_TUNNEL_TOKEN"
data_connections = 2

[[federation.peers]]
id = "center"
share = true
share_models = ["local-model"]
accept_token_env = "EDGE_B_FEDERATION_TOKEN"
# Also set service_key_env when access or Portal is enabled.
```

Key operational properties:
- **Dual tokens**: Tunnel token and federation token must be distinct and unique per edge. By default tunnels expose only catalog sync and Chat Completions (JSON & SSE)—never admin APIs, arbitrary URLs, or port forwarding.
- **Reverse proxy requirements (WSS)**: Forward HTTP/1.1 WebSocket Upgrade, `Authorization`, subprotocol, and `X-RestAI-*` handshake headers on `/_restai/federation/v1/tunnel` with ≥60 s idle timeout. `ws://` is restricted to loopback IP addresses. Use `upstream_ca_file` on edges to trust private CAs without disabling verification.
- **Multiplexing & stability**: One control connection + N data connections carrying bounded HTTP/2 streams. Control disconnects invalidate the catalog and close session data connections; edges reconnect with backoff without replaying dispatched requests. Fixed-length responses set HTTP/2 `END_STREAM` on the final data frame (see [Federation Stability Report](docs/benchmarks/federation/stability/README.md)).
- **Process affinity**: Tunnel pools are shared across workers **within a single center process** and count toward `max_connections`.

#### Native TCP + TLS + HTTP/2 Reverse Federation

A center can accept both WSS and native TLS tunnels simultaneously. Add a dedicated Layer-4 listener (PEM cert/key resolved relative to config):

```toml
[federation.tls]
listen = "0.0.0.0:9443"
cert_file = "center-chain.pem"
key_file = "center-key.pem"
```

On edges, change `center_url` to `"tls://center.example.com:9443"` (explicit port required; ALPN `restai-federation-h2-v1`). Never downgrades to plaintext. Reloading rotates certificates for new connections; changing the listen address requires a restart.

#### Local GPU First, Cloud Overflow

Combine a federated edge (`peer:gpu-1`) and a `cloud` provider under one model group (full guide: [`provider-federation.toml`](src/core/examples/provider-federation.toml) and [Provider Federation Docs](docs/provider-federation.md)):

```toml
[[routing.deployments]]
id = "lab-qwen"
provider = "peer:gpu-1"
model = "qwen"

[[routing.deployments]]
id = "cloud-qwen"
provider = "cloud"
model = "qwen"

[[routing.models]]
path = "/v1/chat/completions"
model = "qwen"
deployments = ["lab-qwen", "cloud-qwen"]
strategy = "priority"
```

When the local edge tunnel is full or offline at admission time, traffic spills over to the authorized cloud deployment (confirm cloud data policy before enabling; dispatched requests are not replayed on 429 or mid-stream disconnect). Also supports `weighted` and `least_inflight`. Set `expose_imports = false` on the peer and `routing_only = true` on the route to publish only the unified model name.

#### Codex Responses WebSocket over Reverse Tunnel

Use [`federation-codex-center.toml`](src/core/examples/federation-codex-center.toml) and [`federation-codex-edge.toml`](src/core/examples/federation-codex-edge.toml). On the center, point an `openai-responses-ws` route to `upstream_url = "peer:edge"`; on the edge, explicitly grant `share_responses_ws_model` (not implied by `share_models = "all"`). Each client WS occupies one HTTP/2 CONNECT stream and enforces `store=false` across nodes while supporting `previous_response_id` on the same connection. Set `websocket_connections = 1` (< `data_connections`) on the center to isolate WS traffic from Chat data connections.

```toml
# Codex CLI config targeting the center
model_provider = "restai"
model = "your-responses-model"

[model_providers.restai]
name = "RestAI"
base_url = "http://127.0.0.1:8080/v1"
env_key = "RESTAI_API_KEY"
wire_api = "responses"
supports_websockets = true
```

#### Edge via HTTP CONNECT or SOCKS5 Proxy

Add `proxy_url` under `[federation.reverse]` (no TUN or OS system proxy required):

```toml
proxy_url = "http://127.0.0.1:7890"    # HTTP CONNECT (Basic auth if configured)
# proxy_url = "socks5://127.0.0.1:1080" # SOCKS5 (remote DNS resolution via proxy)
proxy_username = "edge-user"
proxy_password_env = "RESTAI_EDGE_PROXY_PASSWORD"
```

Applies to all control and data tunnel connections while preserving `center_url` TLS/WSS certificate verification.

---

## Token Counting, Billing, BYOK & Portal

### Count Tokens & Local Open-Source Tokenizers

Supports native Anthropic `/v1/messages/count_tokens`, Gemini `:countTokens`, OpenAI Responses `/v1/responses/input_tokens`, and gateway counting extensions for Chat Completions and Interactions—reusing model routing and auth without executing generation.

For open-source models, bind local Hugging Face `tokenizer.json` files (BPE / WordPiece / Unigram) and real chat templates via `[[token_counting.tokenizers]]` (example: [`count-tokens.toml`](src/core/examples/count-tokens.toml)). Opt in at build time with `--features local-tokenizers`; missing templates or unsupported inputs fail closed rather than approximating by character ratio.

### Request-Level BYOK

Disabled by default and enabled per route ([`byok.toml`](src/core/examples/byok.toml), [`openrouter-byok.toml`](src/core/examples/openrouter-byok.toml), [`openrouter_byok.py`](src/core/examples/openrouter_byok.py)). Clients pass their own upstream API key per request; `restai` handles transcoding, JSON/SSE usage collection, and configured cost estimation without debiting platform balances or persisting caller secrets.

### Accounting & Ledger Backends

`restai` supports three ledger modes—never double-charging across them:

1. **Local Exclusive Ledger (Single Node)**: Exclusive WAL accounting supporting flat rates ([`access.toml`](src/core/examples/access.toml)), itemized tariffs ([`billing-settlement.toml`](src/core/examples/billing-settlement.toml)), read-only dry-run previews ([`billing-preview.toml`](src/core/examples/billing-preview.toml)), speech/video/structured-decision prepaid tariffs ([`billing-multimodal.toml`](src/core/examples/billing-multimodal.toml), [`video-billing.toml`](src/core/examples/video-billing.toml)), and optional `UNKNOWN` auto-reconciliation via read-only receipt files.
2. **PostgreSQL Direct Ledger (Multi-Gateway, No Portal)**: Enable `--features postgres-ledger` to share balances across multiple gateways with local auth. See [`postgres-ledger.toml`](src/core/examples/postgres-ledger.toml) and [PostgreSQL Ledger Guide](docs/postgres-ledger.md).
3. **External Portal (`restai-portal`)**: Online key verification, centralized credit pre-authorization, local trusted metering, exclusive WAL, and idempotent batch settlement without replicating full user/key tables ([`portal.toml`](src/core/examples/portal.toml)). Inspect gateway contract capabilities with `restai --portal-contract` (verified by Portal's `pnpm gateway:check`). Supports grouped sales, dynamic text-input reservation, batch grants, streaming top-ups, and `UNKNOWN` auto-reconciliation. See [Billing Design](docs/billing-design.md).

---

## Extensibility: Server Tools (MCP) & Plugins

### Server Tools (HTTP MCP)

Register administrator-approved **HTTP MCP** servers under `server_tools` ([`src/core/examples/server_tools.toml`](src/core/examples/server_tools.toml)). `restai` discovers allowlisted read-only tools, injects tool schemas into model requests, executes `tools/call` across multiple turns, meters per-turn usage, and supports cancellation and atomic reload. Compatible with MCP `2026-07-28` / `2025-11-25` and JSON/SSE tool responses. Text, images, audio, embedded resources, and resource links return as size-bounded JSON (the gateway never fetches resource links); downstream SSE streams the final answer. Does not support stdio MCP, arbitrary REST/JS executors, or auto-approved write tools.

### JavaScript & Rust Custom Protocols / Filters

- **Protocols & Filters**: Build custom wire protocols or request/response/SSE/WebSocket filters in Rust (`ProtocolAdapter` — [`custom_protocol.rs`](src/core/examples/custom_protocol.rs)) or QuickJS (`protocol` object — [`javascript.toml`](src/core/examples/javascript.toml), [`custom_protocol.js`](src/core/examples/custom_protocol.js)).
- **QuickJS Runtime**: Enabled by default; omit with `--no-default-features --features protocols`. Provides origin-allowlisted async `fetch` (network disabled by default, bounded by count/concurrency/size/timeout), njs-style `Buffer`, `crypto`/WebCrypto, `TextEncoder`/`Decoder`, `querystring`, `zlib`, read-only XML, and opt-in async `fs` / `process.env` subsets ([`standard_library.toml`](src/core/examples/standard_library.toml)).
- **Host JSON/Protocol API**: Exposes Rust SIMD partial extraction, raw-byte replacement, built-in JSON/SSE codecs, and streaming `state.append` ([`host_protocol.toml`](src/core/examples/host_protocol.toml)).
- **SSE stream end**. Rust filters can emit buffered events from `on_sse_end` or `on_sse_end_async`. QuickJS filters can export `hooks.on_sse_end(_, state, ctx)`. On successful protocol completion or accepted EOF, each filter's output passes through the remaining filters. Flush pending text before forwarding an in-band marker such as `[DONE]`. See the [Rust tests](src/embed/tests/sse_end.rs) and [QuickJS tests](src/embed/tests/javascript.rs).
- **Observability Hook (`on_billing`)**: Reads pre-conversion upstream usage and merges cumulative token/cache/cost snapshots (observation only—not automatic debiting or exactly-once settlement).
- **Execution Model**: Runs on a bounded dedicated executor by default (optional low-latency inline mode) with in-process bytecode caching, lazy stdlib loading, and batched SSE delivery. Each session gets its own runtime/context; script changes take effect on explicit reload.

---

## Operations, Reloading & Observability

### Default Config & Explicit Hot Reload

Without `-c` / `--config`, startup, validation (`-t` / `--check`), and reload (`-s reload` / `--signal reload`) read `restai.toml` from the **current working directory**. File changes are never auto-reloaded.

```sh
cargo build --locked --release
# Terminal 1: start gateway
./target/release/restai

# Terminal 2: validate and atomically reload after editing restai.toml
./target/release/restai -t
./target/release/restai -s reload
```

Using a custom config path (use the same path for start and reload):

```sh
./target/release/restai -c /absolute/path/gateway.toml
./target/release/restai -c /absolute/path/gateway.toml -s reload
```

On validation, secret, protocol, or JS error, reload returns non-zero and **keeps serving the previous configuration**.

| Configuration Area | Reload Behavior |
| --- | --- |
| Routes, protocols, upstreams, models, `stream`, filters | Applied to subsequent requests (including next request on existing keep-alive connections) |
| Gateway/upstream secret env names, JS sources & permissions | Re-reads **running server process** environment and reinstalls scripts |
| Size limits, request timeouts, upstream connect timeout, buffer pool | Applied to new requests; in-flight requests/SSE keep their original snapshot |
| `header_timeout_secs`, `downstream_write_timeout_secs` | New connections only |
| `upstream_ca_file`, pool shards/adaptive limits, `upstream_max_connecting` | Reuses existing worker pools when unchanged; creates new transport pools when changed (old SSE drains on old pools) |
| `shutdown_timeout_secs` | Applied on subsequent shutdown |
| `listen`, `workers`, `max_connections`, `max_inflight` | Not hot-reloadable; entire reload is rejected (restart required) |

**Control Channel Security**: Reload uses loopback TCP authenticated by a 256-bit random token (works identically on Linux, macOS, and Windows—no `kill -HUP`). A `<config>.control.json` file (mode `0600` on Unix; inherits directory ACL on Windows) is created next to the config file and removed on clean exit. Keep the config directory writable only by trusted users, never commit control files, and verify the old process has exited before removing a stale file after a crash.

### Access & Error Logging

Independent `[logging.access]` and `[logging.error]` blocks support JSONL or plain text, size/time rotation, retention, and multi-target delivery (file, stdout/stderr, syslog UDP) via a shared bounded background writer that never stalls network workers. Disabled by default; see [`restai.toml`](restai.toml).

### OpenTelemetry & Metrics

Enable `--features otel` for instance-level OTLP/HTTP Traces and Metrics—including Duration, TTFT, TTFB, TPS, and conditional TPOT estimates—alongside existing Prometheus metrics, W3C trace propagation, JSONL reporting, readiness endpoints, and Rust `Observer` hooks. See [`src/core/examples/otel.toml`](src/core/examples/otel.toml).

---

## Engine Architecture, Performance & Limits

### Core Runtime Summary

| Layer | Implementation |
| --- | --- |
| **Event Loop** | Dedicated Tokio current-thread runtime per OS worker (Linux `epoll`, macOS/BSD `kqueue`, Windows `IOCP`) sharing a non-blocking listening socket |
| **Request State Machine** | `Accepted → Reading → Routing → Connecting → Headers → Streaming → Completed`; `Failed` / `Cancelled` terminal states |
| **Memory & Buffers** | Request-scoped RAII; bounded recyclable `BytesMut` pool (recycled only on unique ownership; oversized buffers not retained); immutable `Bytes` chains |
| **SSE Codec** | Incremental UTF-8, BOM, LF/CRLF/CR, multi-line `data`, comments, `event`/`id`/`retry`, per-event size caps, truncation/termination validation |
| **Streaming & Backpressure** | Pull-based backpressure with no unbounded channels; downstream disconnect drops upstream `reqwest` stream; heartbeats in conversion mode; byte-faithful raw passthrough |
| **Admission & Isolation** | Global connection, separate `max_reading` body-read, and `max_inflight` execution semaphores; optional `max_route_inflight` / `max_upstream_inflight`; shared `max_buffered_body_bytes` (default 128 MiB) |
| **JSON Fast Path** | On-demand scanning, SIMD byte search & UTF-8 validation, `simd-json` borrowed tape, worker scratch reuse, zero-DOM slice rewriting for model aliases/stream flags, fused SSE `transcode_into` |

### Upstream Performance & Resource Isolation

- **Non-blocking CLI logging**: Dedicated logging thread with a bounded drop queue (1,024 entries × 16 KiB max); drops logs under backpressure instead of stalling network workers and reports drop/truncation counts on recovery.
- **CPU Offload**: Built-in cross-protocol JSON conversions (without JSON hooks) exceeding `json_offload_threshold_bytes` (default 64 KiB) offload from the network reactor onto a bounded pool (`clamp(workers, 1, 16)`).
- **HTTPS Connection Pooling**: Optional `upstream_pool_shards` (1..=16, default 1) and adaptive `upstream_pool_max_shards` / `upstream_pool_target_requests` (default 100) scale physical HTTP/2 pools per origin per worker. `upstream_max_connecting` (default 16) caps concurrent TCP/TLS handshakes per worker generation.
- **Bounded Tail Drain**: Error bodies and post-termination SSE streams drain asynchronously up to 200 ms / 64 KiB (max `min(max_inflight, 32)` concurrent drains) to preserve HTTP connection reuse without delaying responses or `[DONE]`.
- **Inference Execution Time**: Plain HTTP model inference waits for upstream response headers, full JSON bodies, or SSE completion without timing out solely on inference duration or stream idleness. Disconnects, explicit cancellations, upstream errors, concurrency/memory budgets, and non-inference timeouts (client body read, retry window, WebSocket) remain enforced.

### Exact Zero-Copy Scope

Same-protocol SSE passthrough shares upstream `Bytes` directly; same-protocol plain JSON responses without hooks or synchronous metering stream shared `Bytes` chunks without full-body buffering; single-event SSE encoding uses payload slices and buffer chains, coalescing ready small converted events up to 64 KiB per HTTP frame. This is **user-space copy reduction**, not Linux `splice`/`sendfile` kernel zero-copy. Cross-protocol JSON conversion inherently parses and re-encodes, and TLS is not claimed as kernel zero-copy.

### Scope & Known Limitations

- Cross-protocol chat conversion covers text/system prompts, function tool definitions/calls/results, token limits, `temperature`/`top_p`, `stop`, `tool_choice`, finish reasons, and core usage for a single choice/candidate.
- Anthropic targets require explicit `max_tokens` (the gateway never fabricates a hidden default that could inflate billing). Cached input tokens roll into input totals; vendor-specific cache/reasoning breakdowns are not lossless across protocols.
- Same-protocol passthrough preserves unknown JSON fields and raw SSE bytes, but is not an arbitrary HTTP header proxy (e.g., Anthropic beta headers are not forwarded automatically).
- Workers are OS threads rather than forked processes. Live listener/worker hot-swapping, dynamic `.so`/WASM plugins, downstream HTTP/2/TLS termination, cross-node quota sync, built-in OTLP collector backends, and a full management control plane are not included.

---

## Verification & Benchmarks

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo run --locked -- --config restai.toml --check
cargo build --locked --bins --examples
python3 .github/ci/smoke.py

# Offline federation & WebSocket tests
cargo test --locked -p restai --test federation --test websocket

# Local microbenchmarks (SSE codec, JSON throughput & allocations)
cargo run --locked --release --example codec_bench -- 1000000
cargo run --locked --release --example json_bench -- 300000
cargo run --locked --release --example json_allocations
```

Tests run against real local HTTP upstreams (zero external API calls) covering incremental streaming, cancellation/slot release, truncation, secret redaction, plugin lifecycles, and the protocol conversion matrix. Microbenchmarks measure codec/JSON hot paths only and do not represent end-to-end proxy throughput, tail latency, or TLS comparisons with NGINX.

---

## License

This project is licensed under the [MIT License](LICENSE).
