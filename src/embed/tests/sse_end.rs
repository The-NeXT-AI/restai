mod support;

use http::Response;
use http_body_util::BodyExt;
use restai_embed::{
    plugin::{self, Filter, Module, RequestContext},
    sse::Event,
    *,
};
use std::sync::{Arc, Mutex};
use support::*;

#[derive(Clone, Default)]
struct Hold {
    calls: Arc<Mutex<Vec<&'static str>>>,
    held: Vec<Event>,
    received: Arc<tokio::sync::Notify>,
    fail: bool,
}

impl Module for Hold {
    fn name(&self) -> &str {
        "hold"
    }
    fn create(&self) -> Box<dyn Filter> {
        Box::new(self.clone())
    }
}

impl Filter for Hold {
    fn on_event(&mut self, _: &mut RequestContext, event: Event) -> Result<Vec<Event>> {
        self.held.push(event);
        self.received.notify_one();
        Ok(vec![])
    }
    fn on_sse_end(&mut self, _: &mut RequestContext) -> Result<Vec<Event>> {
        self.calls.lock().unwrap().push("end");
        if self.fail {
            return Err(Error::Plugin("private fixture detail".into()));
        }
        Ok(std::mem::take(&mut self.held))
    }
    fn on_finish(&mut self, _: &RequestContext) {
        self.calls.lock().unwrap().push("finish");
    }
}

async fn filtered(mut c: GatewayConfig, hold: &Hold) -> EmbeddedGateway {
    let mut r = registry();
    #[cfg(feature = "protocol-openai")]
    r.register_adapter(Arc::new(protocol::openai::Adapter))
        .unwrap();
    r.register_module(Arc::new(hold.clone())).unwrap();
    c.routes[0].filters.push("hold".into());
    EmbeddedGateway::builder(c)
        .registry(r)
        .auth(AuthPolicy::HostManaged)
        .build()
        .await
        .unwrap()
}

async fn upstream(data: &'static str) -> Server {
    mock(move |_| async move {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(full(data))
            .unwrap()
    })
    .await
}

#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn clean_eof_without_wire_terminator_drains_once_before_cleanup() {
    let server = upstream("data: first\n\ndata: unfinished-prefix\n\n").await;
    let mut c = config(&server.url);
    c.routes[0].client_protocol = "openai".into();
    c.routes[0].upstream_protocol = "openai".into();
    let hold = Hold::default();
    let g = filtered(c, &hold).await;
    let req = request_at(
        "/custom",
        serde_json::json!({"model":"alias","messages":[{"role":"user","content":"hi"}],"stream":true}),
    );
    let out = text(g.handle(req).await).await;
    assert_eq!(out, "data: first\n\ndata: unfinished-prefix\n\n");
    assert_eq!(*hold.calls.lock().unwrap(), ["end", "finish"]);
}

#[tokio::test]
async fn codec_terminal_does_not_wait_for_transport_eof() {
    use bytes::Bytes;
    use http_body::Frame;
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(stream(async_stream::try_stream! {
                yield Frame::data(Bytes::from_static(b"data: one\n\ndata: [DONE]\n\n"));
                std::future::pending::<()>().await;
            }))
            .unwrap()
    })
    .await;
    let hold = Hold::default();
    let g = filtered(config(&server.url), &hold).await;
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        text(g.handle(request(true)).await),
    )
    .await
    .unwrap();
    assert_eq!(out, "data: one\n\ndata: [DONE]\n\n");
    assert_eq!(*hold.calls.lock().unwrap(), ["end", "finish"]);
}

#[tokio::test]
async fn transport_failure_after_a_buffered_event_skips_drain() {
    use bytes::Bytes;
    use http_body::Frame;
    let hold = Hold::default();
    let received = hold.received.clone();
    let server = mock(move |_| {
        let received = received.clone();
        async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(stream(async_stream::try_stream! {
                    yield Frame::data(Bytes::from_static(b"data: held\n\n"));
                    received.notified().await;
                    Err::<(), Error>(Error::Timeout("fixture stream"))?;
                }))
                .unwrap()
        }
    })
    .await;
    let g = filtered(config(&server.url), &hold).await;
    let out = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        text(g.handle(request(true)).await).await
    })
    .await
    .unwrap();
    assert!(
        out.contains("event: error") && !out.contains("held"),
        "{out}"
    );
    assert_eq!(*hold.calls.lock().unwrap(), ["finish"]);
}

#[tokio::test]
async fn codec_terminal_with_a_fragmented_trailer_checks_the_entire_batch() {
    for (data, valid) in [
        ("data: [DONE]\n\n\n\n", true),
        ("data: [DONE]\n\ndata: partial", false),
    ] {
        let server = upstream(data).await;
        let mut c = config(&server.url);
        c.buffer_size = "data: [DONE]\n\n".len();
        let hold = Hold::default();
        let g = filtered(c, &hold).await;
        let out = text(g.handle(request(true)).await).await;
        if valid {
            assert_eq!(out, "data: [DONE]\n\n");
            assert_eq!(*hold.calls.lock().unwrap(), ["end", "finish"]);
        } else {
            assert!(
                out.contains("event: error") && !out.contains("[DONE]"),
                "{out}"
            );
            assert_eq!(*hold.calls.lock().unwrap(), ["finish"]);
        }
    }
}

#[tokio::test]
async fn cancelled_invalid_or_non_sse_responses_only_run_cleanup() {
    for data in ["data: partial", "data: missing-required-terminator\n\n"] {
        let s = upstream(data).await;
        let hold = Hold::default();
        let g = filtered(config(&s.url), &hold).await;
        let out = text(g.handle(request(true)).await).await;
        assert!(out.contains("event: error"), "{out}");
        assert!(!out.contains("data: partial"));
        assert_eq!(*hold.calls.lock().unwrap(), ["finish"]);
    }
    let s = upstream("data: one\n\ndata: [DONE]\n\n").await;
    let hold = Hold::default();
    let g = filtered(config(&s.url), &hold).await;
    drop(g.handle(request(true)).await);
    assert_eq!(*hold.calls.lock().unwrap(), ["finish"]);
    let s = reply_server().await;
    let g = filtered(config(&s.url), &hold).await;
    g.handle(request(false))
        .await
        .into_body()
        .collect()
        .await
        .unwrap();
    assert_eq!(*hold.calls.lock().unwrap(), ["finish", "finish"]);
}

#[tokio::test]
async fn end_error_replaces_held_output_with_one_sanitized_failure() {
    let s = upstream("data: held\n\ndata: [DONE]\n\n").await;
    let hold = Hold {
        fail: true,
        ..Hold::default()
    };
    let g = filtered(config(&s.url), &hold).await;
    let out = text(g.handle(request(true)).await).await;
    assert_eq!(out.matches("event: error").count(), 1, "{out}");
    assert!(
        !out.contains("private fixture detail") && !out.contains("held") && !out.contains("[DONE]")
    );
    assert_eq!(*hold.calls.lock().unwrap(), ["end", "finish"]);
}

#[tokio::test]
async fn tail_goes_only_to_later_filters_before_their_own_drain() {
    struct Stage(&'static str);
    impl Filter for Stage {
        fn on_event(&mut self, _: &mut RequestContext, event: Event) -> Result<Vec<Event>> {
            Ok(vec![Event::data(format!(
                "{}{}",
                std::str::from_utf8(&event.data).unwrap(),
                self.0
            ))])
        }
        fn on_sse_end(&mut self, _: &mut RequestContext) -> Result<Vec<Event>> {
            Ok(vec![Event::data(self.0)])
        }
    }
    let mut filters: Vec<Box<dyn Filter>> = vec![Box::new(Stage("a")), Box::new(Stage("b"))];
    let mut ctx = RequestContext::new(1, "/custom".into());
    let output = plugin::finish_sse_async(&mut filters, &mut ctx, vec![Event::data("x")], 256)
        .await
        .unwrap();
    assert_eq!(
        output,
        vec![Event::data("xab"), Event::data("ab"), Event::data("b")]
    );
    let limit = Event::data("a").encoded_len().unwrap();
    assert!(matches!(
        plugin::finish_sse_async(&mut filters[..1], &mut ctx, vec![Event::data("")], limit).await,
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        plugin::finish_sse_async(
            &mut filters[..1],
            &mut ctx,
            vec![Event::data(""); 1024],
            usize::MAX
        )
        .await,
        Err(Error::Limit(_))
    ));
}
