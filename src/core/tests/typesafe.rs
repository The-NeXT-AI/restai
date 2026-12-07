use restai::{config::Config, plugin::Registry};
#[test]
fn typesafe_example_requires_only_its_own_feature() {
    let config = Config::load(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/typesafe.toml"
    ))
    .unwrap();
    let registry = Registry::builtins();
    assert_eq!(
        registry.adapter("typesafe-systemone").is_ok(),
        cfg!(feature = "protocol-typesafe")
    );
    assert_eq!(
        config.validate(&registry).is_ok(),
        cfg!(feature = "protocol-typesafe")
    );
    #[cfg(feature = "protocol-typesafe")]
    for case in [
        "missing-model",
        "stream-override",
        "filters",
        "chat-conversion",
    ] {
        let mut c = config.clone();
        match case {
            "missing-model" => c.routes[0].upstream_model = None,
            "stream-override" => c.routes[0].stream = Some(true),
            "filters" => c.routes[0].filters.push("missing-filter".into()),
            "chat-conversion" => c.routes[0].upstream_protocol = "openai".into(),
            _ => unreachable!(),
        }
        assert!(c.validate(&registry).is_err(), "{case}");
    }
}

#[cfg(feature = "protocol-typesafe")]
#[test]
fn cli_check_does_not_require_provider_credentials() {
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_restai"))
        .args([
            "--config",
            concat!(env!("CARGO_MANIFEST_DIR"), "/examples/typesafe.toml"),
            "--check",
        ])
        .env_remove("TYPESAFE_API_KEY")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(feature = "protocol-typesafe")]
#[test]
fn typesafe_byok_config_and_cli_check_need_no_supplier_secret() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/typesafe-byok.toml");
    let config = Config::load(path).unwrap();
    config.validate(&Registry::builtins()).unwrap();
    assert_eq!(
        config.byok.as_ref().unwrap().header,
        "x-restai-upstream-key"
    );
    assert!(config.byok.as_ref().unwrap().prices.is_empty());
    assert!(config.routes[0].api_key_env.is_none());
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_restai"))
        .args(["--config", path, "--check"])
        .env_remove("TYPESAFE_API_KEY")
        .env_remove("RESTAI_GATEWAY_KEY")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(feature = "protocol-typesafe")]
#[test]
fn typesafe_byok_preserves_existing_configuration_guards() {
    use std::sync::Arc;
    let base = Config::load(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/typesafe-byok.toml"
    ))
    .unwrap();
    let registry = Registry::builtins();
    for case in [
        "static-key",
        "auth-conflict",
        "plaintext",
        "observation-off",
        "usage-off",
        "model-fallback",
    ] {
        let mut c = base.clone();
        match case {
            "static-key" => c.routes[0].api_key_env = Some("must-not-resolve".into()),
            "auth-conflict" => {
                Arc::make_mut(c.byok.as_mut().unwrap()).header = "authorization".into()
            }
            "plaintext" => c.routes[0].upstream_url = "http://api.typesafe.ai/v1/systemone".into(),
            "observation-off" => c.observability.enabled = false,
            "usage-off" => c.observability.usage = false,
            "model-fallback" => c.routing.models.push(restai::routing::ModelRoute {
                path: "/v1/systemone".into(),
                model: "alias".into(),
                deployments: vec!["absent".into()],
                retry: None,
                strategy: "priority".into(),
            }),
            _ => unreachable!(),
        }
        assert!(c.validate(&registry).is_err(), "{case}");
    }
    let mut c = base;
    Arc::make_mut(c.byok.as_mut().unwrap())
        .prices
        .push(restai::config::ByokPrice {
            protocol: "typesafe-systemone".into(),
            origin: None,
            model: "jev-latest".into(),
            pricing: restai::billing::Pricing {
                currency: "USD".into(),
                input_per_million: Some("2".into()),
                output_per_million: Some("3".into()),
                cached_input_per_million: None,
                cache_creation_per_million: None,
                cache_writes: None,
                context_tiers: None,
                media_tiers: None,
                max_units: None,
                minimum_units: None,
            },
        });
    c.validate(&registry).unwrap();
    #[cfg(feature = "protocol-openai")]
    {
        c.routes[0].client_protocol = "openai-images".into();
        c.routes[0].upstream_protocol = "openai-images".into();
        c.validate(&registry)
            .expect("audited native media now supports explicit BYOK independently of Jev");
        c.routes[0].upstream_protocol = "typesafe-systemone".into();
        assert!(
            c.validate(&registry).is_err(),
            "different operations must not inherit Jev BYOK"
        );
    }
}
