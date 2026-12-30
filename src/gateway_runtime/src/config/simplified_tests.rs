use crate::{config::Config, plugin::Registry};

const SIMPLE: &str = r#"
[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
models = ["provider/modela", "provider/org/modelb"]

[[providers]]
name = "provider"
upstream_protocol = "openai"
upstream_url = "https://provider.example/v1/chat/completions"
api_key_env = "PROVIDER_KEY"
"#;

fn parse(text: &str) -> Config {
    toml::from_str(text).unwrap()
}

const GROUP: &str = r#"
[federation]
node_id = "center"
[[federation.peers]]
id = "provider"
url = "https://edge.example"
import = true
import_model_prefix = "org/"
import_model_alias_prefix = "lab/"
dial_token_env = "DIAL"

[[routing.deployments]]
id = "remote"
provider = "peer:provider"
model = "org/qwen"
[[routing.deployments]]
id = "local"
provider = "provider"
model = "org/qwen"
[[routing.models]]
path = "/v1/chat/completions"
model = "qwen"
deployments = ["remote", "local"]
strategy = "priority"
"#;

#[test]
fn provider_references_preserve_shorthand_and_distinguish_peer_credentials() {
    let config = format!(
        "{SIMPLE}{GROUP}
[upstream_api_key_env]
'https://provider.example/v1/chat/completions#org/qwen' = 'OVERRIDE'
'peer:provider#org/qwen' = 'IGNORED'"
    );
    let c = parse(&config);
    c.validate(&Registry::builtins()).unwrap();
    let sdk = crate::GatewayConfig::from_toml(&config).unwrap();
    let [remote, local, first, second] = sdk.routing.deployments.as_slice() else {
        panic!()
    };
    let original = parse(SIMPLE);
    assert_eq!(first.id, original.routing.deployments[0].id);
    assert_eq!(
        first.id,
        "simple.03103355618927030a2a9ddb996433395d4076a1135559070c93d9e1fd04b112"
    );
    assert_eq!(second.id, original.routing.deployments[1].id);
    assert_eq!(first.api_key_env.as_deref(), Some("PROVIDER_KEY"));
    assert_eq!(remote.peer_id(), Some("provider"));
    assert_eq!(remote.api_key_env, None);
    assert_eq!(remote.model.as_deref(), Some("org/qwen"));
    assert_eq!(remote.metering_model.as_deref(), Some("lab/org/qwen"));
    assert_eq!(local.api_key_env.as_deref(), Some("OVERRIDE"));
    assert_eq!(local.metering_model.as_deref(), Some("provider/org/qwen"));
    let mappings = &c.federation.unwrap().deployment_providers;
    assert_eq!(mappings["local"], "provider");
    assert_eq!(mappings[&first.id], "provider");
    assert!(!mappings.contains_key("remote"));
}

#[test]
fn mixed_groups_reject_invalid_sources_and_unsupported_policies() {
    let valid = format!("{SIMPLE}{GROUP}");
    let rejects = |s: String| {
        if let Ok(c) = toml::from_str::<Config>(&s) {
            assert!(c.validate(&Registry::builtins()).is_err(), "accepted {s}");
        }
    };
    for (old, new) in [
        ("peer:provider", "peer:unknown"),
        ("import = true", "import = false"),
        ("org/qwen", "excluded/qwen"),
        ("provider = \"provider\"", "provider = 'unknown'"),
        ("id = \"local\"", "id = 'remote'"),
        ("model = \"qwen\"", "model = 'lab/qwen'"),
        ("model = \"qwen\"", "model = 'provider/modela'"),
        ("model = \"qwen\"", "model = '*'"),
        ("priority", "custom"),
        ("strategy = \"priority\"", "retry = { enabled = true }"),
        ("/v1/chat/completions", "/other"),
        ("models = [", "routing_only = true\nmodels = ["),
        (
            "models = [\"provider/modela\", \"provider/org/modelb\"]",
            "upstream_protocol = 'openai'\nupstream_url = 'https://fixed.example'\nupstream_model = 'qwen'",
        ),
        (
            "import = true",
            "import = true\nshare = true\nshare_models = ['qwen']\naccept_token_env = 'ACCEPT'",
        ),
        (
            "provider = \"peer:provider\"",
            "url = 'peer:provider'\nprotocol = 'openai'",
        ),
    ] {
        assert!(valid.contains(old));
        rejects(valid.replace(old, new));
    }
    for field in [
        "url = 'https://other.example'",
        "protocol = 'openai'",
        "api_key_env = 'OTHER'",
        "byok = false",
        "metering_model = 'other'",
    ] {
        rejects(valid.replace("id = \"remote\"", &format!("id = 'remote'\n{field}")));
    }
    rejects(String::from(
        "[[routes]]\npath='/v1/chat/completions'\nclient_protocol='openai'\nrouting_only=true",
    ));
}

#[test]
fn upstream_key_overrides_are_scoped_to_the_exact_wire_model_and_endpoint() {
    let config = parse(&format!(
        "{SIMPLE}\n[upstream_api_key_env]\n'http://other.example/v1/chat/completions#modela' = 'OTHER'\n'https://provider.example/v1/chat/completions#modela' = 'OVERRIDE'"
    ));
    assert_eq!(config.routes[0].api_key_env.as_deref(), Some("OVERRIDE"));
    assert_eq!(
        config.routing.deployments[0].api_key_env.as_deref(),
        Some("OVERRIDE")
    );
    assert_eq!(
        config.routing.deployments[1].api_key_env.as_deref(),
        Some("PROVIDER_KEY")
    );
}

#[test]
fn shorthand_expands_to_existing_routing_and_preserves_nested_model_names() {
    let c = parse(SIMPLE);
    c.validate(&Registry::builtins()).unwrap();
    assert_eq!(c.routes.len(), 1);
    assert_eq!(c.routes[0].api_key_env.as_deref(), Some("PROVIDER_KEY"));
    assert_eq!(c.routing.deployments.len(), 2);
    assert_eq!(
        c.routing.deployments[1].model.as_deref(),
        Some("org/modelb")
    );
    assert_eq!(c.routing.models[1].model, "provider/org/modelb");
    assert_eq!(
        c.routing.deployments[1].metering_model.as_deref(),
        Some("provider/org/modelb")
    );
    let sdk = crate::GatewayConfig::from_toml(SIMPLE).unwrap();
    assert_eq!(sdk.routing.deployments.len(), 2);
    assert_eq!(
        c.routing.models[1].deployments[0],
        c.routing.deployments[1].id
    );
    assert!(
        c.routing
            .deployments
            .iter()
            .all(|d| d.api_key_env.as_deref() == Some("PROVIDER_KEY"))
    );
}

#[test]
fn deployment_ids_are_reused_across_routes_and_stable_across_order_changes() {
    let text = format!(
        "{SIMPLE}\n[[routes]]\npath='/other'\nclient_protocol='openai'\nmodels=['provider/modela']\n"
    );
    let c = parse(&text);
    assert_eq!(c.routing.deployments.len(), 2);
    assert_eq!(
        c.routing.models[0].deployments,
        c.routing.models[2].deployments
    );
    let reordered = parse(&SIMPLE.replace(
        r#"["provider/modela", "provider/org/modelb"]"#,
        r#"["provider/org/modelb", "provider/modela"]"#,
    ));
    assert_eq!(
        c.routing.deployments[0].id,
        reordered.routing.deployments[1].id
    );
    c.validate(&Registry::builtins()).unwrap();
}

#[test]
fn invalid_shorthand_fails_closed() {
    for (text, expected) in [
        (
            SIMPLE.replace("provider/modela", "missing/modela"),
            "unknown provider",
        ),
        (
            SIMPLE.replace("provider/modela", "modela"),
            "provider/model",
        ),
        (
            SIMPLE.replace("provider/modela", "provider/"),
            "provider/model",
        ),
        (
            SIMPLE.replace("provider/org/modelb", "provider/modela"),
            "duplicate route model",
        ),
        (
            SIMPLE.replace(r#"["provider/modela", "provider/org/modelb"]"#, "[]"),
            "must not be empty",
        ),
        (
            SIMPLE.replace(r#"name = "provider""#, r#"name = "bad/name""#),
            "invalid provider name",
        ),
        (
            format!(
                "{SIMPLE}\n[[providers]]\nname='provider'\nupstream_protocol='openai'\nupstream_url='https://other.example/chat'"
            ),
            "duplicate provider",
        ),
        (
            SIMPLE.replace(
                "models =",
                "upstream_url='https://conflict.example'\nmodels =",
            ),
            "cannot be mixed",
        ),
        (format!("{SIMPLE}\nunknown = true"), "unknown field"),
        (
            SIMPLE.replace("client_protocol =", "unknown=true\nclient_protocol ="),
            "unknown field",
        ),
    ] {
        let error = toml::from_str::<Config>(&text).unwrap_err().to_string();
        assert!(error.contains(expected), "expected {expected}: {error}");
    }
}

#[test]
fn explicit_deployments_and_model_aliases_can_coexist_with_shorthand() {
    let c = parse(&format!(
        "{SIMPLE}\n[[routing.deployments]]\nid='manual'\nprotocol='openai'\nurl='https://manual.example/chat'\nmodel='manual'\n[[routing.models]]\npath='/v1/chat/completions'\nmodel='manual-alias'\ndeployments=['manual']\n"
    ));
    assert_eq!(c.routing.deployments.len(), 3);
    assert_eq!(c.routing.models.len(), 3);
    c.validate(&Registry::builtins()).unwrap();
}

#[test]
fn aliases_cannot_overlap_between_explicit_and_shorthand_rules() {
    let c = parse(&format!(
        "{SIMPLE}\n[[routing.models]]\npath='/v1/chat/completions'\nmodel='provider/modela'\ndeployments=['{}']\n",
        parse(SIMPLE).routing.deployments[0].id
    ));
    assert!(
        c.validate(&Registry::builtins())
            .unwrap_err()
            .to_string()
            .contains("duplicate model route")
    );
}

#[test]
fn model_catalog_path_is_reserved_for_routes_and_metrics() {
    let mut c = parse(SIMPLE);
    c.routes[0].path = "/v1/models".into();
    c.routing.models.clear();
    assert!(c.validate(&Registry::builtins()).is_err());
    let mut c = parse(SIMPLE);
    c.observability.enabled = true;
    c.observability.metrics_path = Some("/v1/models".into());
    c.observability.metrics_key_env = Some("METRICS_KEY".into());
    assert!(c.validate(&Registry::builtins()).is_err());
}

#[cfg(feature = "protocol-gemini")]
#[test]
fn gemini_model_url_templates_are_expanded_without_json_model_override() {
    let text = SIMPLE
        .replace(
            r#"upstream_protocol = "openai""#,
            r#"upstream_protocol = "gemini""#,
        )
        .replace(
            "https://provider.example/v1/chat/completions",
            "https://provider.example/v1beta/models/{model}:generateContent",
        );
    let c = parse(&text);
    assert_eq!(
        c.routing.deployments[0].url,
        "https://provider.example/v1beta/models/modela:generateContent"
    );
    assert!(c.routing.deployments[0].model.is_none());
    c.validate(&Registry::builtins()).unwrap();
    assert!(toml::from_str::<Config>(&text.replace("{model}", "fixed")).is_err());
    assert!(
        toml::from_str::<Config>(&text.replace(
            "https://provider.example/v1beta/models/{model}",
            "https://{model}.example/v1beta/models/fixed"
        ))
        .is_err()
    );
    let escaped = parse(&text.replace("provider/modela", "provider/a?b#c"));
    let url = reqwest::Url::parse(&escaped.routing.deployments[0].url).unwrap();
    assert_eq!(url.host_str(), Some("provider.example"));
    assert!(url.query().is_none() && url.fragment().is_none());
}

#[test]
fn provider_urls_and_ambiguous_url_selected_client_models_fail_before_startup() {
    for url in [
        "not-a-url",
        "file:///local/file",
        "https://key@example.com/chat",
        "https://provider.example/chat#fragment",
        "https://{model}.example/restai-model-placeholder",
    ] {
        assert!(
            toml::from_str::<Config>(
                &SIMPLE.replace("https://provider.example/v1/chat/completions", url)
            )
            .is_err(),
            "{url}"
        );
    }
    let template = SIMPLE.replace(
        "https://provider.example/v1/chat/completions",
        "https://provider.example/models/{model}",
    );
    assert!(toml::from_str::<Config>(&template.replace("provider/modela", "provider/..")).is_err());
    assert!(
        toml::from_str::<Config>(&SIMPLE.replace(
            "client_protocol = \"openai\"",
            "client_protocol = \"gemini\""
        ))
        .is_err()
    );
}
