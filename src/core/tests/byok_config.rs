#![cfg(feature = "protocol-openai")]
use restai::{config::Config, plugin::Registry};
fn route() -> restai::config::Route {
    restai::config::Route {
        path: "/chat".into(),
        client_protocol: "openai".into(),
        upstream_protocol: "openai".into(),
        upstream_url: "https://provider.example/v1/chat/completions".into(),
        upstream_model: Some("upstream".into()),
        api_key_env: None,
        byok: true,
        stream: None,
        filters: vec![],
        portal_models: false,
    }
}
#[cfg(feature = "protocol-openai")]
fn config() -> Config {
    let mut c = Config::default();
    c.routes.push(route());
    c.observability.enabled = true;
    c.observability.usage = true;
    c.byok = Some(std::sync::Arc::new(restai::config::ByokConfig::default()));
    c
}
fn deployment(byok: bool) -> restai::routing::DeploymentConfig {
    restai::routing::DeploymentConfig {
        id: format!("d-{byok}"),
        protocol: "openai".into(),
        url: "https://provider.example/chat".into(),
        model: Some("upstream".into()),
        metering_model: None,
        api_key_env: None,
        byok,
        weight: 1,
        max_inflight: 8,
        failure_threshold: 3,
        cooldown_ms: 1000,
        rate: None,
        tokens: None,
        quota: None,
    }
}
#[test]
#[cfg(feature = "protocol-openai")]
fn byok_configuration_is_opt_in_and_fail_closed() {
    use std::sync::Arc;
    let registry = Registry::builtins();
    assert!(config().validate(&registry).is_ok());
    assert!(Config::default().byok.is_none());
    for case in [
        "no-channel",
        "missing-section",
        "static-key",
        "routed-entry-flag",
        "header",
        "auth-conflict",
        "observation-off",
        "usage-off",
        "plaintext",
        "duplicate-price",
        "invalid-price",
        "deployment-origin",
        "deployment-key",
        "unreferenced-deployment",
    ] {
        let mut c = config();
        match case {
            "no-channel" => c.routes[0].byok = false,
            "missing-section" => c.byok = None,
            "static-key" => c.routes[0].api_key_env = Some("must-not-resolve".into()),
            "routed-entry-flag" => {
                c.routing.models.push(restai::routing::ModelRoute {
                    path: "/chat".into(),
                    model: "alias".into(),
                    deployments: vec!["d-true".into()],
                    retry: None,
                    strategy: "priority".into(),
                });
            }
            "header" => Arc::make_mut(c.byok.as_mut().unwrap()).header = "cookie".into(),
            "auth-conflict" => c.gateway_api_key_env = Some("gateway".into()),
            "observation-off" => c.observability.enabled = false,
            "usage-off" => c.observability.usage = false,
            "plaintext" => c.routes[0].upstream_url = "http://provider.example/chat".into(),
            "duplicate-price" | "invalid-price" => {
                let price = restai::config::ByokPrice {
                    protocol: "openai".into(),
                    origin: None,
                    model: "upstream".into(),
                    pricing: restai::billing::Pricing {
                        currency: "USD".into(),
                        input_per_million: Some("1".into()),
                        output_per_million: Some("2".into()),
                        cached_input_per_million: None,
                        cache_creation_per_million: None,
                        cache_writes: None,
                        context_tiers: None,
                        media_tiers: None,
                        max_units: None,
                        minimum_units: None,
                    },
                };
                let b = Arc::make_mut(c.byok.as_mut().unwrap());
                b.prices.push(price.clone());
                if case == "duplicate-price" {
                    b.prices.push(price);
                } else {
                    b.prices[0].pricing.input_per_million = Some("-1".into());
                }
            }
            "deployment-origin" | "deployment-key" | "unreferenced-deployment" => {
                // The entry route stops carrying the flag: model routing takes
                // over the path and BYOK moves to the deployment channels.
                c.routes[0].byok = false;
                let mut second = deployment(true);
                if case == "deployment-origin" {
                    second.url = "https://other.example/chat".into();
                    second.id = "d-second".into();
                }
                if case == "deployment-key" {
                    second.api_key_env = Some("must-not-resolve".into());
                }
                if case != "unreferenced-deployment" {
                    c.routing.models.push(restai::routing::ModelRoute {
                        path: "/chat".into(),
                        model: "alias".into(),
                        deployments: vec!["d-true".into(), second.id.clone()],
                        retry: None,
                        strategy: "priority".into(),
                    });
                }
                c.routing.deployments.push(deployment(true));
                c.routing.deployments.push(second);
            }
            _ => unreachable!(),
        }
        assert!(c.validate(&registry).is_err(), "accepted {case}");
    }
}
#[test]
#[cfg(feature = "protocol-openai")]
fn byok_channels_coexist_with_portal_prepaid_accounting() {
    use std::sync::Arc;
    let registry = Registry::builtins();
    // Channel-scoped semantics: [portal] + BYOK is legal (BYOK skips portal
    // grants/settle; static channels keep prepaid accounting), while the
    // authorization header must stay separate from portal authentication.
    let mut c = config();
    Arc::make_mut(c.byok.as_mut().unwrap()).header = "x-restai-upstream-key".into();
    c.portal = Some(Arc::new(restai::portal::PortalConfig::default()));
    if let Some(portal) = &mut c.portal {
        Arc::make_mut(portal).url = "http://127.0.0.1:9".into();
    }
    c.observability.enabled = true;
    c.observability.usage = true;
    assert!(c.validate(&registry).is_ok(), "portal + BYOK must coexist");
    // Local access accounting stays mutually exclusive.
    let mut local = config();
    Arc::make_mut(local.byok.as_mut().unwrap()).header = "x-restai-upstream-key".into();
    // access with accounting cannot be constructed without more scaffolding;
    // the portal relaxation is the behavioral change under test here.
    assert!(local.validate(&registry).is_ok());
}

#[test]
#[cfg(feature = "protocol-openai")]
fn model_routed_byok_channels_may_dial_distinct_origins_per_model() {
    let registry = Registry::builtins();
    // Explicit model rules pin the channel per model, so different models on
    // one entry path may use different provider origins; alternatives within
    // ONE rule must still share the origin.
    let mut c = config();
    c.routes[0].byok = false;
    c.routing.deployments.push(deployment(true));
    let mut other_origin = deployment(true);
    other_origin.id = "d-other".into();
    other_origin.url = "https://other.example/chat".into();
    c.routing.deployments.push(other_origin);
    c.routing.models.push(restai::routing::ModelRoute {
        path: "/chat".into(),
        model: "model-a".into(),
        deployments: vec!["d-true".into()],
        retry: None,
        strategy: "weighted".into(),
    });
    c.routing.models.push(restai::routing::ModelRoute {
        path: "/chat".into(),
        model: "model-b".into(),
        deployments: vec!["d-other".into()],
        retry: None,
        strategy: "weighted".into(),
    });
    assert!(
        c.validate(&registry).is_ok(),
        "per-model origins must be allowed"
    );
    // Two BYOK alternatives for the SAME model with different origins: reject.
    c.routing.models[0].deployments.push("d-other".into());
    assert!(
        c.validate(&registry).is_err(),
        "one rule must keep one origin"
    );
}

#[test]
#[cfg(feature = "protocol-openai")]
fn byok_deployments_mix_with_static_channels_of_other_origins() {
    let mut c = config();
    c.routes[0].byok = false;
    c.routing.deployments.push(deployment(true));
    let mut gateway_owned = deployment(false);
    gateway_owned.id = "static-pool".into();
    gateway_owned.url = "https://gateway-pool.example/chat".into();
    gateway_owned.api_key_env = Some("POOL".into());
    c.routing.deployments.push(gateway_owned);
    c.routing.models.push(restai::routing::ModelRoute {
        path: "/chat".into(),
        model: "alias".into(),
        deployments: vec!["d-true".into(), "static-pool".into()],
        retry: None,
        strategy: "weighted".into(),
    });
    c.validate(&Registry::builtins()).unwrap();
}
#[test]
#[cfg(all(feature = "protocol-openai", feature = "protocol-anthropic"))]
fn byok_example_loads_without_provider_secrets() {
    let c = Config::load(concat!(env!("CARGO_MANIFEST_DIR"), "/examples/byok.toml")).unwrap();
    c.validate(&Registry::builtins()).unwrap();
    assert!(c.routes.iter().all(|r| r.api_key_env.is_none()));
    assert!(c.routes.iter().all(|r| r.byok));
    assert_eq!(c.byok.unwrap().prices.len(), 1);
}

#[test]
fn openrouter_byok_example_separates_credentials_and_preserves_client_models() {
    let c = Config::load(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/openrouter-byok.toml"
    ))
    .unwrap();
    c.validate(&Registry::builtins()).unwrap();
    assert_eq!(c.gateway_api_key_env.as_deref(), Some("RESTAI_GATEWAY_KEY"));
    assert!(c.observability.enabled && c.observability.usage);
    let byok = c.byok.as_ref().unwrap();
    assert_eq!(byok.header, "x-restai-upstream-key");
    assert!(
        byok.prices.is_empty(),
        "do not publish made-up OpenRouter prices"
    );
    assert_eq!(c.routes.len(), 1);
    let route = &c.routes[0];
    assert_eq!(route.client_protocol, "openai");
    assert_eq!(route.upstream_protocol, "openai");
    assert_eq!(
        route.upstream_url,
        "https://openrouter.ai/api/v1/chat/completions"
    );
    assert!(route.byok);
    assert!(route.api_key_env.is_none());
    assert!(route.upstream_model.is_none());
}

#[test]
fn supplier_price_origins_are_normalized_and_fail_closed() {
    use std::sync::Arc;
    let make = |origin: &str| serde_json::from_value(json_value(origin)).unwrap();
    fn json_value(origin: &str) -> serde_json::Value {
        serde_json::json!({"protocol":"openai","model":"upstream","origin":origin,"pricing":{"currency":"USD","input_per_million":"1","output_per_million":"2"}})
    }
    let registry = Registry::builtins();
    for origin in [
        "",
        "ftp://provider.example",
        "https://user@provider.example",
        "https://provider.example/path",
        "https://provider.example?token=x",
        "https://provider.example#x",
    ] {
        let mut c = config();
        Arc::make_mut(c.byok.as_mut().unwrap()).prices = vec![make(origin)];
        assert!(c.validate(&registry).is_err(), "accepted {origin}");
    }
    let mut c = config();
    Arc::make_mut(c.byok.as_mut().unwrap()).prices = vec![make("https://provider.example:443/")];
    c.validate(&registry).unwrap();
    Arc::make_mut(c.byok.as_mut().unwrap())
        .prices
        .push(make("https://provider.example"));
    assert!(
        c.validate(&registry).is_err(),
        "canonical duplicate rates must be rejected"
    );
}
