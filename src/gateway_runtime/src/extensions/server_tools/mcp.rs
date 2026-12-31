//! MCP Streamable HTTP: modern per-request metadata and explicit legacy initialization.
use super::{McpServerConfig, limits::Shared, schema::Schema};
use crate::{Error, Result};
use base64::Engine;
use futures_util::StreamExt;
use http::{HeaderMap, HeaderValue, StatusCode, header};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";
pub(super) const CATALOGUE_LIMIT: usize = 512 * 1024;
pub(super) struct Server {
    pub config: McpServerConfig,
    client: reqwest::Client,
    url: reqwest::Url,
    auth: Option<HeaderValue>,
    shared: Arc<Shared>,
    capacity: Arc<tokio::sync::Semaphore>,
    directory: Arc<tokio::sync::OnceCell<super::limits::Directory>>,
}
pub(super) struct Session {
    server: Arc<Server>,
    version: &'static str,
    session: Option<HeaderValue>,
    next: AtomicU64,
    timeout: Duration,
}
struct Reply {
    status: StatusCode,
    value: Option<Value>,
    session: Option<HeaderValue>,
}
fn transport_error(e: reqwest::Error) -> Error {
    if e.is_timeout() {
        Error::Timeout("MCP HTTP request")
    } else {
        Error::Protocol("MCP HTTP transport failed".into())
    }
}
fn protocol() -> Error {
    Error::Protocol("invalid or unsupported MCP response".into())
}
impl Reply {
    fn code(&self) -> Option<i64> {
        self.value.as_ref()?.get("error")?.get("code")?.as_i64()
    }
    fn result(self) -> Result<Value> {
        if !self.status.is_success() {
            return Err(Error::Protocol("MCP server rejected request".into()));
        }
        let v = self.value.ok_or_else(protocol)?;
        if v.get("error").is_some() {
            return Err(Error::Protocol("MCP JSON-RPC request failed".into()));
        }
        let r = v
            .get("result")
            .filter(|r| r.is_object())
            .ok_or_else(protocol)?;
        match r.get("resultType") {
            None => {},
            Some(Value::String(kind)) if kind == "complete" => {},
            Some(Value::String(kind)) if kind == "input_required" => return Err(Error::Unsupported("MCP interaction requires an approval/input channel; automatic approval is disabled".into())),
            _ => return Err(protocol()),
        }
        Ok(r.clone())
    }
}
impl Server {
    pub fn prepare(
        c: &McpServerConfig,
        token: Option<String>,
        shared: Arc<Shared>,
        gateway: &crate::config::Config,
        generation: usize,
    ) -> Result<Arc<Self>> {
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(super::network::resolver(c.allow_private_network))
            .connect_timeout(Duration::from_secs(gateway.connect_timeout_secs))
            .pool_idle_timeout(Duration::from_secs(60));
        if let Some(ca) = &gateway.upstream_ca_file {
            for cert in reqwest::Certificate::from_pem_bundle(&std::fs::read(ca)?)
                .map_err(|_| Error::Config("invalid MCP CA bundle".into()))?
            {
                builder = builder.add_root_certificate(cert);
            }
        }
        let credential_digest = ring::digest::digest(
            &ring::digest::SHA256,
            token.as_deref().unwrap_or("").as_bytes(),
        );
        let directory = shared.directory(format!(
            "{generation}:{}:{:x?}",
            c.id,
            credential_digest.as_ref()
        ))?;
        let mut auth = token
            .map(|t| {
                HeaderValue::from_str(&format!("Bearer {t}"))
                    .map_err(|_| Error::Config("invalid MCP credential".into()))
            })
            .transpose()?;
        if let Some(a) = &mut auth {
            a.set_sensitive(true);
        }
        Ok(Arc::new(Self {
            config: c.clone(),
            client: builder
                .build()
                .map_err(|_| Error::Config("cannot build MCP HTTP client".into()))?,
            url: reqwest::Url::parse(&c.url)
                .map_err(|_| Error::Config("invalid MCP URL".into()))?,
            auth,
            directory,
            capacity: shared.server(&c.id, c.max_inflight)?,
            shared,
        }))
    }
    pub async fn connect(self: &Arc<Self>, timeout: Duration) -> Result<Arc<Session>> {
        if self.config.protocol_versions.iter().any(|v| v == MODERN) {
            let session = Session {
                server: self.clone(),
                version: MODERN,
                session: None,
                next: AtomicU64::new(1),
                timeout,
            };
            let reply = session
                .rpc("server/discover", json!({}), &[], CATALOGUE_LIMIT)
                .await?;
            let legacy_allowed = self.config.protocol_versions.iter().any(|v| v == LEGACY);
            if reply.status.is_success() && reply.code().is_none() {
                let r = reply.result()?;
                let supported = r
                    .get("supportedVersions")
                    .and_then(Value::as_array)
                    .ok_or_else(protocol)?;
                if supported.iter().any(|v| v == MODERN) {
                    if !r
                        .get("capabilities")
                        .is_some_and(|c| c.get("tools").is_some_and(Value::is_object))
                    {
                        return Err(protocol());
                    }
                    return Ok(Arc::new(session));
                }
                if !legacy_allowed || !supported.iter().any(|v| v == LEGACY) {
                    return Err(protocol());
                }
            } else if reply.code() == Some(-32022) {
                let supported = reply
                    .value
                    .as_ref()
                    .and_then(|v| v.pointer("/error/data/supported"))
                    .and_then(Value::as_array)
                    .ok_or_else(protocol)?;
                if !legacy_allowed || !supported.iter().any(|v| v == LEGACY) {
                    return Err(protocol());
                }
            } else if matches!(reply.code(), Some(-32020 | -32021))
                || !legacy_allowed
                || !(matches!(reply.status.as_u16(), 400 | 404 | 405)
                    || reply.status.is_success() && reply.code() == Some(-32601))
            {
                return Err(protocol());
            }
        }
        if !self.config.protocol_versions.iter().any(|v| v == LEGACY) {
            return Err(protocol());
        }
        let mut session = Session {
            server: self.clone(),
            version: LEGACY,
            session: None,
            next: AtomicU64::new(1),
            timeout,
        };
        let reply=session.rpc("initialize",json!({"protocolVersion":LEGACY,"capabilities":{},"clientInfo":{"name":"restai","version":env!("CARGO_PKG_VERSION")}}),&[],CATALOGUE_LIMIT).await?;
        let sid = reply.session.clone();
        let r = reply.result()?;
        if r.get("protocolVersion").and_then(Value::as_str) != Some(LEGACY)
            || !r
                .get("capabilities")
                .is_some_and(|c| c.get("tools").is_some_and(Value::is_object))
        {
            return Err(protocol());
        }
        if sid.as_ref().is_some_and(|v| {
            v.as_bytes().is_empty() || v.as_bytes().len() > 512 || v.to_str().is_err()
        }) {
            return Err(protocol());
        }
        session.session = sid;
        session.initialized().await?;
        Ok(Arc::new(session))
    }
}
impl Session {
    fn headers(&self, method: &str, params: &Value) -> Result<HeaderMap> {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        h.insert(
            header::ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        h.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        h.insert(
            "mcp-protocol-version",
            HeaderValue::from_static(self.version),
        );
        if let Some(a) = &self.server.auth {
            h.insert(header::AUTHORIZATION, a.clone());
        }
        if self.version == MODERN {
            h.insert(
                "mcp-method",
                HeaderValue::from_str(method).map_err(|_| protocol())?,
            );
            if let Some(name) = params.get("name").and_then(Value::as_str) {
                h.insert("mcp-name", header_value(name)?);
            }
        } else if let Some(s) = &self.session {
            h.insert("mcp-session-id", s.clone());
        }
        Ok(h)
    }
    async fn initialized(&self) -> Result<()> {
        let _global = self.server.shared.call()?;
        let _server = self
            .server
            .capacity
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let response = self
            .server
            .client
            .post(self.server.url.clone())
            .headers(self.headers("notifications/initialized", &json!({}))?)
            .timeout(self.timeout)
            .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .send()
            .await
            .map_err(transport_error)?;
        if response.status() != StatusCode::ACCEPTED {
            return Err(protocol());
        }
        Ok(())
    }
    async fn rpc(
        &self,
        method: &str,
        mut params: Value,
        custom: &[(String, String)],
        limit: usize,
    ) -> Result<Reply> {
        let _global = self.server.shared.call()?;
        let _server = self
            .server
            .capacity
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        if self.version == MODERN {
            params["_meta"] = json!({"io.modelcontextprotocol/protocolVersion":MODERN,"io.modelcontextprotocol/clientInfo":{"name":"restai","version":env!("CARGO_PKG_VERSION")},"io.modelcontextprotocol/clientCapabilities":{}});
        }
        if method == "tools/call" {
            params["_meta"]["progressToken"] = json!(id);
        }
        let mut headers = self.headers(method, &params)?;
        if self.version == MODERN {
            for (name, value) in custom {
                headers.insert(
                    http::HeaderName::from_bytes(format!("mcp-param-{name}").as_bytes())
                        .map_err(|_| protocol())?,
                    header_value(value)?,
                );
            }
        }
        let body =
            crate::json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        if body.len() > 1024 * 1024
            || headers
                .iter()
                .map(|(n, v)| n.as_str().len() + v.as_bytes().len())
                .sum::<usize>()
                > 16 * 1024
        {
            return Err(Error::Limit("MCP request bytes/headers"));
        }
        let response = self
            .server
            .client
            .post(self.server.url.clone())
            .headers(headers)
            .timeout(self.timeout)
            .body(body)
            .send()
            .await
            .map_err(transport_error)?;
        let status = response.status();
        let session = response.headers().get("mcp-session-id").cloned();
        if response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|h| h != "identity")
        {
            return Err(protocol());
        }
        if response.content_length().is_some_and(|n| n > limit as u64) {
            return Err(Error::UpstreamLimit("MCP response bytes"));
        }
        let ct = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let sse = ct.eq_ignore_ascii_case("text/event-stream");
        let is_json = ct.eq_ignore_ascii_case("application/json");
        if status.is_success() && !sse && !is_json {
            return Err(protocol());
        }
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        let mut decoder = crate::sse::Decoder::new(limit);
        let mut used = 0usize;
        let mut notifications = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(transport_error)?;
            used = used
                .checked_add(chunk.len())
                .ok_or(Error::UpstreamLimit("MCP response bytes"))?;
            if used > limit {
                return Err(Error::UpstreamLimit("MCP response bytes"));
            }
            if sse {
                let mut result = None;
                for event in decoder.push_bytes(chunk)? {
                    if event.data.is_empty() {
                        continue;
                    }
                    let v: Value = crate::json::from_slice(&event.data).map_err(|_| protocol())?;
                    if v.get("method").is_some() {
                        if v.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
                            || v.get("method").and_then(Value::as_str)
                                == Some("notifications/progress")
                                && (method != "tools/call"
                                    || v.pointer("/params/progressToken").and_then(Value::as_u64)
                                        != Some(id))
                            || v.get("id").is_some()
                            || !matches!(
                                v.get("method").and_then(Value::as_str),
                                Some("notifications/progress" | "notifications/message")
                            )
                        {
                            return Err(protocol());
                        }
                        notifications += 1;
                        if notifications > 256 {
                            return Err(Error::UpstreamLimit("MCP notifications"));
                        }
                    } else {
                        validate_envelope(&v, id)?;
                        if result.replace(v).is_some() {
                            return Err(protocol());
                        }
                    }
                }
                if let Some(value) = result {
                    return Ok(Reply {
                        status,
                        value: Some(value),
                        session,
                    });
                }
            } else {
                bytes.extend_from_slice(&chunk);
            }
        }
        if sse {
            decoder.finish()?;
            return Err(protocol());
        }
        let value = crate::json::from_slice::<Value>(&bytes).ok();
        if let Some(v) = &value {
            // Legacy HTTP servers may reject a pre-initialization probe with id:null
            // (or a transport-generated id). This is NOT a business-call response.
            // Permit only that narrow, non-modern probe failure to reach era detection.
            let legacy_probe = method == "server/discover"
                && matches!(status.as_u16(), 400 | 404 | 405)
                && v.get("result").is_none()
                && v.pointer("/error/code")
                    .and_then(Value::as_i64)
                    .is_some_and(|code| !matches!(code, -32022..=-32020));
            if !legacy_probe {
                validate_envelope(v, id)?;
            }
        } else if status.is_success() {
            return Err(protocol());
        }
        Ok(Reply {
            status,
            value,
            session,
        })
    }
    pub async fn list(&self) -> Result<Vec<Value>> {
        let directory = self
            .server
            .directory
            .get_or_try_init(|| async {
                let entries = self.list_uncached().await?;
                let mut budget = self.server.shared.lease();
                budget.resize(crate::json::to_vec(&entries)?.len())?;
                Ok::<_, Error>(super::limits::Directory {
                    version: self.version.into(),
                    entries,
                    _budget: budget,
                })
            })
            .await?;
        if directory.version != self.version {
            return Err(Error::Protocol(
                "MCP protocol changed; explicitly reload the tools policy".into(),
            ));
        }
        Ok(directory.entries.clone())
    }
    async fn list_uncached(&self) -> Result<Vec<Value>> {
        catalogue(&mut { self }).await
    }
    pub async fn call(
        &self,
        name: &str,
        args: Value,
        schema: &Schema,
        max: usize,
    ) -> Result<Value> {
        let mut headers = Vec::new();
        for (header, path) in &schema.headers {
            let value = path.iter().try_fold(&args, |v, p| v.get(p));
            if let Some(v) = value.filter(|v| !v.is_null()) {
                let text = match v {
                    Value::String(v) => v.clone(),
                    Value::Bool(v) => v.to_string(),
                    Value::Number(v)
                        if v.as_i64()
                            .map(i128::from)
                            .or_else(|| v.as_u64().map(i128::from))
                            .is_some_and(|v| {
                                (-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&v)
                            }) =>
                    {
                        v.to_string()
                    }
                    _ => return Err(protocol()),
                };
                headers.push((header.clone(), text));
            }
        }
        self.rpc(
            "tools/call",
            json!({"name":name,"arguments":args}),
            &headers,
            max,
        )
        .await?
        .result()
    }
    pub async fn close(&self) {
        let Some(session) = &self.session else {
            return;
        };
        let Ok(_global) = self.server.shared.call() else {
            return;
        };
        let Ok(_server) = self.server.capacity.clone().try_acquire_owned() else {
            return;
        };
        if let Ok(mut h) = self.headers("", &json!({})) {
            h.insert("mcp-session-id", session.clone());
            let _ = self
                .server
                .client
                .delete(self.server.url.clone())
                .headers(h)
                .timeout(self.timeout.min(Duration::from_millis(250)))
                .send()
                .await;
        }
    }
}
fn validate_envelope(v: &Value, id: u64) -> Result<()> {
    if v.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || v.get("id").and_then(Value::as_u64) != Some(id)
        || v.get("result").is_some() == v.get("error").is_some()
        || v.get("error")
            .is_some_and(|e| e.get("code").and_then(Value::as_i64).is_none())
    {
        return Err(protocol());
    }
    Ok(())
}
fn header_value(s: &str) -> Result<HeaderValue> {
    let text = if s.is_ascii()
        && !s.bytes().any(|b| b < 32 || b == 127)
        && s.trim() == s
        && !(s.starts_with("=?base64?") && s.ends_with("?="))
    {
        s.into()
    } else {
        format!(
            "=?base64?{}?=",
            base64::engine::general_purpose::STANDARD.encode(s)
        )
    };
    HeaderValue::from_str(&text).map_err(|_| protocol())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn base64_header_sentinel_cannot_be_ambiguous() {
        assert_eq!(header_value("us-west1").unwrap(), "us-west1");
        assert_eq!(header_value("世界").unwrap(), "=?base64?5LiW55WM?=");
        assert_ne!(
            header_value("=?base64?literal?=").unwrap(),
            "=?base64?literal?="
        );
    }
    #[test]
    fn malformed_result_type_never_becomes_success() {
        for kind in [
            json!(42),
            json!(null),
            json!(true),
            json!("unknown"),
            json!("input_required"),
        ] {
            let reply = Reply {
                status: StatusCode::OK,
                session: None,
                value: Some(
                    json!({"jsonrpc":"2.0","id":1,"result":{"resultType":kind,"content":[]}}),
                ),
            };
            assert!(reply.result().is_err());
        }
    }
    #[test]
    fn rpc_identity_and_result_are_required() {
        assert!(validate_envelope(&json!({"jsonrpc":"2.0","id":2,"result":{}}), 1).is_err());
        assert!(
            validate_envelope(
                &json!({"jsonrpc":"2.0","id":1,"result":{},"error":{"code":-1}}),
                1
            )
            .is_err()
        );
    }
}

// Native read-only tools and trusted embed transports share one bounded
// catalogue implementation, including cursor and aggregate byte limits.
trait Pages: Send {
    fn list_page(&mut self, params: Value) -> futures_util::future::BoxFuture<'_, Result<Value>>;
}
impl Pages for &Session {
    fn list_page(&mut self, params: Value) -> futures_util::future::BoxFuture<'_, Result<Value>> {
        Box::pin(async move {
            self.rpc("tools/list", params, &[], CATALOGUE_LIMIT)
                .await?
                .result()
        })
    }
}
impl<T: ClientTransport> Pages for ClientSession<T> {
    fn list_page(&mut self, params: Value) -> futures_util::future::BoxFuture<'_, Result<Value>> {
        Box::pin(self.rpc("tools/list", params))
    }
}
async fn catalogue(page: &mut dyn Pages) -> Result<Vec<Value>> {
    let mut all = Vec::new();
    let mut cursor = None;
    let mut cursors = HashSet::new();
    let mut bytes = 0usize;
    for _ in 0..32 {
        let params = cursor
            .as_ref()
            .map_or_else(|| json!({}), |c| json!({"cursor":c}));
        let r = page.list_page(params).await?;
        bytes = bytes
            .checked_add(crate::json::to_vec(&r)?.len())
            .ok_or(Error::UpstreamLimit("MCP catalogue bytes"))?;
        if bytes > CATALOGUE_LIMIT {
            return Err(Error::UpstreamLimit("MCP catalogue bytes"));
        }
        for t in r
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(protocol)?
        {
            if all.len() >= 256 {
                return Err(Error::UpstreamLimit("MCP tools count"));
            }
            all.push(t.clone());
        }
        match r.get("nextCursor") {
            None | Some(Value::Null) => return Ok(all),
            Some(Value::String(c))
                if !c.is_empty() && c.len() <= 4096 && cursors.insert(c.clone()) =>
            {
                cursor = Some(c.clone())
            }
            _ => return Err(protocol()),
        }
    }
    Err(Error::UpstreamLimit("MCP pagination"))
}

/// A transport selected by an embedding application. The host owns grants,
/// process creation, credentials, cancellation and network policy. This API
/// never enables new transports in the gateway's server_tools configuration.
pub trait ClientTransport: Send {
    fn exchange<'a>(
        &'a mut self,
        message: &'a Value,
    ) -> futures_util::future::BoxFuture<'a, Result<Value>>;
    fn negotiated(&mut self, _version: &str) {}
}

/// An initialized host transport. Drop the session on error or cancellation.
/// Commands are never replayed. Only advertised tool names may be called.
pub struct ClientSession<T> {
    transport: T,
    seq: u64,
    tools: Vec<Value>,
}
impl<T: ClientTransport> ClientSession<T> {
    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        let mut message = json!({"jsonrpc":"2.0","method":method,"params":params});
        let notify = method.starts_with("notifications/");
        if !notify {
            self.seq = self.seq.checked_add(1).ok_or_else(protocol)?;
            message["id"] = json!(self.seq);
        }
        let reply = self.transport.exchange(&message).await?;
        if notify {
            return Ok(Value::Null);
        }
        validate_envelope(&reply, self.seq)?;
        Reply {
            value: Some(reply),
            status: StatusCode::OK,
            session: None,
        }
        .result()
    }
    pub async fn connect(transport: T, version: &str, client_name: &str) -> Result<Self> {
        let mut session = Self {
            transport,
            seq: 0,
            tools: Vec::new(),
        };
        let init = session
            .rpc(
                "initialize",
                json!({"protocolVersion":version,"capabilities":{},
            "clientInfo":{"name":client_name,"version":env!("CARGO_PKG_VERSION")}}),
            )
            .await?;
        let version = init["protocolVersion"]
            .as_str()
            .filter(|v| !v.is_empty() && v.len() <= 64 && v.bytes().all(|c| c.is_ascii_graphic()))
            .ok_or_else(protocol)?;
        session.transport.negotiated(version);
        session.rpc("notifications/initialized", json!({})).await?;
        session.tools = catalogue(&mut session).await?;
        Ok(session)
    }
    pub fn tools(&self) -> &[Value] {
        &self.tools
    }
    pub fn into_transport(self) -> T {
        self.transport
    }
    pub async fn call(&mut self, name: &str, args: Value) -> Result<Value> {
        if !args.is_object() || !self.tools.iter().any(|t| t["name"].as_str() == Some(name)) {
            return Err(Error::Invalid(
                "unknown MCP tool or invalid arguments".into(),
            ));
        }
        self.rpc("tools/call", json!({"name":name,"arguments":args}))
            .await
    }
}

#[cfg(test)]
mod host_transport_tests {
    use super::*;
    struct Mock(bool);
    impl ClientTransport for Mock {
        fn exchange<'a>(
            &'a mut self,
            m: &'a Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value>> {
            Box::pin(async move {
                let result = match m["method"].as_str().unwrap() {
                    "initialize" => json!({"protocolVersion":"2025-06-18"}),
                    "notifications/initialized" => {
                        assert!(m["id"].is_null());
                        return Ok(Value::Null);
                    }
                    "tools/list" if self.0 || m["params"]["cursor"].is_null() => {
                        json!({"tools":[],"nextCursor":"next"})
                    }
                    "tools/list" => json!({"tools":[{"name":"echo"}]}),
                    "tools/call" => json!({"content":[]}),
                    _ => panic!(),
                };
                Ok(json!({"jsonrpc":"2.0","id":m["id"],"result":result}))
            })
        }
    }
    #[tokio::test]
    async fn catalogue_and_call_are_bounded() {
        assert!(
            ClientSession::connect(Mock(true), "2025-06-18", "host")
                .await
                .is_err()
        );
        let mut client = ClientSession::connect(Mock(false), "2025-06-18", "host")
            .await
            .unwrap();
        assert_eq!(client.tools().len(), 1);
        assert!(client.call("other", json!({})).await.is_err());
        assert!(client.call("echo", json!({})).await.is_ok());
    }
}
