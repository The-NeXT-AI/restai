use restai::{config::Config, plugin::Registry};

const EXAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/clairic.toml");

#[test]
fn example_matches_the_feature_configuration() {
    let registry = Registry::builtins();
    let c = Config::load(EXAMPLE).unwrap();
    assert_eq!(
        registry.adapter("cloudflare-clairic").is_ok(),
        cfg!(feature = "protocol-cloudflare")
    );
    assert_eq!(
        c.validate(&registry).is_ok(),
        cfg!(feature = "protocol-cloudflare")
    );
}

#[cfg(feature = "protocol-cloudflare")]
#[test]
fn rejects_unsupported_model_and_stream_override() {
    let registry = Registry::builtins();
    let mut c = Config::load(EXAMPLE).unwrap();
    c.routes[0].upstream_model = None;
    assert!(c.validate(&registry).is_err());
    c.routes[0].upstream_model = Some("clairic-27b".into());
    assert!(c.validate(&registry).is_err());
    c.routes[0].upstream_model = Some("@cf/cloudflare/clairic".into());
    c.validate(&registry).unwrap();
    c.routes[0].upstream_model = Some("clairic-flash".into());
    assert!(c.validate(&registry).is_err());
    c.routes[0].upstream_url.push_str("-flash");
    c.validate(&registry).unwrap();
    c.routes[0].upstream_model = Some("@cf/cloudflare/clairic-flash".into());
    c.validate(&registry).unwrap();
    c.routes[0].stream = Some(true);
    assert!(c.validate(&registry).is_err());
}

#[cfg(all(feature = "protocol-cloudflare", feature = "protocol-typesafe"))]
#[test]
fn does_not_convert_to_or_from_jev() {
    let registry = Registry::builtins();
    let mut c = Config::load(EXAMPLE).unwrap();
    c.routes[0].upstream_protocol = "typesafe-systemone".into();
    assert!(c.validate(&registry).is_err());
    c.routes[0].client_protocol = "typesafe-systemone".into();
    c.routes[0].upstream_protocol = "cloudflare-clairic".into();
    assert!(c.validate(&registry).is_err());
}

#[cfg(feature = "protocol-cloudflare")]
#[test]
fn cli_check_needs_no_cloudflare_token() {
    let check = std::process::Command::new(env!("CARGO_BIN_EXE_restai"))
        .args(["--config", EXAMPLE, "--check"])
        .env_remove("CLOUDFLARE_API_TOKEN")
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[cfg(feature = "protocol-cloudflare")]
#[test]
fn configured_supplier_prices_require_usage_and_zero_output_rate() {
    let registry = Registry::builtins();
    let mut c = Config::load(EXAMPLE).unwrap();
    c.observability.enabled = true;
    c.observability.usage = true;
    c.observability.operation_prices.push(restai::telemetry::OperationPrice {
        protocol: "cloudflare-clairic".into(),
        origin: "https://api.cloudflare.com".into(),
        model: "clairic".into(),
        pricing: serde_json::from_value(serde_json::json!({"currency":"USD","input_per_million":"0.24","output_per_million":"0"})).unwrap(),
    });
    c.validate(&registry).unwrap();
    c.observability.operation_prices[0]
        .pricing
        .output_per_million = Some("1".into());
    assert!(c.validate(&registry).is_err());
    c.observability.operation_prices[0]
        .pricing
        .output_per_million = Some("0".into());
    c.observability.usage = false;
    assert!(c.validate(&registry).is_err());
}
