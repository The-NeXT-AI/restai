//! All three entries expose the SAME Rust types, not source-compatible copies.
use restai::{Result, kernel};
#[test]
fn entries_share_kernel_and_native_sdk_type_identity() -> Result<()> {
    let record = kernel::billing::BillingRecord::default();
    let record: restai::billing::BillingRecord = record;
    let record: restai_embed::billing_sdk::BillingRecord = record;
    let _: restai_client_embed::billing::BillingRecord = record;

    let event = kernel::sse::Event::data(bytes::Bytes::from_static(b"same event"));
    let event: restai::sse::Event = event;
    let event: restai_embed::sse::Event = event;
    let _: restai_client_embed::sse::Event = event;

    let error = kernel::Error::Busy;
    let error: restai::Error = error;
    let error: restai_embed::Error = error;
    let _: restai_client_embed::Error = error;

    let registry: restai_embed::plugin::Registry = restai::plugin::Registry::default();
    let _: restai_gateway_runtime::plugin::Registry = registry;
    let _: restai_client_embed::Pricing = kernel::Pricing {
        currency: "USD".into(),
        input_per_million: Some("2".into()),
        output_per_million: Some("8".into()),
        cached_input_per_million: None,
        cache_creation_per_million: None,
        cache_writes: None,
        context_tiers: None,
        media_tiers: None,
        max_units: None,
        minimum_units: None,
    };
    Ok(())
}

#[cfg(all(feature = "protocol-openai", feature = "protocol-anthropic"))]
#[tokio::test]
async fn three_entries_produce_equal_json_and_observe_the_same_upstream_usage() -> Result<()> {
    use bytes::Bytes;
    use http::{Request, Response};
    use http_body_util::{BodyExt, Full};
    use hyper::{body::Incoming, service::service_fn};
    use hyper_util::rt::TokioIo;
    use restai::{
        config::{Config, Route},
        plugin::{Filter, Module, Registry, RequestContext},
    };
    use std::{
        convert::Infallible,
        sync::{Arc, Mutex},
    };
    use tokio::{net::TcpListener, task::JoinSet};
    use tokio_util::sync::CancellationToken;
    const UPSTREAM: &[u8] = br#"{"id":"m","model":"provider","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"cache_read_input_tokens":1,"output_tokens":2}}"#;
    const INPUT: &[u8] =
        br#"{"model":"alias","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#;
    let provider = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1/messages", provider.local_addr()?);
    let stop = CancellationToken::new();
    let provider_stop = stop.clone();
    let provider_task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                _ = provider_stop.cancelled() => break,
                Some(_) = connections.join_next(), if !connections.is_empty() => {},
                accepted = provider.accept() => {
                    let (socket, _) = accepted.unwrap();
                    connections.spawn(async move {
                        let service = service_fn(|request: Request<Incoming>| async move {
                            let _ = request.into_body().collect().await;
                            Ok::<_, Infallible>(Response::builder().header("content-type", "application/json")
                                .body(Full::new(Bytes::from_static(UPSTREAM))).unwrap())
                        });
                        let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(socket), service).await;
                    });
                }
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    });
    #[derive(Clone)]
    struct Audit(Arc<Mutex<Vec<kernel::billing::BillingRecord>>>);
    impl Module for Audit {
        fn name(&self) -> &str {
            "audit"
        }
        fn create(&self) -> Box<dyn Filter> {
            Box::new(self.clone())
        }
    }
    impl Filter for Audit {
        fn needs_request_json(&self) -> bool {
            false
        }
        fn needs_response_json(&self) -> bool {
            false
        }
        fn needs_sse_events(&self) -> bool {
            false
        }
        fn needs_billing(&self) -> bool {
            true
        }
        fn on_finish(&mut self, context: &RequestContext) {
            self.0.lock().unwrap().push(context.billing.clone());
        }
    }
    let audit = Audit(Arc::new(Mutex::new(vec![])));
    let mut registry = Registry::builtins();
    registry.register_module(Arc::new(audit.clone()))?;
    let config = Config {
        routes: vec![Route {
            path: "/v1/chat/completions".into(),
            client_protocol: "openai".into(),
            upstream_protocol: "anthropic".into(),
            upstream_url: endpoint.clone(),
            upstream_model: None,
            api_key_env: None,
            byok: false,
            stream: None,
            filters: vec!["audit".into()],
            portal_models: false,
        }],
        ..Default::default()
    };
    let embedded = restai_embed::EmbeddedGateway::builder(config.clone().into())
        .registry(registry.clone())
        .auth(restai_embed::AuthPolicy::HostManaged)
        .build()
        .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let gateway = restai::gateway::Gateway::new(config, registry)?;
    let gateway_stop = stop.clone();
    let gateway_task = tokio::spawn(gateway.serve(listener, gateway_stop));
    let native = reqwest::Client::builder()
        .no_proxy()
        .build()
        .map_err(kernel::Error::http)?
        .post(format!("http://{address}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(INPUT)
        .send()
        .await
        .map_err(kernel::Error::http)?
        .bytes()
        .await
        .map_err(kernel::Error::http)?;
    let response = embedded
        .handle(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from_static(INPUT)))
                .unwrap(),
        )
        .await;
    let embedded_bytes = response
        .into_body()
        .into_bytes_body()
        .collect()
        .await?
        .to_bytes();
    let mut client = restai_client_embed::Session::new(kernel::ClientConfig {
        upstream_protocol: "anthropic".into(),
        upstream_url: endpoint,
        allow_http: true,
        ..Default::default()
    })?;
    client.prepare_request(INPUT)?;
    client.start_response(200, "application/json")?;
    client.push_response(UPSTREAM)?;
    let client_bytes = client.finish()?;
    let normalized = |data: &[u8]| {
        let mut value: serde_json::Value = serde_json::from_slice(data).unwrap();
        value["created"] = serde_json::json!(0); // host clocks differ; semantic content does not
        value
    };
    assert!(
        serde_json::from_slice::<serde_json::Value>(&native).unwrap()["created"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(
        serde_json::from_slice::<serde_json::Value>(&embedded_bytes).unwrap()["created"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&client_bytes).unwrap()["created"],
        0
    );
    assert_eq!(normalized(&native), normalized(&client_bytes));
    assert_eq!(normalized(&embedded_bytes), normalized(&client_bytes));
    // Bytes adapters intentionally retain the lifecycle until the last owner drops.
    drop(embedded_bytes);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while audit.0.lock().unwrap().len() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both native lifecycles must finish");
    let records = audit.0.lock().unwrap().clone();
    assert_eq!(records.len(), 2);
    for record in records {
        assert_eq!(&record, client.record());
    }
    assert_eq!(client.billing().usage.total_tokens.as_deref(), Some("6"));
    stop.cancel();
    gateway_task.await.unwrap()?;
    provider_task.await.unwrap();
    Ok(())
}
