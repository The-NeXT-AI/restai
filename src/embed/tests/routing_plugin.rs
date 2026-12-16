//! A working example of the existing native routing API. See docs/routing-plugins.md.
#![cfg(feature = "protocol-openai")]
mod support;

use http::Response;
use restai_embed::{
    AuthPolicy, EmbeddedGateway, Error, GatewayConfig, Result,
    plugin::Registry,
    routing::{
        CandidateOrder, RoutingCandidate, RoutingContext, RoutingStrategy, RoutingStrategyFactory,
    },
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use support::{Server, json_body, mock, request_at, text};

struct CanaryFactory;
struct Canary {
    every: u64,
}

impl RoutingStrategyFactory for CanaryFactory {
    fn name(&self) -> &str {
        "canary"
    }

    fn prepare(&self, options: &Value) -> Result<Arc<dyn RoutingStrategy>> {
        let every = options["every"]
            .as_u64()
            .ok_or_else(|| Error::Config("canary.every must be a nonnegative integer".into()))?;
        Ok(Arc::new(Canary { every }))
    }
}

impl RoutingStrategy for Canary {
    fn rank(
        &self,
        ctx: &RoutingContext<'_>,
        candidates: &[RoutingCandidate<'_>],
        order: &mut CandidateOrder,
    ) -> Result<()> {
        // Only sampled requests can reach the canary, even when stable is full.
        if self.every != 0
            && ctx.sequence % self.every == self.every - 1
            && let Some(i) = candidates.iter().position(|c| c.id == "canary")
        {
            order.push(i)?;
        }
        if let Some(i) = candidates.iter().position(|c| c.id == "stable") {
            order.push(i)?;
        }
        Ok(())
    }
}

async fn upstream(name: &'static str, limited: Arc<AtomicBool>) -> Server {
    mock(move |_| {
        let reject = limited.load(Ordering::SeqCst);
        async move {
            if reject {
                return Response::builder().status(429).header("retry-after", "60")
                    .body(json_body(json!({"error":{"code":"rate_limit_exceeded"}}))).unwrap();
            }
            Response::new(json_body(json!({
                "id":"r", "model":"chat",
                "choices":[{"index":0,"message":{"role":"assistant","content":name},"finish_reason":"stop"}]
            })))
        }
    }).await
}

#[tokio::test]
async fn native_plugin_controls_canary_traffic_and_reload() {
    let limited = Arc::new(AtomicBool::new(false));
    let stable = upstream("stable", limited.clone()).await;
    let canary = upstream("canary", Arc::default()).await;
    let mut config = GatewayConfig::from_toml(&format!(
        r#"
[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
upstream_protocol = "openai"
upstream_url = "{0}"

[[routing.deployments]]
id = "stable"
protocol = "openai"
url = "{0}"
model = "chat"

[[routing.deployments]]
id = "canary"
protocol = "openai"
url = "{1}"
model = "chat"

[[routing.policies]]
name = "rollout"
selector = "canary"
options = {{ every = 4 }}

[[routing.models]]
path = "/v1/chat/completions"
model = "chat"
deployments = ["stable", "canary"]
strategy = "rollout"
"#,
        stable.url, canary.url
    ))
    .unwrap();
    let mut registry = Registry::builtins();
    registry.register_strategy(Arc::new(CanaryFactory)).unwrap();
    let gateway = EmbeddedGateway::builder(config.clone())
        .auth(AuthPolicy::HostManaged)
        .registry(registry)
        .build()
        .await
        .unwrap();

    let request = || {
        request_at(
            "/v1/chat/completions",
            json!({"model":"chat", "messages":[{"role":"user","content":"hello"}]}),
        )
    };
    for i in 1..=12 {
        if i == 9 {
            config.routing.policies[0].options = json!({"every":0});
            gateway.control().reload(config.clone()).await.unwrap();
        }
        let response = gateway.handle(request()).await;
        assert_eq!(response.status(), 200);
        let body: Value = serde_json::from_str(&text(response).await).unwrap();
        let expected = if matches!(i, 4 | 8) {
            "canary"
        } else {
            "stable"
        };
        assert_eq!(body["choices"][0]["message"]["content"], expected);
    }
    // A disabled canary must stay excluded when stable's circuit opens.
    limited.store(true, Ordering::SeqCst);
    assert_eq!(gateway.handle(request()).await.status(), 429);
    assert_eq!(gateway.handle(request()).await.status(), 503);
    gateway.control().shutdown(Duration::from_secs(1)).await;
}
