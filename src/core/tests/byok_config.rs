#![cfg(feature = "protocol-openai")]
use restai::{config::Config, plugin::Registry};
#[cfg(feature = "protocol-openai")]
fn config() -> Config {
    let mut c = Config::default();
    c.routes.push(restai::config::Route {
        path: "/chat".into(),
        client_protocol: "openai".into(),
        upstream_protocol: "openai".into(),
        upstream_url: "https://provider.example/v1/chat/completions".into(),
        upstream_model: Some("upstream".into()),
        api_key_env: None,
        stream: None,
        filters: vec![],
    });
    c.observability.enabled = true;
    c.observability.usage = true;
    c.byok = Some(std::sync::Arc::new(restai::config::ByokConfig {
        routes: vec!["/chat".into()],
        ..Default::default()
    }));
    c
}
#[test]
#[cfg(feature = "protocol-openai")]
fn byok_configuration_is_opt_in_and_fail_closed() {
    use std::sync::Arc;
    let registry = Registry::builtins();
    assert!(config().validate(&registry).is_ok());
    assert!(Config::default().byok.is_none());
    for case in [
        "unknown-route",
        "duplicate-route",
        "static-key",
        "header",
        "auth-conflict",
        "observation-off",
        "usage-off",
        "plaintext",
        "duplicate-price",
        "invalid-price",
        "deployment-origin",
        "deployment-key",
    ] {
        let mut c = config();
        match case {
            "unknown-route" => Arc::make_mut(c.byok.as_mut().unwrap()).routes[0] = "/absent".into(),
            "duplicate-route" => Arc::make_mut(c.byok.as_mut().unwrap())
                .routes
                .push("/chat".into()),
            "static-key" => c.routes[0].api_key_env = Some("must-not-resolve".into()),
            "header" => Arc::make_mut(c.byok.as_mut().unwrap()).header = "cookie".into(),
            "auth-conflict" => c.gateway_api_key_env = Some("gateway".into()),
            "observation-off" => c.observability.enabled = false,
            "usage-off" => c.observability.usage = false,
            "plaintext" => c.routes[0].upstream_url = "http://provider.example/chat".into(),
            "duplicate-price" | "invalid-price" => {
                let price = restai::config::ByokPrice {
                    protocol: "openai".into(),
                    model: "upstream".into(),
                    pricing: restai::billing::Pricing {
                        currency: "USD".into(),
                        input_per_million: "1".into(),
                        output_per_million: "2".into(),
                        cached_input_per_million: None,
                        cache_creation_per_million: None,
                    },
                };
                let b = Arc::make_mut(c.byok.as_mut().unwrap());
                b.prices.push(price.clone());
                if case == "duplicate-price" {
                    b.prices.push(price);
                } else {
                    b.prices[0].pricing.input_per_million = "-1".into();
                }
            }
            _ => {
                c.routing
                    .deployments
                    .push(restai::routing::DeploymentConfig {
                        id: "d".into(),
                        protocol: "openai".into(),
                        url: if case == "deployment-origin" {
                            "https://other.example/chat"
                        } else {
                            "https://provider.example/chat"
                        }
                        .into(),
                        model: Some("upstream".into()),
                        metering_model: None,
                        api_key_env: (case == "deployment-key").then(|| "must-not-resolve".into()),
                        weight: 1,
                        max_inflight: 8,
                        failure_threshold: 3,
                        cooldown_ms: 1000,
                        rate: None,
                        tokens: None,
                        quota: None,
                    });
                c.routing.models.push(restai::routing::ModelRoute {
                    path: "/chat".into(),
                    model: "alias".into(),
                    deployments: vec!["d".into()],
                    strategy: "priority".into(),
                });
            }
        }
        assert!(c.validate(&registry).is_err(), "accepted {case}");
    }
}
#[test]
#[cfg(all(feature = "protocol-openai", feature = "protocol-anthropic"))]
fn byok_example_loads_without_provider_secrets() {
    let c = Config::load(concat!(env!("CARGO_MANIFEST_DIR"), "/examples/byok.toml")).unwrap();
    c.validate(&Registry::builtins()).unwrap();
    assert!(c.routes.iter().all(|r| r.api_key_env.is_none()));
    assert_eq!(c.byok.unwrap().prices.len(), 1);
}
