use super::*;
fn definition(source: &str) -> Definition {
    Definition {
        capabilities: super::super::standard::Capabilities::open(
            &ScriptConfig::default(),
            Path::new("."),
        )
        .unwrap(),
        executor: super::super::executor::Executor::shared().unwrap(),
        config: ScriptConfig::default(),
        source: Arc::from(source),
        hooks: [true, false, false, false],
        batch_events: false,
        batch_deltas: false,
        http: reqwest::Client::new(),
        instances: Arc::new(Semaphore::new(1)),
    }
}
#[tokio::test]
async fn cancelling_a_pending_hook_releases_the_vm_and_slot() {
    let def = definition("export const hooks={on_request(){return new Promise(()=>{});}};");
    let mut session = def.session().await.unwrap();
    let weak = session.inner.as_ref().unwrap().runtime.weak();
    let result = timeout(
        Duration::from_millis(10),
        session.call::<_, Value>(
            "hooks",
            "on_request",
            &json!({}),
            &mut json!({}),
            &json!({}),
        ),
    )
    .await;
    assert!(result.is_err());
    assert!(session.cancel.is_cancelled());
    drop(session);
    timeout(Duration::from_secs(2), async {
        while weak.try_ref().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(def.instances.available_permits(), 1);
}
#[tokio::test]
async fn dropping_a_hook_with_inflight_fetch_closes_the_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        let mut buf = [0u8; 1024];
        while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                return;
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n{")
            .await
            .unwrap();
        assert_eq!(stream.read(&mut buf).await.unwrap(), 0);
    });
    let mut def = definition(&format!(
        "export const hooks={{async on_request(){{const r=await fetch('{origin}');return await r.json();}}}};"
    ));
    def.config.network.allow_origins = vec![origin];
    let mut session = def.session().await.unwrap();
    let weak = session.inner.as_ref().unwrap().runtime.weak();
    assert!(
        timeout(
            Duration::from_millis(100),
            session.call::<_, Value>(
                "hooks",
                "on_request",
                &json!({}),
                &mut json!({}),
                &json!({})
            )
        )
        .await
        .is_err()
    );
    drop(session);
    timeout(Duration::from_secs(2), async {
        while weak.try_ref().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn active_vm_admission_is_fail_fast_and_recovers_after_drop() {
    let def = definition("export const hooks={on_request(v){return v;}};");
    let first = def.session().await.unwrap();
    assert!(matches!(def.session().await, Err(Error::Busy)));
    drop(first);
    timeout(Duration::from_secs(2), async {
        while def.instances.available_permits() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(def.session().await.is_ok());
}

// Use a dedicated tiny executor: saturation tests must not interfere with the
// process-shared executor used by other tests running in parallel.
async fn saturate_executor(def: &Definition) -> std::sync::mpsc::Sender<()> {
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    def.executor
        .submit(
            0,
            Box::pin(async move {
                let _ = started.send(());
                let _ = blocked.recv_timeout(Duration::from_secs(5));
            }),
        )
        .unwrap();
    timeout(Duration::from_secs(2), ready)
        .await
        .unwrap()
        .unwrap();
    def.executor.submit(0, Box::pin(async {})).unwrap();
    assert!(matches!(
        def.executor.submit(0, Box::pin(async {})),
        Err(Error::Busy)
    ));
    release
}
async fn wait_for_cleanup(weak: rquickjs::runtime::AsyncWeakRuntime, def: &Definition) {
    timeout(Duration::from_secs(2), async {
        while weak.try_ref().is_some() || def.instances.available_permits() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn isolated_vm_drop_uses_reserved_cleanup_when_work_queue_is_full() {
    let mut def = definition("export const hooks={on_request(v){return v;}};");
    def.executor = super::super::executor::Executor::for_test();
    let session = def.session().await.unwrap();
    let weak = session.inner.as_ref().unwrap().runtime.weak();
    let release = saturate_executor(&def).await;
    drop(session);
    assert!(
        weak.try_ref().is_some(),
        "VM must not be destroyed on the calling reactor"
    );
    assert_eq!(def.instances.available_permits(), 0);
    release.send(()).unwrap();
    wait_for_cleanup(weak, &def).await;
}
#[tokio::test]
async fn rejected_dispatch_defers_vm_destruction_instead_of_dropping_the_job_on_reactor() {
    let mut def = definition("export const hooks={on_request(v){return v;}};");
    def.executor = super::super::executor::Executor::for_test();
    let mut session = def.session().await.unwrap();
    let weak = session.inner.as_ref().unwrap().runtime.weak();
    let release = saturate_executor(&def).await;
    let result: Result<(Value, Value)> = session
        .call_owned("hooks", "on_request", json!({}), json!({}))
        .await;
    assert!(matches!(result, Err(Error::Busy)));
    assert!(weak.try_ref().is_some());
    assert!(session.cancel.is_cancelled());
    drop(session);
    release.send(()).unwrap();
    wait_for_cleanup(weak, &def).await;
}
#[tokio::test]
async fn close_bypasses_full_work_queue_and_waits_for_vm_teardown() {
    let mut def = definition("export const hooks={on_request(v){return v;}};");
    def.executor = super::super::executor::Executor::for_test();
    let session = def.session().await.unwrap();
    let weak = session.inner.as_ref().unwrap().runtime.weak();
    let release = saturate_executor(&def).await;
    let closed = tokio::spawn(session.close());
    tokio::task::yield_now().await;
    assert!(!closed.is_finished());
    release.send(()).unwrap();
    timeout(Duration::from_secs(2), closed)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(weak.try_ref().is_none());
    assert_eq!(def.instances.available_permits(), 1);
}
#[tokio::test]
async fn dropping_a_ready_result_also_defers_vm_teardown() {
    let mut def = definition("export const hooks={on_request(v){return v;}};");
    def.executor = super::super::executor::Executor::for_test();
    let mut session = def.session().await.unwrap();
    let weak = session.inner.as_ref().unwrap().runtime.weak();
    let release = saturate_executor(&def).await;
    let (tx, rx) = tokio::sync::oneshot::channel();
    assert!(tx.send(session.inner.take().unwrap()).is_ok());
    drop(rx);
    drop(session);
    assert!(weak.try_ref().is_some());
    release.send(()).unwrap();
    wait_for_cleanup(weak, &def).await;
}
#[test]
fn cleanup_reservations_are_bounded_and_recover_when_released() {
    let executor = super::super::executor::Executor::for_test();
    let a = executor.reserve_cleanup(0).unwrap();
    let b = executor.reserve_cleanup(0).unwrap();
    assert!(matches!(executor.reserve_cleanup(0), Err(Error::Busy)));
    drop(a);
    assert!(executor.reserve_cleanup(0).is_ok());
    drop(b);
}
