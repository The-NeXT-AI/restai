//! Endpoint conversion contracts, based on official references in the source manifest.
use restai_kernel::protocol::operations::*;
#[cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
use serde_json::{Value, json};
#[cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
fn spec(n: &str) -> Spec {
    specs().into_iter().find(|s| s.name == n).unwrap()
}

#[test]
fn every_registered_operation_has_an_explicit_conversion_contract() {
    // Independent allowlist: adding an endpoint cannot accidentally opt it into
    // conversions intended for images, speech or stateless text embeddings.
    const PAIRS: [(&str, &str); 13] = [
        ("openai-image-edits", "gemini-images"),
        ("gemini-images", "openai-image-edits"),
        ("openai-images", "gemini-images"),
        ("openai-images", "imagen-images"),
        ("gemini-images", "openai-images"),
        ("gemini-images", "imagen-images"),
        ("imagen-images", "openai-images"),
        ("imagen-images", "gemini-images"),
        ("openai-speech", "gemini-speech"),
        ("gemini-speech", "openai-speech"),
        ("openai-embeddings", "cohere-embeddings"),
        ("openai-embeddings", "dashscope-embeddings"),
        ("cohere-rerank", "dashscope-rerank"),
    ];
    for source in specs() {
        for target in specs() {
            let expected =
                source.name == target.name || PAIRS.contains(&(source.name, target.name));
            assert_eq!(
                source.can_convert(target),
                expected,
                "{}->{}",
                source.name,
                target.name
            );
            if !expected {
                assert!(
                    convert_json_request(source, target, &serde_json::json!({}), "fixed").is_err()
                );
            }
        }
        let value = serde_json::json!({"model":"alias","unknown_provider_option":{"enabled":true},"exact":"中文","nested":[null,1,true]});
        if source.operation == Operation::ImageTask {
            assert!(!source.model_in_body());
            assert!(convert_json_request(source, source, &value, "fixed").is_err());
            assert_eq!(
                convert_json_response(source, source, &value, &serde_json::json!({}), "fixed")
                    .unwrap(),
                value
            );
            continue;
        }
        let tool = match source.operation {
            Operation::WebSearch => Some(serde_json::json!({"query":"中文","count":5})),
            Operation::WebFetch => Some(serde_json::json!({"url":"https://example.org"})),
            _ => None,
        };
        if let Some(payload) = tool {
            assert!(convert_json_request(source, source, &value, "fixed").is_err());
            let mut input = payload.clone();
            input["model"] = serde_json::json!("alias");
            assert_eq!(
                convert_json_request(source, source, &input, "fixed").unwrap(),
                payload
            );
            assert_eq!(
                convert_json_response(source, source, &value, &serde_json::json!({}), "fixed")
                    .unwrap(),
                value
            );
            continue;
        }
        let converted = convert_json_request(source, source, &value, "fixed").unwrap();
        let mut expected = value.clone();
        if source.model_in_body() {
            expected["model"] = serde_json::json!("fixed");
        }
        assert_eq!(converted, expected, "native {} dropped data", source.name);
        assert_eq!(
            convert_json_response(source, source, &value, &serde_json::json!({}), "fixed").unwrap(),
            value
        );
    }
}
#[test]
fn endpoint_methods_are_not_treated_as_interchangeable_chat_posts() {
    for s in specs() {
        let expected = match s.name {
            "openai-videos" => "POST, GET",
            "openai-video-get" | "openai-response-get" | "gemini-interaction-get" => "GET, DELETE",
            "openai-video-list"
            | "openai-video-content"
            | "openai-response-input-items"
            | "veo-video-get" => "GET",
            "openai-video-delete" | "openai-response-delete" | "gemini-interaction-delete" => {
                "DELETE"
            }
            _ => "POST",
        };
        assert_eq!(s.allow(), expected, "{}", s.name);
        for method in [
            "GET", "POST", "DELETE", "PUT", "PATCH", "HEAD", "OPTIONS", "TRACE",
        ] {
            assert_eq!(
                s.allows_method(method),
                expected.split(", ").any(|v| v == method),
                "{} {method}",
                s.name
            );
        }
    }
}
#[cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
#[test]
fn all_six_image_directions_preserve_prompt_and_asset_bytes() {
    let requests = [
        (
            "openai-images",
            json!({"model":"a","prompt":"猫🌍","n":1,"response_format":"b64_json"}),
        ),
        (
            "gemini-images",
            json!({"contents":[{"role":"user","parts":[{"text":"猫🌍"}]}],"generationConfig":{"responseModalities":["TEXT","IMAGE"]}}),
        ),
        (
            "imagen-images",
            json!({"instances":[{"prompt":"猫🌍"}],"parameters":{"sampleCount":1}}),
        ),
    ];
    let replies = [
        json!({"data":[{"b64_json":"aGVsbG8="}]}),
        json!({"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":"aGVsbG8="}}]}}]}),
        json!({"predictions":[{"mimeType":"image/png","bytesBase64Encoded":"aGVsbG8="}]}),
    ];
    for (i, (source, request)) in requests.iter().enumerate() {
        for (j, (target, target_request)) in requests.iter().enumerate() {
            if i == j {
                continue;
            }
            let out = convert_json_request(spec(source), spec(target), request, "fixed").unwrap();
            let prompt = match *target {
                "openai-images" => &out["prompt"],
                "gemini-images" => &out["contents"][0]["parts"][0]["text"],
                _ => &out["instances"][0]["prompt"],
            };
            assert_eq!(prompt, "猫🌍");
            let out = convert_json_response(
                spec(source),
                spec(target),
                &replies[i],
                target_request,
                "fixed",
            )
            .unwrap();
            let bytes = match *target {
                "openai-images" => &out["data"][0]["b64_json"],
                "gemini-images" => {
                    &out["candidates"][0]["content"]["parts"][0]["inlineData"]["data"]
                }
                _ => &out["predictions"][0]["bytesBase64Encoded"],
            };
            assert_eq!(bytes, "aGVsbG8=");
            assert_eq!(out["restai"]["source_protocol"], *source);
        }
    }
}
#[cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
#[test]
fn images_reject_unequal_counts_and_non_equivalent_options() {
    let base = json!({"model":"a","prompt":"猫","response_format":"b64_json"});
    for (key, value) in [
        ("n", json!(0)),
        ("n", json!(-1)),
        ("n", json!(9)),
        ("n", json!(1.5)),
        ("size", json!("1024x1024")),
        ("quality", json!("hd")),
        ("response_format", json!("unknown")),
    ] {
        let mut v = base.clone();
        v[key] = value;
        for target in ["gemini-images", "imagen-images"] {
            assert!(
                convert_json_request(spec("openai-images"), spec(target), &v, "b").is_err(),
                "{key}->{target}"
            );
        }
    }
    let mut v = base;
    v["response_format"] = Value::Null;
    assert!(convert_json_request(spec("openai-images"), spec("gemini-images"), &v, "b").is_ok());
    v["response_format"] = json!("b64_json");
    v["n"] = json!(2);
    assert!(convert_json_request(spec("openai-images"), spec("gemini-images"), &v, "b").is_err());
    assert_eq!(
        convert_json_request(spec("openai-images"), spec("imagen-images"), &v, "b").unwrap()["parameters"]
            ["sampleCount"],
        2
    );
    let url = json!({"data":[{"url":"https://assets.invalid/image.png"}]});
    assert!(
        convert_json_response(
            spec("openai-images"),
            spec("gemini-images"),
            &url,
            &json!({}),
            "b"
        )
        .is_err()
    );
    let inline = json!({"predictions":[{"mimeType":"image/png","bytesBase64Encoded":"aGVsbG8="}]});
    assert!(
        convert_json_response(
            spec("imagen-images"),
            spec("openai-images"),
            &inline,
            &json!({"response_format":"url"}),
            "b"
        )
        .is_err()
    );
}
#[cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
#[test]
fn speech_conversion_rejects_unrepresentable_controls() {
    let a = spec("openai-speech");
    let g = spec("gemini-speech");
    let base = json!({"model":"a","input":"你好","voice":"Kore","response_format":"pcm"});
    let expected = convert_json_request(a, g, &base, "fixed").unwrap();
    let mut v = base.clone();
    v["instructions"] = json!("Speak cheerfully");
    v["speed"] = json!(1.5);
    v["metadata"] = json!({"nested":[true, null]});
    assert!(convert_json_request(a, g, &v, "fixed").is_err());

    let mut gemini = expected;
    gemini["systemInstruction"] = json!({"parts":[{"text":"Speak cheerfully"}]});
    gemini["generationConfig"]["temperature"] = json!(0.7);
    gemini["generationConfig"]["speechConfig"]["unused"] = json!({});
    assert!(convert_json_request(g, a, &gemini, "a").is_err());
    for (key, value) in [
        ("stream", json!(true)),
        ("speed", json!("fast")),
        ("speed", json!(0)),
        ("response_format", json!("mp3")),
        ("input", json!(null)),
        ("voice", json!({})),
    ] {
        let mut v = base.clone();
        v[key] = value;
        assert!(convert_json_request(a, g, &v, "fixed").is_err(), "{key}");
    }
}
#[cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
#[test]
fn speech_voice_and_pcm_sample_layout_are_exact() {
    let a = spec("openai-speech");
    let g = spec("gemini-speech");
    let v = json!({"model":"a","input":"你好","voice":"Kore","response_format":"pcm"});
    let out = convert_json_request(a, g, &v, "b").unwrap();
    assert_eq!(
        out["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"],
        "Kore"
    );
    let back = convert_json_request(g, a, &out, "fixed").unwrap();
    assert_eq!(
        back,
        json!({"model":"fixed","input":"你好","voice":"Kore","response_format":"pcm"})
    );
    let reply = json!({"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"audio/L16;codec=pcm;rate=24000;channels=1","data":"AQACAA=="}}]}}]});
    assert_eq!(speech_bytes(&reply, 48, false).unwrap(), [1, 0, 2, 0]);
    let wav = speech_bytes(&reply, 48, true).unwrap();
    assert_eq!(wav.len(), 48);
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(&wav[8..12], b"WAVE");
    assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
    assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 24000);
    assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
    assert_eq!(&wav[44..], [1, 0, 2, 0]);
    assert!(speech_bytes(&reply, 47, true).is_err());
    for mime in [
        "audio/mp3",
        "audio/L16",
        "audio/L16;rate=24000;channels=2",
        "audio/L16;rate=1",
        "audio/L16;rate=24000;codec=opus",
    ] {
        let mut v = reply.clone();
        v["candidates"][0]["content"]["parts"][0]["inlineData"]["mimeType"] = json!(mime);
        assert!(speech_bytes(&v, 100, true).is_err(), "{mime}");
    }
}
#[cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
#[test]
fn embeddings_require_task_semantics_and_preserve_vector_order() {
    let a = spec("openai-embeddings");
    let c = spec("cohere-embeddings");
    for input in [json!("hello"), json!(["hello", "世界"])] {
        let v = json!({"model":"alias","input":input,"encoding_format":"float","input_type":"search_document"});
        let out = convert_json_request(a, c, &v, "fixed").unwrap();
        assert_eq!(out["model"], "fixed");
        assert_eq!(out["input_type"], "search_document");
        assert_eq!(out["embedding_types"], json!(["float"]));
        assert_eq!(
            out["texts"],
            if input.is_string() {
                json!([input])
            } else {
                input
            }
        );
    }
    for input in [
        json!([1, 2]),
        json!([[1, 2], [3]]),
        json!(false),
        Value::Null,
    ] {
        assert!(
            convert_json_request(
                a,
                c,
                &json!({"model":"a","input":input,"input_type":"search_query"}),
                "fixed"
            )
            .is_err()
        );
    }
    assert!(convert_json_request(a, c, &json!({"input":"hi"}), "fixed").is_err());
    let reply = json!({"id":"e1","embeddings":{"float":[[0.1,0.2],[-0.2,0.3]]},"meta":{"billed_units":{"input_tokens":9}}});
    let out = convert_json_response(c, a, &reply, &json!({}), "fixed").unwrap();
    assert_eq!(out["data"][0]["index"], 0);
    assert_eq!(out["data"][1]["embedding"], json!([-0.2, 0.3]));
    assert_eq!(out["usage"], json!({"prompt_tokens":9,"total_tokens":9}));
    let mut shuffled = out;
    shuffled["data"].as_array_mut().unwrap().reverse();
    let back = convert_json_response(a, c, &shuffled, &json!({}), "fixed").unwrap();
    assert_eq!(back["embeddings"]["float"], reply["embeddings"]["float"]);
}

#[test]
fn realtime_calls_pin_nested_model_and_preserve_sdp() {
    use bytes::{Buf, Bytes};
    let offer = "--test\r\nContent-Disposition: form-data; name=\"sdp\"\r\nContent-Type: application/sdp\r\n\r\nv=0\r\na=ice-options:trickle\r\n\r\n";
    let session = "--test\r\nContent-Disposition: form-data; name=\"session\"\r\nContent-Type: application/json\r\n\r\n{\"type\":\"realtime\",\"model\":\"wrong\",\"instructions\":\"hello\"}\r\n";
    let body = |parts: &str| Bytes::from(format!("{parts}--test--\r\n"));
    for original in [offer.to_owned(), format!("{offer}{session}")] {
        let mut chain = multipart::realtime_call(body(&original), "test", "pinned").unwrap();
        let bytes = chain.copy_to_bytes(chain.remaining());
        assert!(bytes.starts_with(offer.as_bytes()));
        let parts = multipart::parse(&bytes, "test").unwrap();
        assert_eq!(parts.len(), 2);
        let v: serde_json::Value = serde_json::from_slice(&bytes[parts[1].data.clone()]).unwrap();
        assert_eq!(v["model"], "pinned");
        assert_eq!(v["type"], "realtime");
        if original.contains("hello") {
            assert_eq!(v["instructions"], "hello");
        }
    }
    for invalid in [
        session.to_owned(),
        format!("{offer}{offer}"),
        format!("{offer}{session}{session}"),
        format!("{offer}{session}").replace("realtime", "transcription"),
    ] {
        assert!(multipart::realtime_call(body(&invalid), "test", "pinned").is_err());
    }
}

#[cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
#[test]
fn inline_edits_roundtrip_and_reject_lossy_parameters() {
    let a = spec("openai-image-edits");
    let g = spec("gemini-images");
    let request = json!({"model":"m","prompt":"make blue","images":[{"image_url":"data:image/png;base64,iVBORw0KGgo="}]});
    let wire = convert_json_request(a, g, &request, "fixed").unwrap();
    assert_eq!(
        wire["contents"][0]["parts"][0]["inlineData"]["data"],
        "iVBORw0KGgo="
    );
    assert_eq!(convert_json_request(g, a, &wire, "m").unwrap(), request);
    for (key, value) in [
        ("stream", json!(true)),
        ("n", json!(2)),
        ("mask", json!({"file_id":"x"})),
        (
            "images",
            json!([{"image_url":"https://example.com/input.png"}]),
        ),
    ] {
        let mut invalid = request.clone();
        invalid[key] = value;
        assert!(convert_json_request(a, g, &invalid, "m").is_err());
    }
    let reply = json!({"candidates":[{"content":wire["contents"][0]}]});
    assert_eq!(
        convert_json_response(g, a, &reply, &request, "m").unwrap()["data"][0]["b64_json"],
        "iVBORw0KGgo="
    );
    let speech = json!({"input":"test","voice":"alloy","response_format":"pcm"});
    assert!(
        convert_json_request(spec("openai-speech"), spec("gemini-speech"), &speech, "m").is_err()
    );
}
