//! One current-thread event loop per OS worker and global admission limits.
//! Unix workers share a listener; Windows dispatches accepted connections from
//! one acceptor. Mio uses epoll/kqueue/IOCP on Linux/macOS/Windows.
//! Workers are threads, not NGINX's forked processes; no hot binary upgrade yet.
mod platform;
mod reload;

pub use reload::{load_config, reload_config, run_config};

use crate::{
    Error, Result,
    config::Config,
    gateway::{AcceptedConnection, Gateway, GatewaySnapshots, Resources},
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
    run_prepared_with_dispatch(snapshots, listener, shutdown, cfg!(windows)).await
}

enum WorkerInput {
    Listener(TcpListener),
    Dispatched(tokio::sync::mpsc::Receiver<AcceptedConnection>),
}

async fn dispatch_connections(
    listener: tokio::net::TcpListener,
    senders: Vec<tokio::sync::mpsc::Sender<AcceptedConnection>>,
    snapshots: GatewaySnapshots,
) -> Result<()> {
    let mut next = 0;
    loop {
        let (socket, peer) = listener.accept().await?;
        let Some(permit) = snapshots.load()[0].reserve_connection() else {
            drop(socket);
            continue;
        };
        // Queued sockets hold the same global permit as active connections.
        // into_std deregisters I/O from the acceptor before worker registration.
        let mut pending = Some((socket.into_std()?, peer, permit));
        for _ in 0..senders.len() {
            let index = next;
            next = (next + 1) % senders.len();
            match senders[index].try_send(pending.take().expect("pending connection")) {
                Ok(()) => break,
                Err(tokio::sync::mpsc::error::TrySendError::Full(connection)) => {
                    pending = Some(connection);
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    return Err(Error::Protocol(
                        "connection worker stopped unexpectedly".into(),
                    ));
                }
            }
        }
        // If every bounded queue is full, reject rather than grow an unbounded
        // accepted-socket backlog. Dropping the socket also releases its permit.
        drop(pending);
    }
}

async fn run_prepared_with_dispatch(
    snapshots: GatewaySnapshots,
    listener: TcpListener,
    shutdown: impl Future<Output = Result<()>>,
    dispatch: bool,
) -> Result<()> {
    let tls_addr = snapshots.load()[0].federation_tls_addr();
    let tls_listener = tls_addr
        .map(platform::bind_listener)
        .transpose()?
        .map(tokio::net::TcpListener::from_std)
        .transpose()?;
    let worker_count = snapshots.load().len();
    let address = listener.local_addr()?;
    let mut acceptor = None;
    let mut senders = Vec::new();
    // Allocate every worker input before spawning, so preparation failures
    // cannot strand a partially started set of threads.
    let inputs = if dispatch {
        let inputs = (0..worker_count)
            .map(|_| {
                let (tx, rx) = tokio::sync::mpsc::channel(64);
                senders.push(tx);
                WorkerInput::Dispatched(rx)
            })
            .collect::<Vec<_>>();
        acceptor = Some(tokio::net::TcpListener::from_std(listener)?);
        inputs
    } else {
        let inputs = (0..worker_count)
            .map(|_| listener.try_clone().map(WorkerInput::Listener))
            .collect::<std::io::Result<Vec<_>>>()?;
        drop(listener);
        inputs
    };
    tracing::info!(listen=%address,workers=worker_count,dispatch,"restai starting");
    let stop = CancellationToken::new();
    let _cancel_on_exit = stop.clone().drop_guard();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut workers = Vec::new();
    let mut startup_error = None;
    for (id, input) in inputs.into_iter().enumerate() {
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
                            match input {
                                WorkerInput::Listener(listener) => {
                                    Gateway::serve_reloading(
                                        snapshots,
                                        id,
                                        tokio::net::TcpListener::from_std(listener)?,
                                        stop,
                                    )
                                    .await
                                }
                                WorkerInput::Dispatched(receiver) => {
                                    Gateway::serve_dispatched(
                                        snapshots, id, address, receiver, stop,
                                    )
                                    .await
                                }
                            }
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
    let outcome = {
        let tls = async {
            if let Some(listener) = tls_listener {
                tracing::info!(listen=?tls_addr, "reverse federation TLS listener");
                Gateway::serve_federation_tls(listener, || snapshots.load()[0].clone()).await
            } else {
                std::future::pending::<Result<()>>().await
            }
        };
        let dispatcher_snapshots = snapshots.clone();
        let dispatcher = async move {
            match acceptor {
                Some(listener) => {
                    dispatch_connections(listener, senders, dispatcher_snapshots).await
                }
                None => std::future::pending::<Result<()>>().await,
            }
        };
        tokio::pin!(dispatcher);
        let outcome = if let Some(error) = startup_error {
            Err(error)
        } else {
            tokio::select! {
                result = shutdown => result,
                result = tls => result,
                result = &mut dispatcher => result,
                result = rx.recv() => Err(Error::Protocol(
                    result.flatten().unwrap_or_else(|| "worker stopped unexpectedly".into())
                )),
            }
        };
        // Signal workers before dropping dispatcher senders: a graceful stop
        // must not race a receive-side BrokenPipe into a worker error.
        stop.cancel();
        outcome
    };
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
                byok: false,
                stream: None,
                filters: Vec::new(),
                portal_models: false,
            }],
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn multiple_workers_serve_concurrent_connections_and_join() {
        check_concurrent_workers(false).await;
    }

    // Exercise the Windows dispatch topology on Unix CI as well, including
    // repeated idle-to-ready transitions and normal drain/join.
    #[tokio::test]
    async fn dispatched_workers_serve_concurrent_connections_and_join() {
        check_concurrent_workers(true).await;
    }

    #[tokio::test]
    async fn dispatched_queues_bound_admission_and_release_permits() {
        use tokio::io::AsyncReadExt;
        let mut c = config();
        c.max_connections = 2;
        let gateway = Gateway::new(c.clone(), Registry::builtins()).unwrap();
        let snapshots = Arc::new(arc_swap::ArcSwap::from_pointee(vec![gateway.clone()]));
        let listener = platform::bind_listener(c.listen).unwrap();
        let address = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let task = tokio::spawn(dispatch_connections(listener, vec![sender], snapshots));
        let first = tokio::net::TcpStream::connect(address).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while receiver.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // The queued socket already owns one of the two global permits.
        let spare = gateway.reserve_connection().unwrap();
        assert!(gateway.reserve_connection().is_none());
        drop(spare);
        // A full queue rejects the next socket and returns its permit.
        let mut rejected = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut byte = [0];
        let result = timeout(Duration::from_secs(5), rejected.read(&mut byte))
            .await
            .unwrap();
        assert!(
            matches!(result, Ok(0))
                || result.is_err_and(|e| matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ))
        );
        let spare = gateway.reserve_connection().unwrap();
        assert!(gateway.reserve_connection().is_none());
        drop(spare);
        // Cancellation drops the acceptor, and dropping its queue releases all
        // queued sockets/permits without needing a worker to consume them.
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        drop(receiver);
        drop(first);
        let one = gateway.reserve_connection().unwrap();
        let two = gateway.reserve_connection().unwrap();
        assert!(gateway.reserve_connection().is_none());
        drop((one, two));
        let _rebound = platform::bind_listener(address).unwrap();
    }

    async fn check_concurrent_workers(dispatch: bool) {
        let c = config();
        let listener = platform::bind_listener(c.listen).unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let shutdown = async {
                rx.await.map_err(std::io::Error::other)?;
                Ok(())
            };
            if dispatch {
                let resources = Resources::new(&c);
                let gateways = (0..c.workers)
                    .map(|_| {
                        Gateway::prepare(c.clone(), Registry::builtins(), resources.clone(), None)
                    })
                    .collect::<Result<Vec<_>>>()?;
                for gateway in &gateways {
                    gateway.commit_prepared_state();
                }
                let snapshots = Arc::new(arc_swap::ArcSwap::from_pointee(gateways));
                run_prepared_with_dispatch(snapshots, listener, shutdown, true).await
            } else {
                run_workers(c, Registry::builtins(), listener, shutdown).await
            }
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        for _ in 0..3 {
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
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tx.send(()).unwrap();
        timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let _rebound = platform::bind_listener(address).unwrap();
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
