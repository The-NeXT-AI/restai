//! Exercise the durable accounting boundary with the original SSE bytes.
use super::*;

async fn receipt(protocol: &str, wire: String) -> Value {
    let server = mock(move |_| {
        let wire = wire.clone();
        async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(full(Bytes::from(wire)))
                .unwrap()
        }
    })
    .await;
    let path = journal();
    let mut cfg = openai_config(&server.url);
    cfg.routes[0].upstream_protocol = protocol.into();
    let g = build(cfg, funded(path.clone())).await;
    let res = g.handle(call(true)).await;
    assert_eq!(res.status(), 200);
    let _ = res.into_body().collect().await;
    until(|| {
        let s = g.control().status().accounting.unwrap();
        s.unknown + s.settled == 1
    })
    .await;
    let events = records(&path);
    assert_eq!(events.len(), 1);
    events.into_iter().next().unwrap()
}

fn held(e: Value) {
    assert_eq!(e["outcome"], "unknown", "{e}");
    assert!(e["charge_peta"].is_null());
    assert!(e["reserved_quanta"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn only_a_consistent_complete_chat_snapshot_may_debit() {
    let finish = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":null}\n\n";
    let packet = |usage: &str| format!("data: {{\"choices\":[],\"usage\":{usage}}}\n\n");
    let valid = packet(r#"{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}"#);
    let done = "data: [DONE]\n\n";
    let duplicate = receipt("openai", format!("{finish}{valid}{valid}{done}")).await;
    assert_eq!(duplicate["charge_peta"], "11000000000");
    for bad in [
        "null",
        "[]",
        "{}",
        r#"{"completion_tokens":2}"#,
        r#"{"prompt_tokens":3,"completion_tokens":3}"#,
        r#"{"prompt_tokens":3,"completion_tokens":2,"total_tokens":6}"#,
        r#"{"prompt_tokens":3,"completion_tokens":2,"completion_tokens":2}"#,
        r#"{"prompt_tokens":3,"completion_tokens":"2"}"#,
        r#"{"prompt_tokens":3,"completion_tokens":-1}"#,
    ] {
        held(receipt("openai", format!("{finish}{valid}{}{done}", packet(bad))).await);
    }
    for tail in [
        done.to_owned(),
        valid.clone(),
        format!("{valid}data: {{broken\n\n{done}"),
        format!("{valid}{done}{valid}"),
    ] {
        held(receipt("openai", format!("{finish}{tail}")).await);
    }
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn messages_usage_is_a_partial_cumulative_snapshot_not_a_delta() {
    let start = "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"client-model\",\"usage\":{\"input_tokens\":3,\"output_tokens\":1,\"cache_read_input_tokens\":1}}}\n\n";
    let stop = "data: {\"type\":\"message_stop\"}\n\n";
    let tail = |u: Value| {
        format!(
            "data: {}\n\n",
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":u})
        )
    };
    for (u, input) in [
        (json!({"output_tokens":5}), 4),
        (json!({"input_tokens":6,"output_tokens":5}), 7),
    ] {
        let event = receipt("anthropic", format!("{start}{}{stop}", tail(u))).await;
        assert_eq!(event["usage"]["input"], input, "{event}");
        assert_eq!(event["usage"]["output"], 5);
        assert!(event["charge_peta"].is_string(), "{event}");
    }
    for bad in [
        json!({"output_tokens":0}),
        json!({"input_tokens":null,"output_tokens":3}),
        json!({"input_tokens":4}),
        json!({"input_tokens":2,"cache_read_input_tokens":3,"output_tokens":3}),
        json!({"output_tokens":5,"cache_read_input_tokens":0}),
    ] {
        held(receipt("anthropic", format!("{start}{}{stop}", tail(bad))).await);
    }
    held(
        receipt(
            "anthropic",
            format!("{start}{}", tail(json!({"output_tokens":5}))),
        )
        .await,
    );
}
