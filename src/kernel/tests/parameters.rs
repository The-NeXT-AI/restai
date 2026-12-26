#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
use restai_kernel::protocol::{counting::*, operations::*, *};
use serde_json::{Value, json};

fn sample(source: &str, options: Value) -> Value {
    let mut v = match source {
        "openai" => json!({"model":"m","messages":[{"role":"user","content":"hi"}]}),
        "anthropic" => {
            json!({"model":"m","max_tokens":64,"messages":[{"role":"user","content":"hi"}]})
        }
        "gemini" => json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]}),
        _ => json!({"model":"m","input":"hi"}),
    };
    v.as_object_mut()
        .unwrap()
        .extend(options.as_object().unwrap().clone());
    v
}

fn convert(source: &str, target: &str, options: Value) -> restai_kernel::Result<Value> {
    let mut request = builtin_adapter(source)?.decode_request(sample(source, options))?;
    request.model = "m".to_owned();
    builtin_adapter(target)?.encode_request(&request)
}

#[test]
fn chat_responses_common_options_and_no_op_defaults() {
    let common = json!({"user":"uid","safety_identifier":"safe","prompt_cache_key":"customer","prompt_cache_options":{"mode":"explicit","ttl":"30m"},"prompt_cache_retention":"24h","store":false,"metadata":{"batch":"9"}});
    for tier in ["auto", "default", "flex", "scale", "priority", "fast"] {
        for (source, target, mut extras) in [
            (
                "openai",
                "openai-responses",
                json!({"logprobs":false,"top_logprobs":null,"logit_bias":{},"modalities":["text"],"audio":null,"prediction":null}),
            ),
            (
                "openai-responses",
                "openai",
                json!({"include":[],"truncation":"disabled","top_logprobs":0}),
            ),
        ] {
            extras
                .as_object_mut()
                .unwrap()
                .extend(common.as_object().unwrap().clone());
            extras["service_tier"] = json!(tier);
            let out = convert(source, target, extras).unwrap();
            for (key, value) in common.as_object().unwrap() {
                assert_eq!(&out[key], value, "{source} {key}");
            }
            assert_eq!(out["service_tier"], tier);
        }
    }
    let request=builtin_adapter("openai-responses").unwrap().decode_request(sample("openai-responses", json!({"user":"uid","safety_identifier":"safe","prompt_cache_key":"cohort","temperature":0.4,"top_p":0.7,"text":{"verbosity":"low"},"service_tier":"priority"}))).unwrap();
    let mut response = json!({"service_tier":"default"});
    ResponseContext::new("openai-responses", &request).apply(&mut response);
    assert_eq!(response["service_tier"], "default");
    assert_eq!(response["prompt_cache_key"], "cohort");
    assert_eq!(response["text"]["verbosity"], "low");
    assert_eq!(response["temperature"], 0.4);
    assert_eq!(response["safety_identifier"], "safe");
}

#[test]
fn state_cache_and_identity_are_never_downgraded() {
    for options in [
        json!({"store":true}),
        json!({"store":"false"}),
        json!({"service_tier":"free"}),
        json!({"prompt_cache_retention":"30m"}),
        json!({"prompt_cache_options":{"mode":"custom"}}),
        json!({"metadata":{"x":1}}),
        json!({"metadata":{"x":"x".repeat(513)}}),
        json!({"modalities":["text","audio"]}),
        json!({"logit_bias":{"1":1}}),
    ] {
        assert!(
            convert("openai", "openai-responses", options.clone()).is_err(),
            "{options}"
        );
    }
    for options in [
        json!({"prompt_cache_options":{"ttl":"12h"}}),
        json!({"prompt_cache_options":{"comparison_response_id":"resp_1"}}),
        json!({"prompt_cache_options":{"prewarm":true}}),
        json!({"truncation":"auto"}),
        json!({"include":["reasoning.encrypted_content"]}),
    ] {
        assert!(
            convert("openai-responses", "openai", options.clone()).is_err(),
            "{options}"
        );
    }
    for key in ["user", "prompt_cache_key", "safety_identifier"] {
        for target in ["gemini", "gemini-interactions", "anthropic"] {
            assert!(convert("openai", target, json!({key:"id"})).is_err());
        }
    }
}

#[test]
fn seed_penalties_and_top_k_have_checked_ranges_and_targets() {
    let g = convert(
        "openai",
        "gemini",
        json!({"seed":-5,"frequency_penalty":-0.25,"presence_penalty":1.5}),
    )
    .unwrap();
    assert_eq!(
        g["generationConfig"],
        json!({"seed":-5,"frequencyPenalty":-0.25,"presencePenalty":1.5})
    );
    let c = convert("gemini", "openai", g).unwrap();
    assert_eq!(c["presence_penalty"], 1.5);
    assert_eq!(c["frequency_penalty"], -0.25);
    assert_eq!(c["seed"], -5);
    assert_eq!(
        convert("openai", "gemini-interactions", json!({"seed":0})).unwrap()["generation_config"]["seed"],
        0
    );
    assert_eq!(
        convert("anthropic", "gemini", json!({"top_k":42})).unwrap()["generationConfig"]["topK"],
        42
    );
    assert_eq!(
        convert(
            "gemini",
            "anthropic",
            json!({"generationConfig":{"topK":12}})
        )
        .unwrap()["top_k"],
        12
    );
    for options in [
        json!({"seed":2147483648i64}),
        json!({"seed":1.5}),
        json!({"presence_penalty":-2.1}),
        json!({"frequency_penalty":"0"}),
    ] {
        assert!(convert("openai", "gemini", options).is_err());
    }
    assert!(
        convert(
            "openai",
            "anthropic",
            json!({"presence_penalty":0,"frequency_penalty":0.0})
        )
        .is_ok()
    );
    assert!(convert("openai", "anthropic", json!({"frequency_penalty":1})).is_err());
    assert!(convert("openai", "openai-responses", json!({"seed":1})).is_err());
    assert!(convert("anthropic", "gemini", json!({"top_k":0})).is_err());
}

#[test]
fn google_safety_labels_tier_cache_and_thoughts_roundtrip() {
    let options = json!({"safetySettings":[{"category":"HARM_CATEGORY_HARASSMENT","threshold":"BLOCK_LOW_AND_ABOVE"},{"category":"HARM_CATEGORY_JAILBREAK","threshold":"OFF"}],"labels":{"batch":"abc-1"},"serviceTier":"flex","cacheControl":{"mode":"OFF"},"generationConfig":{"seed":14,"thinkingConfig":{"thinkingLevel":"XHIGH","includeThoughts":true}}});
    let inter = convert("gemini", "gemini-interactions", options.clone()).unwrap();
    assert_eq!(
        inter["safety_settings"],
        json!([{"type":"harassment","threshold":"block_low_and_above"},{"type":"jailbreak","threshold":"off"}])
    );
    assert_eq!(inter["cache_control"], json!({"mode":"off"}));
    assert_eq!(inter["service_tier"], "flex");
    assert_eq!(
        inter["generation_config"],
        json!({"thinking_level":"xhigh","thinking_summaries":"auto","seed":14})
    );
    let g = convert("gemini-interactions", "gemini", inter).unwrap();
    for (k, v) in options.as_object().unwrap() {
        assert_eq!(&g[k], v, "{k}");
    }
    let g=convert("gemini-interactions","gemini",json!({"safety_settings":[{"type":"hate_speech","threshold":"block_only_high","method":"probability"}],"cache_control":"off","generation_config":{"thinking_summaries":"none"}})).unwrap();
    assert_eq!(
        g["generationConfig"]["thinkingConfig"]["includeThoughts"],
        false
    );
    assert_eq!(g["cacheControl"]["mode"], "OFF");
    assert_eq!(g["safetySettings"][0]["threshold"], "BLOCK_ONLY_HIGH");
}

#[test]
fn non_equivalent_safety_controls_fail_closed() {
    for value in [
        json!({"safety_settings":[{"type":"harassment","threshold":"off","method":"severity"}]}),
        json!({"safety_settings":[{"type":"unknown","threshold":"off"}]}),
        json!({"safety_settings":[{"type":"harassment","threshold":"off"},{"type":"harassment","threshold":"block_only_high"}]}),
        json!({"labels":{"BAD":"x"}}),
        json!({"service_tier":"auto"}),
        json!({"cache_control":{"mode":"disabled"}}),
        json!({"generation_config":{"thinking_summaries":"always"}}),
    ] {
        assert!(
            convert("gemini-interactions", "gemini", value.clone()).is_err(),
            "{value}"
        );
    }
    for target in ["gemini-interactions", "openai", "anthropic"] {
        assert!(convert("gemini",target,json!({"safetySettings":[{"category":"HARM_CATEGORY_HATE_SPEECH","threshold":"BLOCK_NONE"}]})).is_err());
    }
    assert!(
        convert(
            "gemini",
            "gemini-interactions",
            json!({"generationConfig":{"thinkingConfig":{"thinkingBudget":128}}})
        )
        .is_err()
    );
}
#[test]
fn responses_google_summary_and_text_format() {
    for level in ["minimal", "low", "medium", "high", "xhigh"] {
        let r = convert(
            "gemini-interactions",
            "openai-responses",
            json!({"generation_config":{"thinking_level":level,"thinking_summaries":"auto"}}),
        )
        .unwrap();
        assert_eq!(r["reasoning"], json!({"effort":level,"summary":"auto"}));
        let i = convert("openai-responses", "gemini-interactions", r).unwrap();
        assert_eq!(
            i["generation_config"],
            json!({"thinking_level":level,"thinking_summaries":"auto"})
        );
    }
    let schema = json!({"type":"object","properties":{"ok":{"type":"boolean"}}});
    let i=convert("gemini","gemini-interactions",json!({"generationConfig":{"responseFormat":{"text":{"mimeType":"APPLICATION_JSON","schema":schema}}}})).unwrap();
    assert_eq!(i["response_format"]["schema"], schema);
    let g = convert(
        "gemini-interactions",
        "gemini",
        json!({"response_format":[i["response_format"]]}),
    )
    .unwrap();
    assert_eq!(g["generationConfig"]["responseJsonSchema"], schema);
    let c = convert(
        "gemini-interactions",
        "openai",
        json!({"response_mime_type":"application/json","response_modalities":["text"]}),
    )
    .unwrap();
    assert_eq!(c["response_format"]["type"], "json_object");
    assert!(convert("gemini","openai",json!({"generationConfig":{"responseFormat":{"text":{"mimeType":"TEXT_PLAIN"}},"responseMimeType":"application/json"}})).is_err());
    assert!(
        convert(
            "gemini",
            "openai",
            json!({"generationConfig":{"responseModalities":["IMAGE"]}})
        )
        .is_err()
    );
}
#[test]
fn count_requests_drop_generation_only_options() {
    let counted=upstream_request(CountProtocol::Openai,&sample("openai",json!({"seed":1,"safety_identifier":"id","service_tier":"fast","prompt_cache_key":"private","frequency_penalty":0.4})),"anthropic","m").unwrap();
    assert_eq!(
        counted,
        json!({"model":"m","messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}]})
    );
}
fn spec(name: &str) -> Spec {
    specs().into_iter().find(|s| s.name == name).unwrap()
}

#[test]
fn sdk_base64_is_ordered_little_endian_float32() {
    let o = spec("openai-embeddings");
    for name in ["cohere-embeddings", "dashscope-embeddings"] {
        let upstream = spec(name);
        let mut req = json!({"input":["a","b"],"encoding_format":"base64"});
        if name == "cohere-embeddings" {
            req["input_type"] = json!("search_query");
        }
        let converted = convert_json_request(o, upstream, &req, "text-embedding-v4").unwrap();
        assert!(converted.get("encoding_format").is_none());
        let data = if name == "cohere-embeddings" {
            json!({"embeddings":{"float":[[1.0,-2.0],[0.5,0.0]]},"meta":{"billed_units":{"input_tokens":3}}})
        } else {
            json!({"output":{"embeddings":[{"index":1,"embedding":[0.5,0.0]},{"index":0,"embedding":[1.0,-2.0]}]},"usage":{"input_tokens":3}})
        };
        let out = convert_json_response(upstream, o, &data, &req, "m").unwrap();
        assert_eq!(out["data"][0]["embedding"], "AACAPwAAAMA=");
        assert_eq!(out["data"][1]["embedding"], "AAAAPwAAAAA=");
        assert_eq!(out["usage"]["total_tokens"], 3);
        req["dimensions"] = json!(3);
        assert!(convert_json_response(upstream, o, &data, &req, "m").is_err());
    }
}
#[test]
fn cohere_model_dimensions_and_invalid_vectors() {
    let o = spec("openai-embeddings");
    let c = spec("cohere-embeddings");
    let req = json!({"input":"a","input_type":"classification","dimensions":768});
    assert_eq!(
        convert_json_request(o, c, &req, "embed-v5.0-fast").unwrap()["output_dimension"],
        768
    );
    for model in ["embed-v4.0", "embed-english-v3.0"] {
        assert!(convert_json_request(o, c, &req, model).is_err());
    }
    for vecs in [
        json!([]),
        json!([[1.0], [2.0]]),
        json!([["x"]]),
        json!([[1e60]]),
        json!([[]]),
    ] {
        let data = json!({"embeddings":{"float":vecs},"meta":{"billed_units":{"input_tokens":1}}});
        assert!(
            convert_json_response(
                c,
                o,
                &data,
                &json!({"input":"a","encoding_format":"base64"}),
                "m"
            )
            .is_err()
        );
    }
}
fn probabilities() -> Value {
    json!([{"token":"A","bytes":[65],"logprob":-0.1,"top_logprobs":[{"token":"B","bytes":[66],"logprob":-4.25}]}])
}

#[test]
fn selected_token_and_alternatives_roundtrip_in_json() {
    for n in [0, 1, 20] {
        let r = convert(
            "openai",
            "openai-responses",
            json!({"logprobs":true,"top_logprobs":n}),
        )
        .unwrap();
        assert_eq!(r["include"], json!(["message.output_text.logprobs"]));
        assert_eq!(r["top_logprobs"], n);
        let c = convert("openai-responses", "openai", r).unwrap();
        assert_eq!(c["logprobs"], true);
        assert_eq!(c["top_logprobs"], n);
    }
    assert!(
        convert(
            "openai",
            "openai-responses",
            json!({"logprobs":true,"top_logprobs":21})
        )
        .is_err()
    );
    assert!(convert("openai", "anthropic", json!({"logprobs":true})).is_err());
    let c = builtin_adapter("openai").unwrap();
    let r = builtin_adapter("openai-responses").unwrap();
    let answer=c.decode_response(json!({"id":"id","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"A"},"logprobs":{"content":probabilities(),"refusal":null},"finish_reason":"stop"}]})).unwrap();
    let wire = r.encode_response(&answer).unwrap();
    assert_eq!(wire["output"][0]["content"][0]["logprobs"], probabilities());
    let roundtrip = c
        .encode_response(&r.decode_response(wire.clone()).unwrap())
        .unwrap();
    assert_eq!(
        roundtrip["choices"][0]["logprobs"]["content"],
        probabilities()
    );
    let mut bad = wire;
    bad["output"][0]["content"][0]["logprobs"][0]["bytes"] = json!([256]);
    assert!(r.decode_response(bad).is_err());
}

#[test]
fn streaming_token_probabilities_are_bound_to_text_and_checked_against_done() {
    let c = builtin_adapter("openai").unwrap();
    let r = builtin_adapter("openai-responses").unwrap();
    let probs = probabilities().as_array().unwrap().clone();
    let mut events = Vec::new();
    let mut enc = r.stream_encoder_at("m", true, 1 << 20, 100);
    for d in [
        Delta::Start {
            id: "id".into(),
            model: "m".into(),
            usage: Usage::default(),
        },
        Delta::TextWithLogprobs {
            text: "A".into(),
            logprobs: probs.clone(),
        },
        Delta::TextWithLogprobs {
            text: "A".into(),
            logprobs: probs.clone(),
        },
        Delta::Finish(StopReason::Stop),
        Delta::End,
    ] {
        events.extend(enc.encode(d).unwrap());
    }
    let mut dec = r.stream_decoder(1 << 20);
    let mut chat = c.stream_encoder_at("m", true, 1 << 20, 100);
    let mut back = c.stream_decoder(1 << 20);
    let mut count = 0;
    for event in events.clone() {
        let v: Value = serde_json::from_slice(&event.data).unwrap();
        match event.event.as_deref().unwrap() {
            "response.output_text.delta" => assert_eq!(v["logprobs"], probabilities()),
            "response.output_text.done" => assert_eq!(v["logprobs"].as_array().unwrap().len(), 2),
            "response.completed" => assert_eq!(
                v["response"]["output"][0]["content"][0]["logprobs"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            ),
            _ => {}
        }
        for e in dec.transcode(event, chat.as_mut()).unwrap() {
            for d in back.decode(e).unwrap() {
                if let Delta::TextWithLogprobs { text, logprobs } = d {
                    assert_eq!(text, "A");
                    assert_eq!(logprobs, probs);
                    count += 1;
                }
            }
        }
    }
    assert_eq!(count, 2);
    assert!(dec.finish().unwrap().is_empty());
    assert!(back.finish().unwrap().is_empty());
    let mut dec = r.stream_decoder(1 << 20);
    for mut e in events {
        if e.event.as_deref() == Some("response.output_text.done") {
            let mut v: Value = serde_json::from_slice(&e.data).unwrap();
            v["logprobs"][0]["token"] = json!("B");
            e = restai_kernel::sse::Event::json(Some("response.output_text.done"), &v).unwrap();
            assert!(dec.decode(e).is_err());
            return;
        }
        dec.decode(e).unwrap();
    }
    panic!("missing text.done");
}

#[test]
fn anthropic_user_metadata_and_auto_tier_preserve_identity() {
    let options = json!({"metadata":{"user_id":"opaque-7"},"service_tier":"auto"});
    let chat = convert("anthropic", "openai", options.clone()).unwrap();
    assert_eq!(chat["metadata"], options["metadata"]);
    assert_eq!(chat["service_tier"], "auto");
    let messages = convert("openai", "anthropic", chat).unwrap();
    assert_eq!(messages["metadata"], options["metadata"]);
    assert_eq!(messages["service_tier"], "auto");
    assert!(convert("openai", "anthropic", json!({"metadata":{"trace":"1"}})).is_err());
    assert_eq!(
        convert(
            "anthropic",
            "openai",
            json!({"service_tier":"standard_only"})
        )
        .unwrap()["service_tier"],
        "default"
    );
    assert!(convert("anthropic", "openai", json!({"service_tier":"bogus"})).is_err());
    assert_eq!(
        convert("openai", "gemini", json!({"store":false})).unwrap()["store"],
        false
    );
}
#[test]
fn exact_image_geometry_background_mime_and_prompt_order() {
    let g = spec("gemini-images");
    let o = spec("openai-images");
    let e = spec("openai-image-edits");
    let model = "gemini-nano-banana-3";
    let defaults = json!({"prompt":"test","size":"1024x1024","quality":"auto","stream":false,"moderation":"auto","partial_images":0,"output_format":"jpeg","background":"auto"});
    let image = convert_json_request(o, g, &defaults, model).unwrap();
    assert_eq!(
        image["generationConfig"]["responseFormat"]["image"],
        json!({"imageSize":"IMAGE_SIZE_ONE_K","aspectRatio":"ASPECT_RATIO_ONE_BY_ONE","mimeType":"IMAGE_JPEG","delivery":"INLINE"})
    );
    let back = convert_json_request(g, o, &image, "gpt-image-2.6-flare").unwrap();
    assert_eq!(back["size"], "1024x1024");
    assert_eq!(back["output_format"], "jpeg");
    let mut edit = json!({"prompt":"draw","images":[{"image_url":"data:image/png;base64,iVBORw0KGgo="}],"background":"transparent","output_format":"png","size":"1024x1024","store":false});
    let mut wire = convert_json_request(e, g, &edit, model).unwrap();
    assert_eq!(
        wire["generationConfig"]["imageConfig"],
        json!({"imageSize":"1K","aspectRatio":"1:1","background":"TRANSPARENT"})
    );
    wire["contents"][0]["parts"]
        .as_array_mut()
        .unwrap()
        .reverse();
    let back = convert_json_request(g, e, &wire, "gpt-image-2.6-flare").unwrap();
    for key in ["images", "prompt", "background", "size"] {
        assert_eq!(back[key], edit[key]);
    }
    edit["output_format"] = json!("jpeg");
    assert!(convert_json_request(e, g, &edit, model).is_err());
    assert!(convert_json_request(o, g, &defaults, "unknown-model").is_err());
    let raw = json!({"data":[{"b64_json":"YWJj"}],"output_format":"jpeg"});
    let reply = convert_json_response(o, g, &raw, &image, "m").unwrap();
    assert_eq!(
        reply["candidates"][0]["content"]["parts"][0]["inlineData"]["mimeType"],
        "image/jpeg"
    );
    assert!(convert_json_response(g, o, &reply, &json!({"output_format":"png"}), "m").is_err());
}
#[test]
fn modern_tts_voice_style_and_wav_are_not_treated_as_raw_pcm() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let g = spec("gemini-speech");
    let o = spec("openai-speech");
    let request =
        json!({"voice":"Kore","input":"test","response_format":"pcm","instructions":"cheerful"});
    let mut gemini = convert_json_request(o, g, &request, "gemini-3.8-flash-tts").unwrap();
    assert_eq!(
        gemini["contents"][0]["parts"][0]["speechMetadata"]["style"],
        "cheerful"
    );
    assert_eq!(
        gemini["generationConfig"]["speechConfig"]["voiceConfig"]["voice"],
        "Kore"
    );
    assert_eq!(
        gemini["generationConfig"]["responseFormat"]["audio"]["mimeType"],
        "AUDIO_L16"
    );
    let out = convert_json_request(g, o, &gemini, "gpt-4o-mini-tts").unwrap();
    assert_eq!(out["instructions"], "cheerful");
    assert_eq!(out["response_format"], "pcm");
    gemini["generationConfig"]
        .as_object_mut()
        .unwrap()
        .remove("responseFormat");
    assert_eq!(
        convert_json_request(g, o, &gemini, "gpt-4o-mini-tts").unwrap()["response_format"],
        "wav"
    );
    let mut file = speech_ws::wav_header(4, 24000).unwrap().to_vec();
    file.extend([1, 0, 2, 0]);
    let audio = json!({"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"audio/wav","data":STANDARD.encode(&file)}}]}}]});
    assert_eq!(speech_bytes(&audio, 48, true).unwrap(), file);
    assert_eq!(speech_bytes(&audio, 48, false).unwrap(), [1, 0, 2, 0]);
    assert!(speech_bytes(&audio, 47, true).is_err());
    let bad = json!({"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"audio/wav","data":"AQACAA=="}}]}}]});
    assert!(speech_bytes(&bad, 48, true).is_err());
}
#[test]
fn metered_sampling_does_not_enable_unpriced_tiers() {
    use restai_kernel::json::Ref;
    let mut request = sample(
        "openai",
        json!({"max_tokens":20,"seed":4,"logprobs":true,"top_logprobs":3,"frequency_penalty":0.5,"metadata":{"job":"a"},"safety_identifier":"user-1","modalities":["text"],"stream":true,"stream_options":{"include_usage":true,"include_obfuscation":false}}),
    );
    inspect_metered("openai", Ref::Compat(&request), true, "m").unwrap();
    request["service_tier"] = json!("priority");
    assert!(inspect_metered("openai", Ref::Compat(&request), true, "m").is_err());
    request.as_object_mut().unwrap().remove("service_tier");
    request["stream_options"]["include_usage"] = json!(false);
    assert!(inspect_metered("openai", Ref::Compat(&request), true, "m").is_err());
}

#[test]
fn moderated_requests_and_actual_tier_survive_json_and_sse() {
    let moderation = json!({"model":"omni-moderation-latest","policy":{"input":{"mode":"block"},"output":{"mode":"score"}}});
    for (source, target) in [
        ("openai", "openai-responses"),
        ("openai-responses", "openai"),
    ] {
        let request = convert(
            source,
            target,
            json!({"moderation":moderation,"service_tier":"fast"}),
        )
        .unwrap();
        assert_eq!(request["moderation"], moderation);
        assert_eq!(request["service_tier"], "fast");
    }
    assert!(convert("openai", "anthropic", json!({"moderation":moderation})).is_err());
    assert!(
        convert(
            "openai",
            "openai-responses",
            json!({"moderation":{"model":"m","policy":{"input":{"mode":"ignore"}}}})
        )
        .is_err()
    );
    let c = builtin_adapter("openai").unwrap();
    let r = builtin_adapter("openai-responses").unwrap();
    let score = json!({"type":"moderation_result","model":"m","categories":{"violence":false},"category_scores":{"violence":0.01},"flagged":false});
    let error = json!({"type":"error","code":"temporarily_unavailable","message":"retry"});
    let results =
        json!({"input":{"type":"moderation_results","model":"m","results":[score]},"output":error});
    let wire = json!({"id":"chat","model":"m","choices":[{"index":0,"message":{"content":"hi","role":"assistant"},"finish_reason":"stop"}],"service_tier":"priority","moderation":results});
    let response = r
        .encode_response(&c.decode_response(wire.clone()).unwrap())
        .unwrap();
    assert_eq!(response["service_tier"], "priority");
    assert_eq!(
        response["moderation"],
        json!({"input":score,"output":error})
    );
    let chat = c
        .encode_response(&r.decode_response(response).unwrap())
        .unwrap();
    assert_eq!(chat["moderation"], results);
    assert_eq!(chat["service_tier"], "priority");
    let mut bad = wire;
    bad["moderation"]["input"]["results"] = json!([score, score]);
    assert!(c.decode_response(bad).is_err());

    let mut from_chat = c.stream_decoder(1 << 20);
    let mut to_responses = r.stream_encoder_at("m", true, 1 << 20, 100);
    let mut from_responses = r.stream_decoder(1 << 20);
    let mut to_chat = c.stream_encoder_at("m", true, 1 << 20, 100);
    let mut received = Vec::new();
    use restai_kernel::sse::Event;
    for event in [
        Event::json(None,&json!({"id":"c","model":"m","service_tier":"priority","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]})).unwrap(),
        Event::json(None,&json!({"id":"c","model":"m","moderation":results,"choices":[]})).unwrap(),
        Event::data("[DONE]"),
    ]{
        for e in from_chat.transcode(event,to_responses.as_mut()).unwrap(){
            for out in from_responses.transcode(e,to_chat.as_mut()).unwrap(){
                if out.data!="[DONE]"{
                    received.push(serde_json::from_slice::<Value>(&out.data).unwrap());
                }
            }
        }
    }
    assert!(received.iter().any(|v| v["moderation"] == results));
    assert!(
        received
            .iter()
            .any(|v| v["service_tier"] == "priority" && v["choices"][0]["finish_reason"] == "stop")
    );
}

#[test]
fn google_proto_names_only_change_wire_fields() {
    use restai_kernel::json::Ref;
    let schema = json!({"type":"object","properties":{"top_p":{"type":"string"},"inline_data":{"type":"integer"}}});
    let body = json!({
        "contents":[{"role":"user","parts":[{"text":"hello"}]}],
        "system_instruction":{"parts":[{"text":"system"}]},
        "generation_config":{"max_output_tokens":128,"top_p":0.5,"top_k":5,
            "response_format":{"text":{"mime_type":"APPLICATION_JSON","schema":schema}},
            "thinking_config":{"include_thoughts":true,"thinking_level":"LOW"}},
        "tools":[{"function_declarations":[{"name":"test","parameters_json_schema":schema}]}],
        "tool_config":{"function_calling_config":{"mode":"ANY","allowed_function_names":["test"]}},
        "labels":{"top_p":"untouched"}
    });
    let adapter = builtin_adapter("gemini").unwrap();
    let mut bytes = serde_json::to_vec(&body).unwrap();
    let (_, request) = adapter
        .decode_request_buffer(&mut bytes, "/v1beta/models/m:generateContent")
        .unwrap();
    assert_eq!(request.top_p, Some(0.5));
    assert_eq!(request.max_tokens, Some(128));
    assert_eq!(request.tools[0].parameters, schema);
    let wire = adapter.encode_request(&request).unwrap();
    assert_eq!(wire["generationConfig"]["responseJsonSchema"], schema);
    assert_eq!(wire["labels"]["top_p"], "untouched");
    let duplicate = json!({"generation_config":{"topP":0.5,"top_p":0.5}});
    assert!(convert("gemini", "openai", duplicate).is_err());
    let call = json!({"contents":[
        {"role":"model","parts":[{"function_call":{"id":"a","name":"test","args":{"file_uri":"value","top_p":1}}}]},
        {"role":"user","parts":[{"function_response":{"id":"a","name":"test","response":{"top_p":2}}}]}
    ]});
    let back = adapter
        .encode_request(&adapter.decode_request(call).unwrap())
        .unwrap();
    assert_eq!(
        back["contents"][0]["parts"][0]["functionCall"]["args"]["top_p"],
        1
    );
    assert_eq!(
        back["contents"][1]["parts"][0]["functionResponse"]["response"]["top_p"],
        2
    );
    let metered = sample(
        "gemini",
        json!({"generation_config":{"max_output_tokens":80}}),
    );
    assert_eq!(
        inspect_metered("gemini", Ref::Compat(&metered), false, "m")
            .unwrap()
            .output_cap,
        Some(80)
    );
}

#[test]
fn count_wrapper_alias_checks_model_ownership_and_duplicates() {
    use restai_kernel::json::Ref;
    let endpoint = CountEndpoint::parse("/v1beta/models/m:countTokens")
        .unwrap()
        .unwrap();
    let mut body = json!({"generate_content_request":{"model":"models/m","contents":[{"parts":[{"text":"hi"}]}]}});
    assert_eq!(endpoint.request_model(&body).unwrap(), "m");
    let upstream = upstream_request(CountProtocol::Gemini, &body, "openai", "other").unwrap();
    assert_eq!(upstream["input"][0]["content"][0]["text"], "hi");
    body["generate_content_request"]["model"] = json!("models/other");
    assert!(endpoint.request_model(&body).is_err());
    body["generate_content_request"]["contents"][0]["parts"][0] =
        json!({"file_data":{"file_uri":"files/private"}});
    assert!(media::reject_shared_references(Ref::Compat(&body)).is_err());
    assert!(
        endpoint
            .request_model(&json!({"generateContentRequest":{},"generate_content_request":{}}))
            .is_err()
    );
    assert!(
        media::reject_shared_references(Ref::Compat(
            &json!({"conversation":null,"previous_response_id":null})
        ))
        .is_ok()
    );
}

#[test]
fn shared_cache_boundaries_survive_without_concatenating_parts() {
    let cache = json!({"mode":"explicit","ttl":"30m"});
    let parts = json!([{"type":"text","text":"one","prompt_cache_breakpoint":cache},
        {"type":"text","text":"two"},{"type":"text","text":"three","prompt_cache_breakpoint":{}}]);
    let req = json!({"messages":[{"role":"user","content":parts}],"prompt_cache_options":{"mode":"explicit"}});
    let responses = convert("openai", "openai-responses", req.clone()).unwrap();
    let mapped = &responses["input"][0]["content"];
    assert_eq!(mapped[0]["prompt_cache_breakpoint"], cache);
    assert!(mapped[1].get("prompt_cache_breakpoint").is_none());
    assert_eq!(
        mapped[2]["prompt_cache_breakpoint"],
        json!({"mode":"explicit"})
    );
    let back = convert("openai-responses", "openai", responses).unwrap();
    assert_eq!(back["messages"][0]["content"][0], parts[0]);
    assert_eq!(back["messages"][0]["content"][1], parts[1]);
    assert!(convert("openai", "anthropic", req.clone()).is_err());
    let counted = upstream_request(
        CountProtocol::Openai,
        &sample("openai", req.clone()),
        "anthropic",
        "m",
    )
    .unwrap();
    assert!(!counted.to_string().contains("prompt_cache"));
    for bad in [
        json!({"mode":"implicit"}),
        json!({"ttl":"5m"}),
        json!({"x":1}),
    ] {
        let mut invalid = req.clone();
        invalid["messages"][0]["content"][0]["prompt_cache_breakpoint"] = bad;
        assert!(convert("openai", "openai-responses", invalid).is_err());
    }
}

#[test]
fn chat_replay_refusal_and_history_metadata_are_not_prompt_text() {
    let resp=convert("openai","openai-responses",json!({"messages":[
        {"role":"assistant","content":null,"refusal":"cannot","audio":null},
        {"role":"user","content":"go","name":null}],"web_search_options":null,"logit_bias":{"2":0,"3":0.0}})).unwrap();
    assert_eq!(
        resp["input"][0]["content"][0],
        json!({"type":"refusal","refusal":"cannot"})
    );
    let chat=convert("openai-responses","openai",json!({
        "input":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"A",
            "logprobs":[{"token":"A","logprob":-1.0,"top_logprobs":[]}]}]}],
        "conversation":null,"previous_response_id":null,"prompt":null,"tools":null,"max_tool_calls":2})).unwrap();
    assert_eq!(chat["messages"][0]["content"], "A");
    assert!(!chat.to_string().contains("logprob"));
    for v in [
        json!({"logit_bias":{"-2":0}}),
        json!({"logit_bias":{"1":true}}),
        json!({"web_search_options":{}}),
        json!({"messages":[{"role":"user","content":"x","refusal":"no"}]}),
    ] {
        assert!(convert("openai", "openai-responses", v).is_err());
    }
    for v in [
        json!({"max_tool_calls":0}),
        json!({"max_tool_calls":1,"tools":[{"type":"web_search"}]}),
        json!({"prompt":{"id":"secret"}}),
    ] {
        assert!(convert("openai-responses", "openai", v).is_err());
    }
}

#[test]
fn portable_summaries_standard_tiers_and_disabled_tool_choice() {
    for summary in ["summary", "generate_summary"] {
        let body = convert(
            "openai-responses",
            "anthropic",
            json!({"reasoning":{summary:"auto","context":"auto","effort":"high"}}),
        )
        .unwrap();
        assert_eq!(
            body["thinking"],
            json!({"type":"adaptive","display":"summarized"})
        );
        assert_eq!(body["output_config"]["effort"], "high");
    }
    for display in ["summarized", "omitted"] {
        let body = convert(
            "anthropic",
            "openai-responses",
            json!({"thinking":{"type":"adaptive","display":display}}),
        )
        .unwrap();
        assert_eq!(
            body["reasoning"]["summary"].as_str(),
            (display == "summarized").then_some("auto")
        );
    }
    for options in [
        json!({"summary":"detailed"}),
        json!({"context":"all_turns"}),
        json!({"generate_summary":"auto","summary":"auto"}),
    ] {
        assert!(
            convert(
                "openai-responses",
                "anthropic",
                json!({"reasoning":options})
            )
            .is_err()
        );
    }
    let targets = [
        ("openai", "service_tier", "default"),
        ("openai-responses", "service_tier", "default"),
        ("anthropic", "service_tier", "standard_only"),
        ("gemini", "serviceTier", "standard"),
        ("gemini-interactions", "service_tier", "standard"),
    ];
    for (source, key, tier) in targets {
        for (target, out_key, out_tier) in targets {
            let wire = convert(source, target, json!({key:tier})).unwrap();
            assert_eq!(wire[out_key], out_tier, "{source} to {target}");
        }
    }
    for target in ["gemini", "gemini-interactions"] {
        let v = json!({"parallel_tool_calls":false,"tool_choice":"none","tools":[{"type":"function","function":{"name":"test"}}]});
        assert!(convert("openai", target, v).is_ok());
    }
}

#[test]
fn custom_image_pixels_use_exact_model_table_in_both_formats() {
    let o = spec("openai-images");
    let g = spec("gemini-images");
    for (model, size) in [
        ("gemini-nano-banana-3", "2048x2048"),
        ("gemini-nano-banana-3", "1664x2496"),
        ("gemini-3.1-flash-image", "1376x768"),
        ("gemini-nano-banana-2.1", "2304x1856"),
    ] {
        for mime in [Value::Null, json!("jpeg")] {
            let mut wire = convert_json_request(
                o,
                g,
                &json!({"prompt":"hi","size":size,"output_format":mime,"store":false}),
                model,
            )
            .unwrap();
            if size != "2048x2048" {
                assert!(convert_json_request(g, o, &wire, "gpt-image-2.6-flare").is_err());
                wire["model"] = json!(model);
            }
            let reverse = convert_json_request(g, o, &wire, "gpt-image-2.6-flare").unwrap();
            assert_eq!(reverse["size"], size);
            assert!(convert_json_request(g, o, &wire, "gpt-image-1").is_err());
        }
    }
    for size in ["", "8192x8192", "1536x1024", "1376x768"] {
        assert!(
            convert_json_request(
                o,
                g,
                &json!({"prompt":"hi","size":size}),
                "gemini-nano-banana-3"
            )
            .is_err()
        );
    }
}

#[test]
fn explicit_defaults_and_deprecated_schema_are_checked() {
    let chat=convert("gemini","openai",json!({"generation_config":{"_responseJsonSchema":{"type":"object"},
        "response_mime_type":"application/json","enable_affective_dialog":false,"enable_enhanced_civic_answers":false,
        "media_resolution":"MEDIA_RESOLUTION_HIGH"},"tool_config":{"function_calling_config":{"mode":"MODE_UNSPECIFIED"}}})).unwrap();
    assert_eq!(chat["response_format"]["type"], "json_schema");
    assert_eq!(chat["tool_choice"], "auto");
    for options in [
        json!({"generationConfig":{"enableAffectiveDialog":true}}),
        json!({"generationConfig":{"responseJsonSchema":{},"_responseJsonSchema":{}}}),
    ] {
        assert!(convert("gemini", "openai", options).is_err());
    }
    for target in ["anthropic", "openai", "openai-responses"] {
        let wire = convert(
            "gemini-interactions",
            target,
            json!({"stream":true,"generation_config":{"stream_function_call_arguments":true}}),
        )
        .unwrap();
        assert_eq!(wire["stream"], true);
        assert!(!wire.to_string().contains("stream_function_call_arguments"));
    }
    assert!(
        convert(
            "anthropic",
            "openai",
            json!({"speed":"standard","container":null,"diagnostics":null,"inference_geo":null})
        )
        .is_ok()
    );
    assert!(convert("anthropic", "openai", json!({"speed":"fast"})).is_err());
    assert!(convert("openai-responses","openai",json!({"image":{"context_compression":"auto"},"context_management":null,"storage_routing":null})).is_ok());
    assert!(
        convert(
            "openai-responses",
            "openai",
            json!({"image":{"context_compression":"enabled"}})
        )
        .is_err()
    );
}
