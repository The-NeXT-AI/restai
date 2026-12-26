use super::*;

fn setup(url: &str, path: &PathBuf, protocol: &str, model: &str) -> (GatewayConfig, AccessConfig) {
    let jev = protocol == "typesafe-systemone";
    let mut cfg = openai_config(&if jev {
        format!("{url}/v1/systemone")
    } else {
        format!("{url}/client/v4/accounts/mock/ai/run/@cf/cloudflare/{model}")
    });
    let route = &mut cfg.routes[0];
    route.client_protocol = protocol.into();
    route.upstream_protocol = protocol.into();
    route.upstream_model = Some(model.into());
    route.api_key_env = Some("rotated".into());
    let mut t = price(
        protocol,
        if jev { "jev" } else { "clairic" },
        vec![component("usage.input.tokens", "0.05", 1024)],
    );
    t.model = model.into();
    t.decision = Some(DecisionLimits {
        max_request_bytes: 4096,
        max_items: 3,
        max_state_question_bytes: if jev { 256 } else { 0 },
        long_context: false,
        max_images: 1,
        max_documents: usize::from(!jev),
    });
    let mut p = itemized(path, t);
    p.keys[0].models = vec![model.into()];
    (cfg, p)
}
fn decision(body: Value) -> Request<Full<Bytes>> {
    let mut r = request_at("/custom", body);
    r.headers_mut().insert(
        "authorization",
        call(false).headers()["authorization"].clone(),
    );
    r
}

#[cfg(feature = "protocol-typesafe")]
#[tokio::test]
async fn jev_shared_state_one_debit_with_pinned_alias_and_bounded_questions() {
    let path = journal();
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "application/json")
            .body(json_body(json!({
                "model":"jev-v1","answers":{},"usage":{"input_tokens":120,"output_tokens":12}
            })))
            .unwrap()
    })
    .await;
    let (c, mut p) = setup(&server.url, &path, "typesafe-systemone", "jev-latest");
    p.accounting.as_mut().unwrap().tariffs[0].price.served_model = Some("jev-v1".into());
    let g = build(c.clone(), p.clone()).await;
    let v = json!({"state":"shared","questions":{"x":{"type":"choice"},"y":{"type":"score"},"z":{"type":"noul"}}});
    for bad in [
        json!({"state":"x".repeat(260),"questions":{"a":{}}}),
        json!({"state":"x","questions":{"a":{},"b":{},"c":{},"d":{}}}),
        json!({"state":"x","questions":{"a":{}},"assets":{"photo":{"type":"image","part":"not-present"}}}),
    ] {
        assert_eq!(g.handle(decision(bad)).await.status(), 400);
    }
    let mut long = decision(v.clone());
    long.headers_mut()
        .insert("typesafe-danger-zone-long-context", "true".parse().unwrap());
    assert_eq!(g.handle(long).await.status(), 400);
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
    let r = g.handle(decision(v)).await;
    let status = r.status();
    let reply = text(r).await;
    assert_eq!(status, 200, "{reply}");
    close(&g).await;
    close(&build(c, p).await).await;
    let e = records(&path);
    assert_eq!(e.len(), 1);
    assert_eq!(e[0]["charge_peta"], "6000000000", "{e:?}");
    assert_eq!(e[0]["usage"]["output"], 12);
    assert_eq!(e[0]["rating"]["details"]["served_model"], "jev-v1");
    assert_eq!(
        e[0]["rating"]["statement"]["lines"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[cfg(feature = "protocol-typesafe")]
#[tokio::test]
async fn jev_multipart_is_one_attempt_and_requires_a_complete_versioned_receipt() {
    for (model, output, expected) in [
        ("jev-v1", json!(20), json!("14250000000")),
        ("jev-v2", json!(20), Value::Null),
        ("jev-v1", Value::Null, Value::Null),
    ] {
        let path = journal();
        let server = mock(move |_| {
            let mut reply = json!({"model":model,"usage":{"input_tokens":285}});
            if !output.is_null() {
                reply["usage"]["output_tokens"] = output.clone();
            }
            async move {
                Response::builder()
                    .header("content-type", "application/json")
                    .body(json_body(reply))
                    .unwrap()
            }
        })
        .await;
        let (c, mut p) = setup(&server.url, &path, "typesafe-systemone", "jev-latest");
        p.accounting.as_mut().unwrap().tariffs[0].price.served_model = Some("jev-v1".into());
        let g = build(c, p).await;
        let mut r = decision(json!({}));
        r.headers_mut()
            .insert("typesafe-danger-zone-images", "true".parse().unwrap());
        r.headers_mut().insert(
            "content-type",
            "multipart/form-data; boundary=x".parse().unwrap(),
        );
        *r.body_mut() = full_request_image();
        let r = g.handle(r).await;
        let status = r.status();
        let body = text(r).await;
        assert_eq!(status, 200, "{body}");
        close(&g).await;
        let e = records(&path);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0]["charge_peta"], expected, "{e:?}");
        assert_eq!(
            e[0]["outcome"],
            if expected.is_null() {
                "unknown"
            } else {
                "final"
            }
        );
    }
}
#[cfg(feature = "protocol-typesafe")]
fn full_request_image() -> Full<Bytes> {
    Full::new(Bytes::from_static(b"--x\r\nContent-Disposition: form-data; name=\"request\"\r\nContent-Type: application/json\r\n\r\n{\"state\":\"photo\",\"questions\":{\"box\":{\"type\":\"box\"}},\"assets\":{\"photo\":{\"type\":\"image\",\"part\":\"photo\"}}}\r\n--x\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"photo.png\"\r\nContent-Type: image/png\r\n\r\n\x89PNG\r\n\x1a\n123\r\n--x--\r\n"))
}

#[cfg(feature = "protocol-cloudflare")]
#[tokio::test]
async fn clairic_direct_and_workers_envelope_bill_reported_input_once() {
    for (model, wrapped) in [("clairic", false), ("clairic-flash", true)] {
        let path = journal();
        let server=mock(move |_|async move {
            let direct=json!({"model":"clairic-27b","answers":{},"usage":{"input_tokens":655,"output_tokens":9,"passes":3,"image_tokens":25}});
            let reply=if wrapped {json!({"success":true,"result":direct})}else{direct};
            Response::builder().header("content-type","application/json").body(json_body(reply)).unwrap()
        }).await;
        let (c, p) = setup(&server.url, &path, "cloudflare-clairic", model);
        let g = build(c, p).await;
        let bad = json!({"fields":{"x":{"type":"number"}},"images":["data:image/png;base64,AA==","data:image/png;base64,AA=="]});
        assert_eq!(g.handle(decision(bad)).await.status(), 400);
        assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
        let r=g.handle(decision(json!({"state":"data","fields":{"x":{"type":"number"}},"documents":["data:application/pdf;base64,AA=="]}))).await;
        let status = r.status();
        let body = text(r).await;
        assert_eq!(status, 200, "{body}");
        close(&g).await;
        let e = records(&path);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0]["charge_peta"], "32750000000", "{e:?}");
        assert_eq!(e[0]["usage"]["output"], 9);
        assert_eq!(e[0]["rating"]["details"]["served_model"], "clairic-27b");
    }
}
