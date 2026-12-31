#![cfg(feature = "javascript")]
mod support;
use restai_embed::*;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use support::*;
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "restai-embed-js-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[tokio::test]
async fn javascript_requires_explicit_base_dir_and_reports_unobservable_cleanup() {
    let mut c = config("http://127.0.0.1:9/unused");
    c.javascript = vec![javascript::ScriptConfig {
        name: "script".into(),
        path: "script.js".into(),
        filter: true,
        ..Default::default()
    }];
    let result = EmbeddedGateway::builder(c)
        .registry(registry())
        .auth(AuthPolicy::HostManaged)
        .build()
        .await;
    assert!(matches!(result,Err(Error::Config(message)) if message.contains("base_dir")));
    let g = gateway(config("http://127.0.0.1:9/unused")).await;
    let report = g.control().shutdown(Duration::ZERO).await;
    assert!(report.status.native_idle());
    assert!(report.status.javascript_cleanup_untracked);
    assert!(!report.fully_drained);
}
#[tokio::test]
async fn sdk_file_scripts_reload_atomically_without_losing_native_protocols() {
    let directory = Directory::new();
    let path = directory.0.join("script.js");
    std::fs::write(
        &path,
        "export const hooks={on_response(value){value.text='first';return value;}};",
    )
    .unwrap();
    let server = reply_server().await;
    let mut c = config(&server.url);
    c.javascript = vec![javascript::ScriptConfig {
        name: "script".into(),
        path: "script.js".into(),
        filter: true,
        ..Default::default()
    }];
    c.routes[0].filters = vec!["script".into()];
    let g = EmbeddedGateway::builder(c.clone())
        .registry(registry())
        .auth(AuthPolicy::HostManaged)
        .base_dir(&directory.0)
        .build()
        .await
        .unwrap();
    assert!(text(g.handle(request(false)).await).await.contains("first"));
    std::fs::write(
        &path,
        "export const hooks={on_response(value){value.text='second';return value;}};",
    )
    .unwrap();
    g.control().reload(c.clone()).await.unwrap();
    assert!(g.control().has_protocol("private"));
    assert!(
        text(g.handle(request(false)).await)
            .await
            .contains("second")
    );
    std::fs::write(
        &path,
        "throw new Error('invalid candidate');export const hooks={};",
    )
    .unwrap();
    assert!(g.control().reload(c).await.is_err());
    assert_eq!(g.control().status().generation, 2);
    assert!(
        text(g.handle(request(false)).await)
            .await
            .contains("second")
    );
}

#[tokio::test]
async fn javascript_drains_each_stage_with_its_original_state() {
    let dir = Directory::new();
    let scripts = [
        (
            "collect",
            r#"export const hooks = {
            on_request(body, state) { state.model = body.model; return body; },
            on_events(events, state) {
                if (events.length > 1) throw Error("fixture expected separate batches");
                state.parts ??= [];
                for (const e of events) {
                    if (e.data === "[DONE]") state.done = e;
                    else state.parts.push(e.data);
                }
                return [];
            },
            async on_sse_end(_, state, ctx) {
                if (!ctx.request_id || state.model !== "client-model") throw Error("lost context");
                return [{data: state.parts.join("")}, state.done];
            }
        };"#,
        ),
        (
            "drain",
            r#"export const hooks = {
            on_event(e, state) {
                if (e.data === "[DONE]") state.done = e;
                else state.text = e.data;
                return [];
            },
            on_sse_end(_, state) { return [{data: "out:" + state.text}, state.done]; }
        };"#,
        ),
    ];
    let server = mock(|_| async {
        http::Response::builder()
            .header("content-type", "text/event-stream")
            .body(full("data: [MASK\n\ndata: ED]\n\ndata: [DONE]\n\n"))
            .unwrap()
    })
    .await;
    for execution in ["isolated", "inline"] {
        let mut c = config(&server.url);
        // Split the placeholder across separate on_events invocations.
        c.buffer_size = "data: [MASK\n\n".len();
        for (name, source) in scripts {
            let path = format!("{name}.js");
            std::fs::write(dir.0.join(&path), source).unwrap();
            c.javascript.push(javascript::ScriptConfig {
                name: name.into(),
                path,
                filter: true,
                execution: execution.into(),
                ..Default::default()
            });
            c.routes[0].filters.push(name.into());
        }
        let g = EmbeddedGateway::builder(c)
            .registry(registry())
            .auth(AuthPolicy::HostManaged)
            .base_dir(&dir.0)
            .build()
            .await
            .unwrap();
        let (a, b) = tokio::join!(g.handle(request(true)), g.handle(request(true)));
        for body in [a, b] {
            assert_eq!(text(body).await, "data: out:[MASKED]\n\ndata: [DONE]\n\n");
        }
    }
}

#[tokio::test]
async fn javascript_end_only_export_is_validated_and_skipped_for_upstream_only() {
    let dir = Directory::new();
    let path = dir.0.join("end.js");
    let mut spec = javascript::ScriptConfig {
        name: "end".into(),
        path: "end.js".into(),
        filter: true,
        ..Default::default()
    };
    let mut r = registry();
    std::fs::write(&path, "export const hooks={on_sse_end:true};").unwrap();
    assert!(matches!(
        javascript::install(&mut r, std::slice::from_ref(&spec), &dir.0).await,
        Err(Error::Config(_))
    ));
    std::fs::write(
        &path,
        "export const hooks={on_sse_end(){return [{data:'last'}]}};",
    )
    .unwrap();
    javascript::install(&mut r, std::slice::from_ref(&spec), &dir.0)
        .await
        .unwrap();
    let mut filters = r.filters(&["end".into()]).unwrap();
    let mut ctx = plugin::RequestContext::new(1, "/custom".into());
    let output = plugin::finish_sse_async(
        &mut filters,
        &mut ctx,
        vec![sse::Event::data("first")],
        1024,
    )
    .await
    .unwrap();
    assert_eq!(
        output,
        vec![sse::Event::data("first"), sse::Event::data("last")]
    );
    std::fs::write(
        &path,
        "export const hooks={on_request(v){return v},on_sse_end(){throw Error('disabled')}};",
    )
    .unwrap();
    spec.upstream_only = true;
    let mut r = registry();
    javascript::install(&mut r, &[spec], &dir.0).await.unwrap();
    let filters = r.filters(&["end".into()]).unwrap();
    assert!(!filters[0].needs_sse_events());
}
