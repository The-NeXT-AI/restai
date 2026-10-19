//! One current-thread event loop per OS worker, a shared listening socket, and
//! global admission limits. Mio uses epoll/kqueue/IOCP on Linux/macOS/Windows.
//! Workers are threads, not NGINX's forked processes; no hot binary upgrade yet.
mod platform;
mod reload;

pub use reload::{load_config, reload_config, run_config};

use crate::{
    Error, Result,
    config::Config,
    gateway::{Gateway, GatewaySnapshots, Resources},
    plugin::Registry,
};
use std::{future::Future, net::TcpListener, sync::Arc};
use tokio_util::sync::CancellationToken;

/// Run until a platform shutdown signal, draining active connections on exit.
pub async fn run(config: Config, registry: Registry) -> Result<()> {
    let signals = platform::ShutdownSignals::new()?;
    run_until(config, registry, signals.wait()).await
}

/// Run with an application-owned shutdown source instead of console handlers.
/// A Windows service host can translate SCM STOP into this future; this function
/// does not install a Windows Service dispatcher. Both Ok and Err trigger drain
/// and join every worker before returning. Dropping the future cancels workers.
pub async fn run_until(
    config: Config,
    registry: Registry,
    shutdown: impl Future<Output = Result<()>>,
) -> Result<()> {
    config.validate(&registry)?;
    config.validate_secrets()?;
    let listener = platform::bind_listener(config.listen)?;
    run_workers(config, registry, listener, shutdown).await
}

async fn run_workers(
    config: Config,
    registry: Registry,
    listener: TcpListener,
    shutdown: impl Future<Output = Result<()>>,
) -> Result<()> {
    let resources = Resources::new(&config);
    let gateways = (0..config.workers)
        .map(|_| Gateway::prepare(config.clone(), registry.clone(), resources.clone(), None))
        .collect::<Result<Vec<_>>>()?;
    for gateway in &gateways {
        gateway.commit_prepared_state();
    }
    let snapshots = Arc::new(arc_swap::ArcSwap::from_pointee(gateways));
    run_prepared(snapshots, listener, shutdown).await
}

async fn run_prepared(
    snapshots: GatewaySnapshots,
    listener: TcpListener,
    shutdown: impl Future<Output = Result<()>>,
) -> Result<()> {
    let worker_count = snapshots.load().len();
    // Clone before spawning: a descriptor allocation failure cannot strand a
    // partially started worker set. Clones remain unregistered until their
    // destination runtime owns them; never move registered I/O between reactors.
    let listeners = (0..worker_count)
        .map(|_| listener.try_clone())
        .collect::<std::io::Result<Vec<_>>>()?;
    tracing::info!(listen=%listener.local_addr()?,workers=worker_count,"restai starting");
    drop(listener);
    let stop = CancellationToken::new();
    let _cancel_on_exit = stop.clone().drop_guard();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut workers = Vec::new();
    let mut startup_error = None;
    for (id, listener) in listeners.into_iter().enumerate() {
        let snapshots = snapshots.clone();
        let stop = stop.clone();
        let tx = tx.clone();
        let worker = std::thread::Builder::new()
            .name(format!("restai-worker-{id}"))
            .spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()?;
                        rt.block_on(async {
                            Gateway::serve_reloading(
                                snapshots,
                                id,
                                tokio::net::TcpListener::from_std(listener)?,
                                stop,
                            )
                            .await
                        })
                    }))
                    .unwrap_or_else(|_| Err(Error::Protocol("worker panicked".into())));
                let _ = tx.send(result.as_ref().err().map(ToString::to_string));
                result
            });
        match worker {
            Ok(worker) => workers.push(worker),
            Err(error) => {
                startup_error = Some(Error::Io(error));
                break;
            }
        }
    }
    drop(tx);
    let outcome = if let Some(error) = startup_error {
        Err(error)
    } else {
        tokio::select! {
            result = shutdown => result,
            result = rx.recv() => Err(Error::Protocol(
                result.flatten().unwrap_or_else(|| "worker stopped unexpectedly".into())
            )),
        }
    };
    stop.cancel();
    let joined = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut result = Ok(());
        // Do not return early on the first failure: every worker must be joined.
        for worker in workers {
            let joined = worker
                .join()
                .unwrap_or_else(|_| Err(Error::Protocol("worker panicked".into())));
            if result.is_ok() {
                result = joined;
            }
        }
        result
    })
    .await
    .map_err(|_| Error::Protocol("worker join failed".into()))?;
    let accounting = snapshots.load_full();
    let accounting = if let Some(gateway) = accounting.first() {
        let accounting = gateway.flush_accounting().await;
        gateway.flush_telemetry().await;
        accounting
    } else {
        Ok(())
    };
    outcome.and(joined).and(accounting)
}

#[cfg(all(test, feature = "protocol-openai"))]
mod tests {
    use super::*;
    use crate::config::Route;
    use std::time::Duration;
    use tokio::{sync::oneshot, task::JoinSet, time::timeout};

    fn config() -> Config {
        Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            workers: 2,
            shutdown_timeout_secs: 1,
            routes: vec![Route {
                path: "/v1/chat/completions".into(),
                client_protocol: "openai".into(),
                upstream_protocol: "openai".into(),
                upstream_url: "http://127.0.0.1:9/unused".into(),
                upstream_model: None,
                api_key_env: None,
                stream: None,
                filters: Vec::new(),
            }],
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn multiple_workers_serve_concurrent_connections_and_join() {
        let c = config();
        let listener = platform::bind_listener(c.listen).unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(run_workers(c, Registry::builtins(), listener, async {
            rx.await.map_err(std::io::Error::other)?;
            Ok(())
        }));
        let client = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let mut requests = JoinSet::new();
        for _ in 0..32 {
            let client = client.clone();
            requests.spawn(async move {
                let response = client
                    .get(format!("http://{address}/healthz"))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), http::StatusCode::OK);
                assert_eq!(response.text().await.unwrap(), r#"{"status":"ok"}"#);
            });
        }
        timeout(Duration::from_secs(10), async {
            while let Some(result) = requests.join_next().await {
                result.unwrap();
            }
        })
        .await
        .unwrap();
        tx.send(()).unwrap();
        timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn shutdown_error_still_joins_workers_and_releases_listener() {
        let c = config();
        let listener = platform::bind_listener(c.listen).unwrap();
        let address = listener.local_addr().unwrap();
        let error = timeout(
            Duration::from_secs(5),
            run_workers(c, Registry::builtins(), listener, async {
                Err(Error::Protocol("shutdown source failed".into()))
            }),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.to_string().contains("shutdown source failed"));
        let _rebound = platform::bind_listener(address).unwrap();
    }

    #[tokio::test]
    async fn run_until_accepts_application_owned_shutdown() {
        timeout(
            Duration::from_secs(5),
            run_until(config(), Registry::builtins(), async {
                tokio::task::yield_now().await;
                Ok(())
            }),
        )
        .await
        .unwrap()
        .unwrap();
    }

    #[tokio::test]
    async fn run_until_reports_an_occupied_listener() {
        let mut c = config();
        let listener = platform::bind_listener(c.listen).unwrap();
        c.listen = listener.local_addr().unwrap();
        assert!(
            run_until(c, Registry::builtins(), std::future::pending())
                .await
                .is_err()
        );
    }
}
