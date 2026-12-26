//! File-only provider/model shorthand, compiled once into the existing policy.
use crate::{
    Error, Result,
    routing::{DeploymentConfig, ModelRoute, RoutingConfig},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Provider {
    name: String,
    upstream_protocol: String,
    upstream_url: String,
    api_key_env: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RouteModel {
    Name(String),
    Config(RouteModelConfig),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteModelConfig {
    model: String,
    retry: Option<super::inference_retry::RetryOverride>,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Config(message.into())
}

/// Normalize endpoint/model API-key overrides into ordinary channel references.
pub(super) fn apply_upstream_key_overrides(value: &mut Value) -> Result<()> {
    let root = value
        .as_object_mut()
        .expect("validated configuration table");
    let Some(overrides) = root.remove("upstream_api_key_env") else {
        return Ok(());
    };
    let overrides: HashMap<String, String> = serde_json::from_value(overrides)?;
    if overrides.len() > 4096 || overrides.values().any(String::is_empty) {
        return Err(invalid("invalid upstream_api_key_env overrides"));
    }
    let apply = |entries: Option<&mut Value>, url_field: &str, model_field: &str| {
        for channel in entries.and_then(Value::as_array_mut).into_iter().flatten() {
            let Some(channel) = channel.as_object_mut() else {
                continue;
            };
            let Some(url) = channel.get(url_field).and_then(Value::as_str) else {
                continue;
            };
            let Some(model) = channel.get(model_field).and_then(Value::as_str) else {
                continue;
            };
            if let Some(reference) = overrides.get(&format!("{url}#{model}")) {
                channel.insert("api_key_env".into(), json!(reference));
            }
        }
    };
    apply(root.get_mut("routes"), "upstream_url", "upstream_model");
    apply(
        root.get_mut("routing")
            .and_then(|routing| routing.get_mut("deployments")),
        "url",
        "model",
    );
    Ok(())
}

pub(super) fn expand(value: &mut Value) -> Result<()> {
    let root = value
        .as_object_mut()
        .ok_or_else(|| invalid("configuration must be a table"))?;
    let supplied = root.remove("providers");
    let shorthand = root
        .get("routes")
        .and_then(Value::as_array)
        .is_some_and(|routes| {
            routes
                .iter()
                .any(|r| r.get("models").is_some() || r.get("portal_models").is_some())
        });
    if supplied.is_none() && !shorthand {
        return Ok(());
    }
    let providers: Vec<Provider> = serde_json::from_value(supplied.unwrap_or_else(|| json!([])))?;
    if providers.len() > 4096 {
        return Err(invalid("too many providers"));
    }
    let mut named = HashMap::new();
    for provider in providers {
        if provider.name.is_empty()
            || provider.name.len() > 128
            || !provider
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return Err(invalid("invalid provider name"));
        }
        if provider.upstream_protocol.is_empty()
            || provider.api_key_env.as_ref().is_some_and(String::is_empty)
        {
            return Err(invalid(
                "provider protocol and credential reference must not be empty",
            ));
        }
        let endpoint = endpoint(&provider, "restai-validation-model")?;
        let url =
            reqwest::Url::parse(&endpoint).map_err(|_| invalid("invalid provider upstream_url"))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid(
                "provider URL must be absolute http(s), without credentials or fragment",
            ));
        }
        if named.insert(provider.name.clone(), provider).is_some() {
            return Err(invalid("duplicate provider name"));
        }
    }
    let mut routing: RoutingConfig =
        serde_json::from_value(root.remove("routing").unwrap_or_else(|| json!({})))?;
    let mut ids: HashSet<_> = routing.deployments.iter().map(|d| d.id.clone()).collect();
    let mut generated: HashMap<String, DeploymentConfig> = HashMap::new();
    let Some(routes) = root.get_mut("routes").and_then(Value::as_array_mut) else {
        root.insert("routing".into(), serde_json::to_value(routing)?);
        return Ok(());
    };
    for route in routes {
        let Some(route) = route.as_object_mut() else {
            return Err(invalid("route must be a table"));
        };
        if route.get("portal_models").and_then(Value::as_bool) == Some(true) {
            // Portal-managed entries declare only the client surface; upstream
            // channels arrive via the catalog push. A sentinel upstream keeps
            // the strict route schema valid pre-merge; the merge either fills
            // it from the catalog or drops the route (fail-closed).
            for field in [
                "models",
                "upstream_protocol",
                "upstream_url",
                "upstream_model",
                "api_key_env",
                "byok",
            ] {
                if route.contains_key(field) {
                    return Err(invalid(format!(
                        "portal_models entries cannot declare {field}; the portal catalog owns upstream channels"
                    )));
                }
            }
            let client = route
                .get("client_protocol")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("route requires client_protocol"))?
                .to_owned();
            if client == "gemini" {
                return Err(invalid(
                    "portal_models entries require JSON model selection; Gemini client URL routes must use explicit routing",
                ));
            }
            route.insert("upstream_protocol".into(), json!(client));
            route.insert(
                "upstream_url".into(),
                json!(super::catalog_protocols::pending(&client)),
            );
            route.insert("upstream_model".into(), json!("__portal_pending__"));
            continue;
        }
        let Some(models) = route.remove("models") else {
            continue;
        };
        if route.get("client_protocol").and_then(Value::as_str) == Some("gemini") {
            return Err(invalid(
                "routes.models shorthand requires JSON model selection; Gemini client URL routes must use explicit routing",
            ));
        }
        for field in [
            "upstream_protocol",
            "upstream_url",
            "upstream_model",
            "api_key_env",
        ] {
            if route.contains_key(field) {
                return Err(invalid(format!(
                    "routes.models cannot be mixed with {field}; configure it on the provider"
                )));
            }
        }
        let path = route
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("route requires path"))?
            .to_owned();
        let models: Vec<RouteModel> = serde_json::from_value(models)?;
        if models.is_empty() {
            return Err(invalid("routes.models must not be empty"));
        }
        let mut seen = HashSet::new();
        for (index, entry) in models.into_iter().enumerate() {
            let (reference, retry) = match entry {
                RouteModel::Name(model) => (model, None),
                RouteModel::Config(config) => (config.model, config.retry),
            };
            if reference.len() > 256 || !seen.insert(reference.clone()) {
                return Err(invalid("invalid/duplicate route model"));
            }
            let (name, model) = reference
                .split_once('/')
                .filter(|(_, m)| !m.is_empty())
                .ok_or_else(|| invalid("route models must use provider/model syntax"))?;
            let provider = named
                .get(name)
                .ok_or_else(|| invalid(format!("unknown provider {name}")))?;
            if !generated.contains_key(&reference) {
                let digest = ring::digest::digest(&ring::digest::SHA256, reference.as_bytes());
                let id = format!(
                    "simple.{}",
                    digest
                        .as_ref()
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                );
                if !ids.insert(id.clone()) {
                    return Err(invalid(
                        "generated deployment ID conflicts with explicit deployment",
                    ));
                }
                let url = endpoint(provider, model)?;
                let deployment: DeploymentConfig = serde_json::from_value(json!({
                    "id": id, "protocol": provider.upstream_protocol, "url": url,
                    "model": if provider.upstream_protocol == "gemini" { None } else { Some(model) },
                    "api_key_env": provider.api_key_env, "metering_model": reference,
                }))?;
                if routing.deployments.len() >= 4096 {
                    return Err(invalid("routing table capacity exceeded"));
                }
                routing.deployments.push(deployment.clone());
                generated.insert(reference.clone(), deployment);
            }
            let deployment = &generated[&reference];
            if index == 0 {
                route.insert("upstream_protocol".into(), json!(deployment.protocol));
                route.insert("upstream_url".into(), json!(deployment.url));
                if let Some(model) = &deployment.model {
                    route.insert("upstream_model".into(), json!(model));
                }
                if let Some(key) = &deployment.api_key_env {
                    route.insert("api_key_env".into(), json!(key));
                }
            }
            if routing.models.len() >= 65536 {
                return Err(invalid("routing table capacity exceeded"));
            }
            routing.models.push(ModelRoute {
                path: path.clone(),
                model: reference,
                deployments: vec![deployment.id.clone()],
                retry,
                strategy: "weighted".into(),
            });
        }
    }
    if let Some(federation) = root.get_mut("federation").and_then(Value::as_object_mut)
        && !generated.is_empty()
    {
        let providers = federation
            .entry("deployment_providers")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| invalid("federation deployment_providers must be a table"))?;
        for (reference, deployment) in generated {
            let (provider, _) = reference
                .split_once('/')
                .expect("validated model reference");
            providers.insert(deployment.id, json!(provider));
        }
    }
    root.insert("routing".into(), serde_json::to_value(routing)?);
    Ok(())
}

fn endpoint(provider: &Provider, model: &str) -> Result<String> {
    let template = &provider.upstream_url;
    if !template.contains("{model}") {
        if provider.upstream_protocol == "gemini" {
            return Err(invalid(
                "Gemini providers require {model} in the upstream_url path",
            ));
        }
        return Ok(template.clone());
    }
    let mut marker = "restai-model-placeholder".to_owned();
    while template.contains(&marker) {
        marker.push('x');
    }
    let url = reqwest::Url::parse(&template.replace("{model}", &marker))
        .map_err(|_| invalid("invalid provider upstream_url"))?;
    if template.matches("{model}").count() != 1 || !url.path().contains(&marker) {
        return Err(invalid("{model} must occur once in the upstream_url path"));
    }
    if matches!(model, "." | "..") {
        return Err(invalid("URL model must not be a dot path segment"));
    }
    let mut encoded = String::new();
    for byte in model.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    Ok(template.replace("{model}", &encoded))
}

#[cfg(all(test, feature = "protocol-openai"))]
#[path = "simplified_tests.rs"]
mod tests;
