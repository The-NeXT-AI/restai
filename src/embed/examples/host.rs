//! cargo run -p restai-embed --features protocol-openai,axum --example host
//! A host-owned listener, runtime, health route and shutdown signal.
use restai_embed::{
    AuthPolicy, EmbeddedGateway, GatewayConfig, Route, plugin::Registry, protocol::openai,
};
use std::sync::Arc;
#[tokio::main(flavor = "current_thread")]
async fn main() -> restai_embed::Result<()> {
    let mut registry = Registry::default();
    registry.register_adapter(Arc::new(openai::Adapter))?;
    let gateway = EmbeddedGateway::builder(GatewayConfig {
        routes: vec![Route {
            path: "/v1/chat/completions".into(),
            client_protocol: "openai".into(),
            upstream_protocol: "openai".into(),
            upstream_url: "http://127.0.0.1:9000/v1/chat/completions".into(),
            upstream_model: None,
            api_key_env: None,
            byok: false,
            portal_models: false,
            stream: None,
            filters: vec![],
        }],
        ..GatewayConfig::default()
    })
    .registry(registry)
    .auth(AuthPolicy::HostManaged)
    .build()
    .await?;
    let control = gateway.control();
    let app = axum::Router::new()
        .route("/healthz", axum::routing::get(|| async { "host ok" }))
        .nest("/ai", restai_embed::axum::router(gateway));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
    // The host owns serving. Hyper is used here because embed's optional Axum
    // dependency intentionally does not enable its server/runtime features.
    let stop = tokio_util::sync::CancellationToken::new();
    let host_stop = stop.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        host_stop.cancel();
    });
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = stop.cancelled() => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {},
            result = listener.accept() => {
                let (socket, _) = result?;
                let app = app.clone();
                connections.spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        let app = app.clone();
                        async move { tower::ServiceExt::oneshot(app, request).await }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(socket), service).await;
                });
            }
        }
    }
    let report = control.shutdown(std::time::Duration::from_secs(5)).await;
    eprintln!("gateway shutdown: {report:?}");
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    Ok(())
}
