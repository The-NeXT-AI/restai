//! User-defined server tools use HTTP MCP directly. No stdio, shell, JS or ad-hoc REST executor.
mod config;
mod content;
pub(crate) mod conversation;
pub(crate) mod limits;
mod mcp;
pub use mcp::{ClientSession, ClientTransport};
mod network;
mod schema;
use crate::{
    Error, Result,
    config::secrets::ResolvedSecrets,
    protocol::{Content, Tool},
};
pub use config::{McpServerConfig, ServerToolsConfig, ToolProfile, ToolRoute};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
    time::Duration,
};

/// CLI loader sidecar: preserve Config/GatewayConfig/Route Rust struct construction.
/// Config::load intentionally still rejects server_tools rather than silently losing grants.
pub fn load_config(
    path: impl AsRef<Path>,
) -> Result<(crate::config::Config, Option<ServerToolsConfig>)> {
    load_file(path.as_ref(), None)
}

/// Load the CLI policy and its generation-local extensions together.
pub fn load_with_registry(
    path: &Path,
    registry: &mut crate::plugin::Registry,
) -> Result<crate::config::Config> {
    let (config, tools) = load_file(path, Some(registry))?;
    if let Some(tools) = tools {
        registry.register_server_tools(tools)?;
    }
    Ok(config)
}

fn load_file(
    path: &Path,
    registry: Option<&mut crate::plugin::Registry>,
) -> Result<(crate::config::Config, Option<ServerToolsConfig>)> {
    let text = std::fs::read_to_string(path)?;
    let mut file: toml::Value = toml::from_str(&text).map_err(|e| Error::Config(e.to_string()))?;
    if let Some(registry) = registry {
        registry.import_policy = crate::config::federation::ImportPolicy::extract(&mut file)?;
        registry.import_policy.load_tls(&mut file, path)?;
    }
    let tools = file
        .as_table_mut()
        .ok_or_else(|| Error::Config("configuration must be a table".into()))?
        .remove("server_tools")
        .map(|v| {
            v.try_into::<ServerToolsConfig>()
                .map_err(|e| Error::Config(e.to_string()))
        })
        .transpose()?;
    let mut c: crate::config::Config = file
        .try_into()
        .map_err(|e: toml::de::Error| Error::Config(e.to_string()))?;
    c.resolve_paths(path);
    Ok((c, tools))
}
#[derive(Clone)]
pub(crate) struct Prepared {
    config: Arc<ServerToolsConfig>,
    servers: HashMap<String, Arc<mcp::Server>>,
    pub(crate) shared: Arc<limits::Shared>,
}
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RequestExtension {
    server_tools: RequestSelection,
}
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RequestSelection {
    profile: Option<String>,
    mode: Option<String>,
    allow: Option<Vec<String>>,
    max_tool_calls: Option<usize>,
    max_total_output_tokens: Option<u64>,
}
pub(crate) struct Selection {
    pub profile: ToolProfile,
    allow: Option<HashSet<String>>,
}
impl Prepared {
    pub fn prepare(
        c: Arc<ServerToolsConfig>,
        gateway: &crate::config::Config,
        secrets: &ResolvedSecrets,
        bank: &limits::StateBank,
    ) -> Result<Arc<Self>> {
        let shared = bank.prepare(&c)?;
        let mut servers = HashMap::new();
        let generation = Arc::as_ptr(&c) as usize;
        for s in &c.servers {
            let token = s
                .credential_ref
                .as_deref()
                .map(|r| secrets.get(r))
                .transpose()?;
            servers.insert(
                s.id.clone(),
                mcp::Server::prepare(s, token, shared.clone(), gateway, generation)?,
            );
        }
        Ok(Arc::new(Self {
            config: c,
            servers,
            shared,
        }))
    }
    pub fn wants_request(&self, path: &str, bytes: &[u8]) -> bool {
        self.config.routes.iter().any(|r| {
            r.path == path
                && (r.default_profile.is_some()
                    || memchr::memmem::find(bytes, b"_restai").is_some()
                    || bytes.contains(&b'\\'))
        })
    }
    pub fn select(
        &self,
        path: &str,
        input: &mut Value,
        identity: Option<(u64, u64)>,
    ) -> Result<Option<Selection>> {
        let route = self
            .config
            .routes
            .iter()
            .find(|r| r.path == path)
            .ok_or_else(|| Error::Invalid("server_tools route is not enabled".into()))?;
        let extension = input
            .as_object_mut()
            .ok_or_else(|| Error::Invalid("request must be object".into()))?
            .remove("_restai");
        let selected = extension
            .map(|v| crate::json::from_slice::<RequestExtension>(&crate::json::to_vec(&v)?))
            .transpose()?
            .map(|v| v.server_tools)
            .unwrap_or_default();
        match selected.mode.as_deref() {
            Some("off") => {
                if selected.profile.is_some() || selected.allow.is_some() {
                    return Err(Error::Invalid("off cannot select MCP tools".into()));
                }
                return Ok(None);
            }
            None | Some("auto") => {}
            _ => return Err(Error::Invalid("invalid server_tools mode".into())),
        }
        let Some(id) = selected.profile.as_ref().or(route.default_profile.as_ref()) else {
            return Ok(None);
        };
        if !route.profiles.contains(id) {
            return Err(forbidden());
        }
        let mut profile = self
            .config
            .profiles
            .iter()
            .find(|p| &p.id == id)
            .ok_or_else(forbidden)?
            .clone();
        if let Some((tenant, key)) = identity
            && (!profile.tenant_ids.contains(&tenant) || !profile.credential_ids.contains(&key))
        {
            return Err(forbidden());
        }
        if let Some(n) = selected.max_tool_calls {
            if n == 0 || n > profile.max_tool_calls {
                return Err(Error::Invalid(
                    "request cannot increase MCP tool budget".into(),
                ));
            }
            profile.max_tool_calls = n;
            profile.max_parallel_calls = profile.max_parallel_calls.min(n);
        }
        if let Some(n) = selected.max_total_output_tokens {
            if n == 0 || n > profile.max_total_output_tokens {
                return Err(Error::Invalid(
                    "request cannot increase MCP token budget".into(),
                ));
            }
            profile.max_total_output_tokens = n;
        }
        let allow = selected
            .allow
            .map(|a| {
                if a.len() > 256 {
                    return Err(Error::Limit("MCP requested tools"));
                }
                for id in &a {
                    if !profile.servers.iter().any(|s| {
                        self.servers.get(s).is_some_and(|server| {
                            server
                                .config
                                .allowed_tools
                                .iter()
                                .any(|t| id == &format!("{s}.{t}"))
                        })
                    }) || !profile.tools.is_empty() && !profile.tools.contains(id)
                    {
                        return Err(forbidden());
                    }
                }
                Ok(a.into_iter().collect())
            })
            .transpose()?;
        Ok(Some(Selection { profile, allow }))
    }
    /// Pin one authenticated run's catalogue. Never share legacy sessions or definitions across principals.
    pub async fn discover(&self, selection: &Selection) -> Result<Catalogue> {
        let mut tools = HashMap::new();
        let mut sessions = Vec::new();
        let mut bytes = 0usize;
        for id in &selection.profile.servers {
            let server = self.servers.get(id).expect("validated MCP server");
            let session = server
                .connect(Duration::from_millis(selection.profile.max_tool_timeout_ms))
                .await?;
            let mut names = HashSet::new();
            for raw in session.list().await? {
                let name = raw
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty() && n.len() <= 128)
                    .ok_or_else(|| Error::Protocol("invalid MCP tool name".into()))?;
                if !names.insert(name.to_owned()) {
                    return Err(Error::Protocol("duplicate MCP tool name".into()));
                }
                if !server.config.allowed_tools.iter().any(|n| n == name) {
                    continue;
                }
                let public = format!("{id}.{name}");
                if !selection.profile.tools.is_empty() && !selection.profile.tools.contains(&public)
                    || selection
                        .allow
                        .as_ref()
                        .is_some_and(|a| !a.contains(&public))
                {
                    continue;
                }
                let input = match raw
                    .get("inputSchema")
                    .cloned()
                    .map(|s| schema::Schema::compile(s, true))
                    .transpose()
                {
                    Ok(Some(s)) => s,
                    _ => {
                        tracing::warn!(
                            "excluded MCP tool with unsupported input schema/header annotation"
                        );
                        continue;
                    }
                };
                let output = match raw
                    .get("outputSchema")
                    .map(|v| schema::Schema::compile(v.clone(), false))
                    .transpose()
                {
                    Ok(s) => s,
                    Err(_) => {
                        tracing::warn!("excluded MCP tool with unsupported output schema");
                        continue;
                    }
                };
                let description = raw.get("description").and_then(Value::as_str).unwrap_or("");
                if description.len() > 8192 {
                    return Err(Error::UpstreamLimit("MCP tool description"));
                }
                let digest = ring::digest::digest(&ring::digest::SHA256, public.as_bytes());
                let wire = format!(
                    "rt_{}",
                    digest.as_ref()[..20]
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                );
                bytes = bytes
                    .checked_add(crate::json::to_vec(&raw)?.len())
                    .ok_or(Error::UpstreamLimit("MCP catalogue"))?;
                if bytes > mcp::CATALOGUE_LIMIT || tools.len() >= 256 {
                    return Err(Error::UpstreamLimit("MCP catalogue"));
                }
                let entry = Discovered {
                    definition: Tool {
                        name: wire.clone(),
                        description: description.into(),
                        parameters: input.model_value(),
                        strict: None,
                    },
                    session: session.clone(),
                    remote: name.into(),
                    input,
                    output,
                };
                if tools.insert(wire, entry).is_some() {
                    return Err(Error::Protocol("MCP tool identifier collision".into()));
                }
            }
            sessions.push(session);
        }
        if tools.is_empty() {
            return Err(Error::Invalid(
                "no authorized MCP tools are available".into(),
            ));
        }
        Ok(Catalogue {
            tools,
            sessions,
            bytes,
        })
    }
}
fn forbidden() -> Error {
    Error::Policy {
        status: http::StatusCode::FORBIDDEN,
        reason: "server_tools_access_denied",
        retry_after: None,
    }
}
#[derive(Clone)]
struct Discovered {
    definition: Tool,
    session: Arc<mcp::Session>,
    remote: String,
    input: schema::Schema,
    output: Option<schema::Schema>,
}
pub(crate) struct Catalogue {
    tools: HashMap<String, Discovered>,
    sessions: Vec<Arc<mcp::Session>>,
    pub bytes: usize,
}
impl Catalogue {
    pub fn definitions(&self) -> Vec<Tool> {
        let mut t: Vec<_> = self.tools.values().map(|t| t.definition.clone()).collect();
        t.sort_by(|a, b| a.name.cmp(&b.name));
        t
    }
    pub fn validate_batch(
        &self,
        calls: &[Content],
        p: &ToolProfile,
        seen: &mut HashSet<String>,
        _round: usize,
    ) -> Result<usize> {
        let mut count = 0;
        for part in calls {
            if let Content::ToolCall {
                id,
                name,
                arguments,
                ..
            } = part
            {
                count += 1;
                if id.is_empty() || id.len() > 512 || !seen.insert(id.clone()) {
                    return Err(Error::Protocol(
                        "invalid/duplicate model tool call ID".into(),
                    ));
                }
                let t = self.tools.get(name).ok_or_else(|| {
                    Error::Protocol("model requested an unregistered MCP tool".into())
                })?;
                if !arguments.is_object()
                    || crate::json::to_vec(arguments)?.len()
                        > p.max_arguments_bytes.min(1024 * 1024 - 16 * 1024)
                {
                    return Err(Error::Protocol("invalid MCP call arguments".into()));
                }
                t.input.validate(arguments)?;
            }
        }
        Ok(count)
    }
    pub async fn execute(
        &self,
        calls: &[Content],
        p: &ToolProfile,
    ) -> Result<Vec<(String, String, Value)>> {
        type CallResult = Result<(usize, String, String, Value)>;
        let mut work: Vec<futures_util::future::BoxFuture<'static, CallResult>> = Vec::new();
        for (i, part) in calls
            .iter()
            .filter(|p| matches!(p, Content::ToolCall { .. }))
            .enumerate()
        {
            let Content::ToolCall {
                id,
                name,
                arguments,
                ..
            } = part
            else {
                unreachable!()
            };
            let t = self.tools.get(name).expect("validated tool").clone();
            let (id, name, args, max) = (
                id.clone(),
                name.clone(),
                arguments.clone(),
                p.max_result_bytes,
            );
            work.push(Box::pin(async move {
                let r=t.session.call(&t.remote,args,&t.input,max).await?;
                if r.get("isError").is_some_and(|v|!v.is_boolean()){return Err(Error::Protocol("MCP isError must be boolean".into()));}
                for c in r.get("content").and_then(Value::as_array).ok_or_else(||Error::Protocol("MCP result content required".into()))? {
                    content::validate(c)?;
                }
                if let Some(schema)=&t.output && r.get("isError").and_then(Value::as_bool)!=Some(true) {schema.validate(r.get("structuredContent").ok_or_else(||Error::Protocol("MCP structuredContent required by outputSchema".into()))?)?;}
                let mut result=json!({"content":r["content"],"isError":r.get("isError").and_then(Value::as_bool).unwrap_or(false)});
                if let Some(value)=r.get("structuredContent"){result["structuredContent"]=value.clone();}
                Ok((i,id,name,result))
            }));
        }
        let tasks = stream::iter(work).buffer_unordered(p.max_parallel_calls);
        futures_util::pin_mut!(tasks);
        let mut results = Vec::new();
        while let Some(r) = tasks.next().await {
            results.push(r?);
        }
        results.sort_by_key(|r| r.0);
        Ok(results
            .into_iter()
            .map(|(_, id, name, r)| (id, name, r))
            .collect())
    }
    pub async fn close(&self) {
        for s in &self.sessions {
            s.close().await;
        }
    }
}
