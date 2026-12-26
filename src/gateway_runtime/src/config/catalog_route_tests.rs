use super::*;

fn config() -> Config {
    toml::from_str(
        r#"
        [portal]
        url = "http://127.0.0.1:9"
        [[routes]]
        path = "/v1/chat/completions"
        client_protocol = "openai"
        portal_models = true
    "#,
    )
    .unwrap()
}
fn source() -> Catalog {
    serde_json::from_value(serde_json::json!({
        "version": "routes0001",
        "providers": [{"code":"lab", "protocol":"openai", "base_url":"https://lab.example/v1/chat/completions", "api_key":null, "byok":false}],
        "models": [
            {"id":"lab/a", "provider":"lab", "upstream_model":"a", "routing":{
                "strategy":"priority", "sticky":false, "migrate_on":[], "upstreams":[
                    {"model":"lab/b", "weight":7, "max_inflight":32, "failure_threshold":5, "cooldown_ms":2000},
                    {"model":"lab/a", "weight":1}
                ]}},
            {"id":"lab/b", "provider":"lab", "upstream_model":"b"}
        ]
    })).unwrap()
}

fn routing(s: &mut Catalog) -> &mut CatalogRouting {
    s.models
        .iter_mut()
        .find_map(|m| m.routing.as_mut())
        .unwrap()
}

#[test]
fn federation_uses_each_portal_channel_provider_even_when_the_anchor_differs() {
    let mut source = source();
    let mut backup = source.providers[0].clone();
    backup.code = "backup".into();
    source.providers.push(backup);
    source.models[1].id = "backup/b".into();
    source.models[1].provider = "backup".into();
    routing(&mut source).upstreams[0].model = "backup/b".into();
    let mut config = config();
    config.federation = Some(std::sync::Arc::new(
        toml::from_str("node_id = 'owner'").unwrap(),
    ));
    config.apply_portal_catalog(&source).unwrap();
    let rule = config
        .routing
        .models
        .iter()
        .find(|r| r.model == "lab/a")
        .unwrap();
    let mapping = &config.federation.unwrap().deployment_providers;
    assert_eq!(mapping[&rule.deployments[0]], "backup");
    assert_eq!(mapping[&rule.deployments[1]], "lab");
}

#[test]
fn portal_routes_keep_order_overrides_and_anchor_billing_without_changing_defaults() {
    let mut c = config();
    c.apply_portal_catalog(&source()).unwrap();
    c.validate(&crate::plugin::Registry::builtins()).unwrap();
    let rule = c
        .routing
        .models
        .iter()
        .find(|r| r.model == "lab/a")
        .unwrap();
    assert_eq!(rule.strategy, "priority");
    let d = c
        .routing
        .deployments
        .iter()
        .find(|d| d.id == rule.deployments[0])
        .unwrap();
    assert_eq!(d.model.as_deref(), Some("b"));
    assert_eq!(d.metering_model.as_deref(), Some("lab/a"));
    assert_eq!(
        (d.weight, d.max_inflight, d.failure_threshold, d.cooldown_ms),
        (7, 32, 5, 2000)
    );
    let default = c
        .routing
        .deployments
        .iter()
        .find(|d| d.id == catalog_deployment_id("lab/b"))
        .unwrap();
    assert_eq!(default.weight, 1);
    assert_eq!(default.metering_model.as_deref(), Some("lab/b"));
    assert_eq!(default.quota, d.quota);
    assert!(
        !c.routing
            .deployments
            .iter()
            .any(|d| d.id == catalog_deployment_id("lab/a"))
    );
}

#[test]
fn sticky_routes_require_local_store_and_share_stable_ids_across_entries() {
    let mut s = source();
    routing(&mut s).sticky = true;
    routing(&mut s).migrate_on = vec!["circuit_open".into()];
    let mut c = config();
    assert!(c.apply_portal_catalog(&s).is_err());
    assert!(!c.portal_catalog_applied);
    assert!(c.routing.deployments.is_empty());
    c.routing.binding = Some(Default::default());
    let mut second = c.routes[0].clone();
    second.path = "/v1/responses".into();
    second.client_protocol = "openai-responses".into();
    c.routes.push(second);
    c.apply_portal_catalog(&s).unwrap();
    c.validate(&crate::plugin::Registry::builtins()).unwrap();
    assert_eq!(c.routing.policies.len(), 1);
    assert_eq!(
        c.routing.policies[0].binding.as_deref(),
        Some("api_key_model")
    );
    assert_eq!(c.routing.policies[0].migrate_on, vec!["circuit_open"]);
    let rules: Vec<_> = c
        .routing
        .models
        .iter()
        .filter(|r| r.model == "lab/a")
        .collect();
    assert_eq!(rules[0].deployments, rules[1].deployments);
    let mut reordered = config();
    reordered.routing.binding = Some(Default::default());
    s.models.reverse();
    routing(&mut s).upstreams.reverse();
    reordered.apply_portal_catalog(&s).unwrap();
    let rule = reordered
        .routing
        .models
        .iter()
        .find(|r| r.model == "lab/a")
        .unwrap();
    assert_eq!(rule.deployments[0], rules[0].deployments[1]);
    assert_eq!(rule.strategy, rules[0].strategy);
}

#[test]
fn legacy_catalog_and_removed_policy_restore_single_channel_routing() {
    let mut s = source();
    s.models[0].routing = None;
    let legacy = serde_json::json!({"version":"legacy001", "providers":[], "models":[]});
    assert!(
        serde_json::from_value::<Catalog>(legacy)
            .unwrap()
            .models
            .is_empty()
    );
    let mut c = config();
    c.apply_portal_catalog(&s).unwrap();
    assert!(c.routing.policies.is_empty());
    let rule = c
        .routing
        .models
        .iter()
        .find(|r| r.model == "lab/a")
        .unwrap();
    assert_eq!(rule.strategy, "weighted");
    assert_eq!(rule.deployments, vec![catalog_deployment_id("lab/a")]);
    assert!(
        c.apply_portal_catalog(&s).is_err(),
        "never apply twice to a merged config"
    );
}

#[test]
fn malformed_routes_and_unsafe_billing_modes_are_rejected() {
    for mutate in [
        |s: &mut Catalog| routing(s).strategy = "remote-code".into(),
        |s: &mut Catalog| routing(s).upstreams.clear(),
        |s: &mut Catalog| routing(s).upstreams[0].model = "missing/model".into(),
        |s: &mut Catalog| routing(s).upstreams[0].weight = 0,
        |s: &mut Catalog| routing(s).upstreams[0].max_inflight = Some(0),
        |s: &mut Catalog| routing(s).upstreams[0].cooldown_ms = Some(0),
        |s: &mut Catalog| routing(s).upstreams[0].failure_threshold = Some(0),
        |s: &mut Catalog| routing(s).upstreams[1].model = "lab/b".into(),
        |s: &mut Catalog| routing(s).migrate_on = vec!["any_error".into()],
        |s: &mut Catalog| s.providers[0].base_url = "file:///tmp/key".into(),
    ] {
        let mut s = source();
        mutate(&mut s);
        assert!(s.validate().is_err());
    }
    let mut s = source();
    let mut provider = s.providers[0].clone();
    provider.code = "byok".into();
    provider.byok = true;
    s.providers.push(provider);
    s.models.push(CatalogModel {
        public_alias: false,
        id: "byok/x".into(),
        provider: "byok".into(),
        upstream_model: "x".into(),
        upstream_protocol: None,
        request_path: None,
        client_protocols: Vec::new(),
        retry: None,
        routing: None,
    });
    routing(&mut s).upstreams[0].model = "byok/x".into();
    assert!(s.validate().is_err());
    s.providers[0].byok = true;
    s.providers[1].base_url = "https://other.example/v1/chat/completions".into();
    assert!(
        s.validate().is_err(),
        "caller keys must not leak across origins"
    );
}

#[test]
fn generated_channel_conflicts_leave_existing_config_and_secrets_untouched() {
    let mut s = source();
    s.providers[0].api_key = Some("secret-from-portal".into());
    let mut c = config();
    let conflict = catalog_id("portal.route.", "lab/a\0lab/b");
    c.routing.deployments.push(serde_json::from_value(serde_json::json!({
        "id":conflict,"protocol":"openai","url":"https://local.example/v1/chat/completions","model":"local"
    })).unwrap());
    c.portal_secrets
        .0
        .insert("LOCAL_SECRET".into(), "existing".into());
    assert!(c.apply_portal_catalog(&s).is_err());
    assert!(!c.portal_catalog_applied);
    assert_eq!(c.routing.deployments.len(), 1);
    assert!(c.routing.models.is_empty());
    assert!(c.routing.quotas.is_empty());
    assert_eq!(c.portal_secrets.0.len(), 1);
    assert_eq!(c.portal_secrets.0["LOCAL_SECRET"], "existing");
}

#[test]
fn every_builtin_catalog_strategy_compiles() {
    for strategy in ["weighted", "least_inflight", "priority"] {
        let mut s = source();
        routing(&mut s).strategy = strategy.into();
        let mut c = config();
        c.apply_portal_catalog(&s).unwrap();
        c.validate(&crate::plugin::Registry::builtins()).unwrap();
        assert_eq!(c.routing.models[0].strategy, strategy);
    }
}

#[test]
fn control_metadata_and_secrets_survive_gateway_policy_conversion_and_stay_node_bounded() {
    let mut source = source();
    source.providers[0].api_key = Some("sk-test-only".into());
    source.control=Some(serde_json::from_value(serde_json::json!({"revision":1,"environment":"default","node_group":"default","node_id":"gateway-1","limits_scope":"per_node","providers":[{"code":"lab","supplier_id":"supplier-a","limits":{"max_inflight":1}}],"models":[{"model":"lab/a","capabilities":{"client_protocols":["openai"],"modalities":["text"],"tools":false}}],"request_limits":{"max_request_bytes":1024}})).unwrap());
    let mut policy: crate::GatewayConfig = config().into();
    policy.apply_portal_catalog(&source).unwrap();
    assert_eq!(policy.max_request_bytes, 1024);
    let channel = policy
        .portal_channels
        .values()
        .find(|c| c.model == "lab/b")
        .unwrap();
    assert_eq!(channel.supplier_id.as_deref(), Some("supplier-a"));
    assert_eq!(channel.provider_limits.max_inflight, Some(1));
    assert_eq!(policy.portal_secrets.0.len(), 1);
    let native = policy.legacy(&crate::AuthPolicy::HostManaged);
    assert!(native.portal_catalog_applied);
    assert_eq!(native.portal_channels.len(), policy.portal_channels.len());
    assert_eq!(native.portal_secrets.0.len(), 1);
    let mut mismatch = config();
    source.control.as_mut().unwrap().node_id = "other-node".into();
    assert!(mismatch.apply_portal_catalog(&source).is_err());
    assert!(!mismatch.portal_catalog_applied);
}

#[test]
fn tiered_catalog_translates_model_ids_to_stable_channels() {
    let mut catalog = source();
    let route = routing(&mut catalog);
    route.strategy = "restai.tiered_v1".into();
    route.tiers = vec![
        CatalogTier {
            members: vec!["lab/a".into()],
            balance: "weighted".into(),
        },
        CatalogTier {
            members: vec!["lab/b".into()],
            balance: "least_inflight".into(),
        },
    ];
    let mut c = config();
    c.apply_portal_catalog(&catalog).unwrap();
    c.validate(&crate::plugin::Registry::builtins()).unwrap();
    let policy = &c.routing.policies[0];
    let rule = c
        .routing
        .models
        .iter()
        .find(|m| m.model == "lab/a")
        .unwrap();
    assert_eq!(rule.strategy, policy.name);
    assert_eq!(
        policy.options["tiers"][0]["members"][0],
        rule.deployments[1]
    );
    assert_eq!(
        policy.options["tiers"][1]["members"][0],
        rule.deployments[0]
    );
    routing(&mut catalog).tiers[0].members = vec!["lab/b".into()];
    assert!(catalog.validate().is_err());
}
