use super::*;
fn definition(source: &str) -> Definition {
    Definition {
        capabilities: super::super::standard::Capabilities::open(
            &ScriptConfig::default(),
            Path::new("."),
        )
        .unwrap(),
        executor: super::super::executor::Executor::shared().unwrap(),
        config: Arc::new(ScriptConfig::default()),
        program: super::super::cache::Program::prepare("restai-user", Arc::from(source)),
        prepared: Arc::default(),
        hooks: Hooks {
            request: true,
            ..Hooks::default()
        },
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
        session.call::<_, Value>("hooks", "on_request", &json!({}), &json!({})),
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
    let (sent, received) = tokio::sync::oneshot::channel();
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
        sent.send(()).unwrap();
        // Closing with unread response bytes can send RST instead of FIN.
        // Both prove cancellation closed this socket. Any data or timeout fails.
        match stream.read(&mut buf).await {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            other => panic!("expected connection close after cancellation, got {other:?}"),
        }
    });
    let mut def = definition(&format!(
        "export const hooks={{async on_request(){{const r=await fetch('{origin}');return await r.json();}}}};"
    ));
    // This test owns the loopback connection. System proxies may intercept it.
    def.http = reqwest::Client::builder().no_proxy().build().unwrap();
    Arc::make_mut(&mut def.config).network.allow_origins = vec![origin];
    let mut session = def.session().await.unwrap();
    let weak = session.inner.as_ref().unwrap().runtime.weak();
    // Drop the pending call only once the peer has sent a partial body.
    let input = json!({});
    tokio::select! {
        result = session.call::<_, Value>("hooks", "on_request", &input, &input) => {
            panic!("fetch completed before cancellation: {result:?}");
        }
        ready = received => ready.unwrap(),
    }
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

fn ws_definition(source: &str) -> Definition {
    let mut d = definition(source);
    d.hooks = Hooks {
        ws_open: true,
        ws_message: true,
        ws_close: true,
        ..Hooks::default()
    };
    d
}
fn ws_info() -> crate::plugin::WebSocketSession {
    crate::plugin::WebSocketSession {
        client_protocol: "openai-realtime".into(),
        upstream_protocol: "gemini-live".into(),
        model: "model".into(),
    }
}
#[tokio::test]
async fn websocket_js_state_directions_replace_drop_expand_and_vm_cleanup() {
    let def = Arc::new(ws_definition(
        r#"export const hooks={
 on_ws_open(info,state){state.n=0;state.model=info.model;},
 on_ws_message({direction,message},state){state.n++;if(message.drop)return [];if(message.keep)return;
 return Array.from({length:message.expand?2:1},()=>({n:state.n,model:state.model,direction}));},
 on_ws_close(v,state){if(state.n!==4)throw Error('state lost');}};"#,
    ));
    let mut filter = JsFilter {
        def: def.clone(),
        session: None,
    };
    let mut ctx = RequestContext::new(1, "/ws".into());
    filter.on_ws_open_async(&mut ctx, &ws_info()).await.unwrap();
    assert!(filter.needs_websocket());
    assert!(!filter.needs_sse_events());
    let weak = filter
        .session
        .as_ref()
        .unwrap()
        .inner
        .as_ref()
        .unwrap()
        .runtime
        .weak();
    for (direction, input, expected) in [
        (
            crate::plugin::WebSocketDirection::Client,
            json!({}),
            json!([{"n":1,"model":"model","direction":"client"}]),
        ),
        (
            crate::plugin::WebSocketDirection::Upstream,
            json!({"expand":true}),
            json!([{"n":2,"model":"model","direction":"upstream"},{"n":2,"model":"model","direction":"upstream"}]),
        ),
        (
            crate::plugin::WebSocketDirection::Client,
            json!({"drop":true}),
            json!([]),
        ),
        (
            crate::plugin::WebSocketDirection::Client,
            json!({"keep":true}),
            json!([{"keep":true}]),
        ),
    ] {
        assert_eq!(
            serde_json::to_value(
                filter
                    .on_ws_message_async(&mut ctx, direction, input)
                    .await
                    .unwrap()
            )
            .unwrap(),
            expected
        );
    }
    filter.on_ws_close_async(&ctx).await.unwrap();
    assert!(filter.session.is_none());
    wait_for_cleanup(weak, &def).await;
    let mut next = JsFilter {
        def: def.clone(),
        session: None,
    };
    next.on_ws_open_async(&mut ctx, &ws_info()).await.unwrap();
    assert_eq!(
        next.on_ws_message_async(
            &mut ctx,
            crate::plugin::WebSocketDirection::Client,
            json!({})
        )
        .await
        .unwrap()[0]["n"],
        1
    );
    drop(next);
}
#[tokio::test]
async fn websocket_js_exception_timeout_and_cancellation_release_slots() {
    for action in ["throw Error('failure')", "return new Promise(()=>{})"] {
        let def = Arc::new(ws_definition(&format!(
            "export const hooks={{on_ws_open(){{}},on_ws_message(){{{action};}},on_ws_close(){{}}}};"
        )));
        let mut f = JsFilter {
            def: def.clone(),
            session: None,
        };
        let mut ctx = RequestContext::new(1, "/ws".into());
        f.on_ws_open_async(&mut ctx, &ws_info()).await.unwrap();
        let weak = f
            .session
            .as_ref()
            .unwrap()
            .inner
            .as_ref()
            .unwrap()
            .runtime
            .weak();
        let result = timeout(
            Duration::from_millis(25),
            f.on_ws_message_async(
                &mut ctx,
                crate::plugin::WebSocketDirection::Client,
                json!({}),
            ),
        )
        .await;
        assert!(result.is_err() || result.unwrap().is_err());
        drop(f);
        wait_for_cleanup(weak, &def).await;
    }
}

#[tokio::test]
async fn projected_filter_context_preserves_snapshots_budget_and_live_hooks() {
    use crate::plugin::{Module as _, RequestContext};
    for mode in ["inline", "isolated"] {
        let source = r#"
            let previous;
            export const hooks={on_response(v,state,ctx){
                if(previous){
                    if(ctx.metadata.value!==2||ctx.metadata.tainted!==undefined||ctx.billing.input_tokens!==9||ctx.phase!=='Reading')throw Error('stale context');
                    if(previous.metadata.value!==1||previous.metadata.tainted!==true)throw Error('snapshot alias');
                    hooks.on_response=()=>({replaced:true});
                    return {fresh:true};
                }
                if(ctx.request_id!=='18446744073709551615'||ctx.metadata.value!==1)throw Error('bad context');
                previous=ctx;ctx.metadata.tainted=true;return {initial:true};
            }};
        "#;
        let mut def = definition(source);
        Arc::make_mut(&mut def.config).execution = mode.into();
        let module = JsModule(Arc::new(def));
        let mut filter = module.create();
        let mut ctx = RequestContext::new(u64::MAX, "/context".into());
        ctx.metadata.insert("value".into(), json!(1));
        let mut input = json!({});
        filter
            .on_response_async(&mut ctx, &mut input)
            .await
            .unwrap();
        assert_eq!(input, json!({"initial":true}));
        assert!(!ctx.metadata.contains_key("tainted"));
        ctx.metadata.insert("value".into(), json!(2));
        ctx.billing.input_tokens = Some(9);
        ctx.state.advance(crate::state::Phase::Reading).unwrap();
        filter
            .on_response_async(&mut ctx, &mut input)
            .await
            .unwrap();
        assert_eq!(input, json!({"fresh":true}));
        filter
            .on_response_async(&mut ctx, &mut input)
            .await
            .unwrap();
        assert_eq!(input, json!({"replaced":true}));
        filter.on_ws_close_async(&ctx).await.unwrap();

        let mut def = definition(
            "export const hooks={on_response(v,s,c){return {keys:Object.keys(c),route:c.route};}};",
        );
        let config = Arc::make_mut(&mut def.config);
        config.execution = mode.into();
        config.context_fields = Some(vec!["route".into()]);
        config.max_value_bytes = 1024;
        let module = JsModule(Arc::new(def));
        let mut filter = module.create();
        ctx.metadata.insert("large".into(), json!("x".repeat(2048)));
        filter
            .on_response_async(&mut ctx, &mut input)
            .await
            .unwrap();
        assert_eq!(input, json!({"keys":["route"],"route":"/context"}));
        filter.on_ws_close_async(&ctx).await.unwrap();

        let mut def = definition("export const hooks={on_response(){return {};}};");
        let config = Arc::make_mut(&mut def.config);
        config.execution = mode.into();
        config.max_value_bytes = 1024;
        let module = JsModule(Arc::new(def));
        let mut filter = module.create();
        assert!(
            filter
                .on_response_async(&mut ctx, &mut json!({}))
                .await
                .is_err(),
            "context budget bypass in {mode}"
        );
    }
}

#[tokio::test]
async fn lazy_input_and_context_survive_hooks_without_aliasing_or_budget_bypass() {
    use crate::plugin::{Module as _, RequestContext};
    for mode in ["inline", "isolated"] {
        let mut def = definition(
            r#"
            let previous, oldContext;
            export const hooks={async on_response(v,s,c){
                if(!previous){previous=v;oldContext=c;v.model='mutated';return;}
                await Promise.resolve();
                if(previous.large.text[0]!=='a'||oldContext.metadata.large[0]!=='a')throw Error('stale snapshot');
                if(v.large.text[0]!=='b'||c.metadata.large[0]!=='b'||v.model!=='original')throw Error('input alias');
                previous.large.text='changed';
                s.snapshot=v.large;
                return {current:v.large.text[0],saved:s.snapshot.text[0],old:previous.large.text};
            }};
        "#,
        );
        Arc::make_mut(&mut def.config).execution = mode.into();
        let module = JsModule(Arc::new(def));
        let mut filter = module.create();
        let mut ctx = RequestContext::new(1, "/lazy".into());
        ctx.metadata
            .insert("large".into(), json!("a".repeat(16384)));
        let mut input = json!({"model":"original","large":{"text":"a".repeat(16384)}});
        filter
            .on_response_async(&mut ctx, &mut input)
            .await
            .unwrap();
        assert_eq!(
            input["model"], "original",
            "undefined must preserve the untouched Rust input"
        );
        input["large"]["text"] = json!("b".repeat(16384));
        ctx.metadata
            .insert("large".into(), json!("b".repeat(16384)));
        filter
            .on_response_async(&mut ctx, &mut input)
            .await
            .unwrap();
        assert_eq!(input, json!({"current":"b","saved":"b","old":"changed"}));
        filter.on_ws_close_async(&ctx).await.unwrap();

        let mut def = definition("export const hooks={on_response(){return {};}};");
        let config = Arc::make_mut(&mut def.config);
        config.execution = mode.into();
        config.max_value_bytes = 1024;
        let module = JsModule(Arc::new(def));
        let mut filter = module.create();
        let mut ctx = RequestContext::new(1, "/budget".into());
        assert!(
            filter
                .on_response_async(&mut ctx, &mut json!({"unread":"x".repeat(16384)}))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn cancelled_lazy_input_releases_host_captures_with_the_vm() {
    for mode in ["inline", "isolated"] {
        let mut def = definition(
            "let saved;export const hooks={on_request(v){saved=v;return new Promise(()=>{});}};",
        );
        Arc::make_mut(&mut def.config).execution = mode.into();
        let mut session = def.session().await.unwrap();
        let runtime = session.inner.as_ref().unwrap().runtime.weak();
        let snapshots = Arc::downgrade(&session.inner.as_ref().unwrap().snapshots);
        let input = json!({"large":"x".repeat(16384)});
        assert!(
            timeout(
                Duration::from_millis(10),
                session.call::<_, Value>("hooks", "on_request", &input, &json!({}))
            )
            .await
            .is_err()
        );
        drop(session);
        wait_for_cleanup(runtime, &def).await;
        timeout(Duration::from_secs(2), async {
            // Runtime and instance-permit fields drop before the final host
            // Store field. Isolated teardown can still be between those drops.
            while snapshots.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("native snapshot retained after {mode} VM destruction"));
    }
}

#[tokio::test]
async fn shared_json_public_hooks_reuse_unchanged_branches_and_charge_output_plus_state() {
    use crate::plugin::{Module as _, RequestContext};
    for mode in ["inline", "isolated"] {
        let mut def = definition(
            r#"
            let previous;
            export const hooks={async on_response(v,s){
                await Promise.resolve();
                if(!previous){previous=v;v.model='changed';return v;}
                previous.payload.text='old-mutated';
                return {current:v.payload,old:previous.payload.text};
            }};
        "#,
        );
        Arc::make_mut(&mut def.config).execution = mode.into();
        let module = JsModule(Arc::new(def));
        let mut filter = module.create();
        let mut ctx = RequestContext::new(1, "/shared".into());
        let mut input = json!({"model":"original","payload":{"text":"a".repeat(16384)}});
        filter
            .on_response_async(&mut ctx, &mut input)
            .await
            .unwrap();
        assert_eq!(input["model"], "changed");
        assert_eq!(input["payload"]["text"], "a".repeat(16384));
        input["payload"]["text"] = json!("b".repeat(16384));
        filter
            .on_response_async(&mut ctx, &mut input)
            .await
            .unwrap();
        assert_eq!(
            input,
            json!({"current":{"text":"b".repeat(16384)},"old":"old-mutated"})
        );
        filter.on_ws_close_async(&ctx).await.unwrap();

        let mut def =
            definition("export const hooks={on_response(v,s){s.text='x'.repeat(4000);return v;}};");
        let config = Arc::make_mut(&mut def.config);
        config.execution = mode.into();
        config.max_value_bytes = 20000;
        config.context_fields = Some(vec![]);
        let module = JsModule(Arc::new(def));
        let mut filter = module.create();
        assert!(
            filter
                .on_response_async(&mut ctx, &mut json!({"text":"x".repeat(18000)}))
                .await
                .is_err(),
            "reuse must charge result + state in {mode}"
        );
    }
}

#[tokio::test]
async fn cancelled_shared_json_releases_original_dom_and_provenance() {
    for mode in ["inline", "isolated"] {
        let mut def = definition(
            "let saved;export const hooks={on_request(v){saved=v;return new Promise(()=>{});}};",
        );
        Arc::make_mut(&mut def.config).execution = mode.into();
        let mut session = def.session().await.unwrap();
        let runtime = session.inner.as_ref().unwrap().runtime.weak();
        let input = super::super::shared::Input::new(json!({"large":"x".repeat(16384)}));
        let super::super::shared::Input::Shared(owned) = &input else {
            panic!("large input")
        };
        let weak = Arc::downgrade(owned.get());
        assert!(
            timeout(
                Duration::from_millis(10),
                session.call_owned::<_, Value>("hooks", "on_request", input, json!({}))
            )
            .await
            .is_err()
        );
        drop(session);
        wait_for_cleanup(runtime, &def).await;
        timeout(Duration::from_secs(2), async {
            while weak.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn public_json_root_handoff_moves_or_copies_without_js_aliasing() {
    use crate::plugin::{Module as _, RequestContext};
    for mode in ["inline", "isolated"] {
        for keep in [false, true] {
            let source = if keep {
                "let held;export const hooks={on_response(v){if(!held){held=v;return v}return {old:held.text,negativeZero:Object.is(held.n,-0),current:v.text}}};"
            } else {
                "export const hooks={on_response(v){return v}};"
            };
            let mut def = definition(source);
            let c = Arc::make_mut(&mut def.config);
            c.execution = mode.into();
            c.context_fields = Some(vec![]);
            let module = JsModule(Arc::new(def));
            let mut filter = module.create();
            let mut context = RequestContext::new(1, "/root-handoff".into());
            let mut v = json!({"text":"a".repeat(16384),"n":-0.0,"float":1.0});
            let pointer = v["text"].as_str().unwrap().as_ptr() as usize;
            filter
                .on_response_async(&mut context, &mut v)
                .await
                .unwrap();
            assert!(v["n"].as_number().unwrap().is_i64());
            assert!(v["float"].as_number().unwrap().is_i64());
            let actual = v["text"].as_str().unwrap().as_ptr() as usize;
            if keep {
                assert_ne!(actual, pointer, "{mode}");
            } else {
                assert_eq!(actual, pointer, "{mode}");
            }
            if keep {
                v["text"] = json!("b".repeat(16384));
                filter
                    .on_response_async(&mut context, &mut v)
                    .await
                    .unwrap();
                assert_eq!(
                    v,
                    json!({"old":"a".repeat(16384),"negativeZero":true,"current":"b".repeat(16384)})
                );
            }
            filter.on_ws_close_async(&context).await.unwrap();
        }
    }
}

#[tokio::test]
async fn vm_state_survives_borrowed_owned_and_json_call_paths() {
    for mode in ["inline", "isolated"] {
        let mut def = definition(
            "export const hooks={on_request(input,state){state.count=(state.count??0)+1;return {count:state.count,input}}};",
        );
        Arc::make_mut(&mut def.config).execution = mode.into();
        let mut session = def.session().await.unwrap();
        let value: Value = session
            .call("hooks", "on_request", &json!("borrowed"), &json!({}))
            .await
            .unwrap();
        assert_eq!(value, json!({"count":1,"input":"borrowed"}));
        let (value, original): (Value, Value) = session
            .call_owned("hooks", "on_request", json!("owned"), json!({}))
            .await
            .unwrap();
        assert_eq!(value, json!({"count":2,"input":"owned"}));
        assert_eq!(original, json!("owned"));
        let (value, original) = session
            .call_json_owned(
                "on_request",
                super::super::shared::Input::new(json!("json")),
                json!({}),
            )
            .await
            .unwrap();
        assert_eq!(value, json!({"count":3,"input":"json"}));
        assert_eq!(original.unwrap().into_value(), json!("json"));
        let value: Value = session
            .call("hooks", "on_request", &json!("again"), &json!({}))
            .await
            .unwrap();
        assert_eq!(value, json!({"count":4,"input":"again"}));
        assert!(!session.cancel.is_cancelled());
        session.close().await.unwrap();
        assert_eq!(def.instances.available_permits(), 1);
    }
}
#[tokio::test]
async fn owned_call_paths_cancel_and_release_the_vm_in_both_modes() {
    for mode in ["inline", "isolated"] {
        for json_call in [false, true] {
            let mut def =
                definition("export const hooks={on_request(){return new Promise(()=>{})}};");
            Arc::make_mut(&mut def.config).execution = mode.into();
            let mut session = def.session().await.unwrap();
            let weak = session.inner.as_ref().unwrap().runtime.weak();
            let result = timeout(Duration::from_millis(10), async {
                if json_call {
                    session
                        .call_json_owned(
                            "on_request",
                            super::super::shared::Input::new(json!({})),
                            json!({}),
                        )
                        .await
                        .map(|_| ())
                } else {
                    session
                        .call_owned::<_, Value>("hooks", "on_request", json!({}), json!({}))
                        .await
                        .map(|_| ())
                }
            })
            .await;
            assert!(result.is_err());
            assert!(session.cancel.is_cancelled());
            drop(session);
            wait_for_cleanup(weak, &def).await;
        }
    }
}
