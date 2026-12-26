#![cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
use base64::{Engine, engine::general_purpose::STANDARD};
use restai_kernel::protocol::realtime::{audio::*, *};
use serde_json::{Value, json};
fn bridge(c: Protocol, u: Protocol) -> RealtimeBridge {
    RealtimeBridge::new(c, u, "model", "s", 1 << 20, false).unwrap()
}
fn oa() -> RealtimeBridge {
    let mut b = bridge(Protocol::OpenaiRealtime, Protocol::GeminiLive);
    b.client(json!({"type":"session.update","session":{"output_modalities":["text"]}}))
        .unwrap();
    b.server(json!({"setupComplete":{}})).unwrap();
    b
}
fn gg() -> RealtimeBridge {
    let mut b = bridge(Protocol::GeminiLive, Protocol::OpenaiRealtime);
    b.client(json!({"setup":{"model":"models/model","realtimeInputConfig":{"automaticActivityDetection":{"disabled":true}}}})).unwrap();
    b.server(json!({"type":"session.updated","session":{}}))
        .unwrap();
    b
}
fn gu() -> Value {
    json!({"promptTokenCount":2,"responseTokenCount":3,"totalTokenCount":5,"promptTokensDetails":[{"modality":"TEXT","tokenCount":2}],"responseTokensDetails":[{"modality":"TEXT","tokenCount":3}]})
}
fn ou() -> Value {
    json!({"input_tokens":2,"output_tokens":3,"total_tokens":5,"input_token_details":{"text_tokens":2,"audio_tokens":0,"cached_tokens":0},"output_token_details":{"text_tokens":3,"audio_tokens":0}})
}
#[test]
fn native_bypass_and_response_pair_rejection() {
    for p in Protocol::all() {
        let mut b = bridge(p, p);
        let v = json!({"unknown":"native"});
        assert!(!b.converted());
        assert_eq!(b.client(v.clone()).unwrap().upstream, vec![v.clone()]);
        assert_eq!(b.server(v.clone()).unwrap().downstream, vec![v]);
    }
    assert!(
        RealtimeBridge::new(
            Protocol::OpenaiResponsesWs,
            Protocol::GeminiLive,
            "m",
            "s",
            999,
            false
        )
        .is_err()
    );
}
#[test]
fn setup_queue_model_binding_and_ack() {
    let mut b = bridge(Protocol::OpenaiRealtime, Protocol::GeminiLive);
    assert_eq!(b.initial().unwrap()[0]["type"], "session.created");
    let q = b.client(json!({"type":"response.create"})).unwrap();
    assert!(q.downstream.is_empty());
    assert_eq!(q.upstream[0]["setup"]["model"], "models/model");
    let ack = b.server(json!({"setupComplete":{}})).unwrap();
    assert_eq!(ack.downstream[0]["type"], "session.updated");
    assert_eq!(ack.downstream[1]["type"], "response.created");
    assert_eq!(ack.upstream[0]["clientContent"]["turnComplete"], true);
    assert!(
        b.client(json!({"type":"session.update","session":{"model":"other"}}))
            .is_err()
    );
    assert!(b.server(json!({"setupComplete":{}})).is_err());
}
#[test]
fn openai_text_terminal_uses_only_same_frame_usage() {
    let mut b = oa();
    b.client(json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}})).unwrap();
    b.client(json!({"type":"response.create"})).unwrap();
    assert!(
        b.server(json!({"usageMetadata":gu()}))
            .unwrap()
            .downstream
            .is_empty()
    );
    let delta = b
        .server(json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"text":"hello"}]}}}))
        .unwrap();
    assert!(delta.downstream.iter().any(|v| v["delta"] == "hello"));
    let end = b
        .server(json!({"serverContent":{"turnComplete":true}}))
        .unwrap();
    let done = end.downstream.last().unwrap();
    assert_eq!(done["type"], "response.done");
    assert!(done["response"]["usage"].is_null());
    assert_eq!(done["response"]["output"][0]["content"][0]["text"], "hello");
    assert!(
        b.server(json!({"usageMetadata":gu()}))
            .unwrap()
            .downstream
            .is_empty()
    );
    assert!(
        b.server(json!({"serverContent":{"turnComplete":true},"usageMetadata":gu()}))
            .unwrap()
            .downstream
            .is_empty()
    );
}
#[test]
fn gemini_text_round_trip() {
    let mut b = gg();
    let r=b.client(json!({"clientContent":{"turns":[{"role":"user","parts":[{"text":"hi"}]}],"turnComplete":true}})).unwrap();
    assert_eq!(r.upstream[0]["type"], "conversation.item.create");
    assert_eq!(r.upstream[1]["type"], "response.create");
    b.server(json!({"type":"response.created","response":{"id":"r"}}))
        .unwrap();
    assert_eq!(
        b.server(json!({"type":"response.output_text.delta","delta":"hello"}))
            .unwrap()
            .downstream[0]["serverContent"]["modelTurn"]["parts"][0]["text"],
        "hello"
    );
    let done = b
        .server(
            json!({"type":"response.done","response":{"id":"r","status":"completed","usage":ou()}}),
        )
        .unwrap();
    assert_eq!(done.downstream[0]["usageMetadata"]["totalTokenCount"], 5);
    assert_eq!(done.downstream[0]["serverContent"]["turnComplete"], true);
    assert_eq!(
        done.downstream[0]["serverContent"]["interactionStatus"],
        "IDLE"
    );
}
#[test]
fn cancellation_before_output_drains_until_real_terminal() {
    let mut b = oa();
    let started = b.client(json!({"type":"response.create"})).unwrap();
    let id = started.downstream[0]["response"]["id"].clone();
    b.client(json!({"type":"response.cancel","response_id":id}))
        .unwrap();
    assert!(b.client(json!({"type":"response.create"})).is_err());
    assert!(
        b.server(json!({"serverContent":{"modelTurn":{"parts":[{"text":"hidden"}]}}}))
            .unwrap()
            .downstream
            .is_empty()
    );
    let end = b
        .server(json!({"serverContent":{"turnComplete":true},"usageMetadata":gu()}))
        .unwrap();
    assert_eq!(
        end.downstream.last().unwrap()["response"]["status"],
        "cancelled"
    );
    assert_eq!(
        end.downstream.last().unwrap()["response"]["usage"]["total_tokens"],
        5
    );
    b.client(json!({"type":"response.create"})).unwrap();
}
#[test]
fn gemini_tools_handoff_does_not_make_an_empty_extra_response() {
    let mut b = oa();
    b.client(json!({"type":"response.create"})).unwrap();
    let calls=b.server(json!({"toolCall":{"functionCalls":[{"id":"c1","name":"weather","args":{"city":"x"}},{"id":"c2","name":"time","args":{}}]}})).unwrap();
    assert_eq!(
        calls
            .downstream
            .iter()
            .filter(|v| v["type"] == "response.done")
            .count(),
        1
    );
    assert!(calls.downstream.last().unwrap()["response"]["usage"].is_null());
    assert!(
        b.server(json!({"serverContent":{"turnComplete":true},"usageMetadata":gu()}))
            .unwrap()
            .downstream
            .is_empty()
    );
    b.client(json!({"type":"conversation.item.create","item":{"type":"function_call_output","call_id":"c1","output":"ok"}})).unwrap();
    assert!(b.client(json!({"type":"response.create"})).is_err());
    b.client(json!({"type":"conversation.item.create","item":{"type":"function_call_output","call_id":"c2","output":"{}"}})).unwrap();
    let r = b.client(json!({"type":"response.create"})).unwrap();
    assert_eq!(
        r.upstream[0]["toolResponse"]["functionResponses"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    b.server(json!({"serverContent":{"modelTurn":{"parts":[{"text":"result"}]}}}))
        .unwrap();
    assert_eq!(
        b.server(json!({"serverContent":{"turnComplete":true}}))
            .unwrap()
            .downstream
            .last()
            .unwrap()["type"],
        "response.done"
    );
}
#[test]
fn openai_tools_arguments_identity_and_unknown_results() {
    let mut b = gg();
    b.client(json!({"clientContent":{"turnComplete":true}}))
        .unwrap();
    b.server(json!({"type":"response.created","response":{"id":"r"}}))
        .unwrap();
    let item = json!({"id":"i1","type":"function_call","call_id":"c1","name":"f","arguments":""});
    b.server(json!({"type":"response.output_item.added","item":item}))
        .unwrap();
    b.server(
        json!({"type":"response.function_call_arguments.delta","item_id":"i1","delta":"{\"x\":1}"}),
    )
    .unwrap();
    let mut done = item;
    done["arguments"] = json!("{\"x\":1}");
    done["status"] = json!("completed");
    assert_eq!(
        b.server(json!({"type":"response.output_item.done","item":done}))
            .unwrap()
            .downstream[0]["toolCall"]["functionCalls"][0]["args"]["x"],
        1
    );
    assert!(
        b.server(json!({"type":"response.output_item.done","item":done}))
            .is_err()
    );
    b.server(
        json!({"type":"response.done","response":{"id":"r","status":"completed","usage":ou()}}),
    )
    .unwrap();
    assert!(
        b.client(json!({"toolResponse":{"functionResponses":[{"id":"foreign","response":{}}]}}))
            .is_err()
    );
    let r=b.client(json!({"toolResponse":{"functionResponses":[{"id":"c1","name":"f","response":{"ok":true}}]}})).unwrap();
    assert_eq!(r.upstream[0]["item"]["call_id"], "c1");
    assert_eq!(r.upstream[1]["type"], "response.create");
}
#[test]
fn schema_property_names_are_not_type_keywords() {
    let mut b = bridge(Protocol::GeminiLive, Protocol::OpenaiRealtime);
    let raw = json!({"type":"object","properties":{"type":{"type":"string","default":"TEXT"}},"default":{"type":"UNCHANGED"}});
    let setup=b.client(json!({"setup":{"realtimeInputConfig":{"automaticActivityDetection":{"disabled":true}},"tools":[{"functionDeclarations":[{"name":"f","parametersJsonSchema":raw}]}]}})).unwrap();
    assert_eq!(setup.upstream[0]["session"]["tools"][0]["parameters"], raw);
}
#[test]
fn unsupported_settings_and_mutation_rejected() {
    for session in [
        json!({"model":"foreign"}),
        json!({"audio":{"input":{"turn_detection":{"type":"server_vad"}}}}),
        json!({"tool_choice":{"type":"function","name":"f"}}),
        json!({"session_resumption":{}}),
    ] {
        let mut b = bridge(Protocol::OpenaiRealtime, Protocol::GeminiLive);
        assert!(
            b.client(json!({"type":"session.update","session":session}))
                .is_err()
        );
    }
    let mut b = oa();
    assert!(
        b.client(json!({"type":"session.update","session":{"instructions":"changed"}}))
            .is_err()
    );
    assert!(
        b.client(json!({"type":"conversation.item.delete","item_id":"foreign"}))
            .is_err()
    );
    let mut b = bridge(Protocol::GeminiLive, Protocol::OpenaiRealtime);
    assert!(b.client(json!({"setup":{}})).is_err());
}
#[test]
fn policy_cap_is_reflected_in_setup_and_ack() {
    let mut b = bridge(Protocol::OpenaiRealtime, Protocol::GeminiLive);
    b.set_output_limit(100).unwrap();
    let r = b
        .client(json!({"type":"session.update","session":{"max_output_tokens":999}}))
        .unwrap();
    assert_eq!(
        r.upstream[0]["setup"]["generationConfig"]["maxOutputTokens"],
        100
    );
    let r = b.server(json!({"setupComplete":{}})).unwrap();
    assert_eq!(r.downstream[0]["session"]["max_output_tokens"], 100);
    assert!(b.set_output_limit(200).is_err());
}
fn pcm(n: usize) -> Vec<u8> {
    (0..n)
        .flat_map(|i| ((i as f64 * 0.07).sin().mul_add(9000.0, 1000.0) as i16).to_le_bytes())
        .collect()
}
#[test]
fn audio_both_directions_and_audio_done_shape() {
    let mut b = oa();
    let bytes = pcm(240);
    let r = b
        .client(json!({"type":"input_audio_buffer.append","audio":STANDARD.encode(&bytes)}))
        .unwrap();
    assert_eq!(r.upstream[0]["realtimeInput"]["activityStart"], json!({}));
    let r = b
        .client(json!({"type":"input_audio_buffer.commit"}))
        .unwrap();
    assert_eq!(r.downstream[0]["type"], "input_audio_buffer.committed");
    assert!(
        b.client(json!({"type":"input_audio_buffer.append","audio":"AAA="}))
            .is_err()
    );
    b.client(json!({"type":"response.create"})).unwrap();
    b.server(json!({"serverContent":{"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":STANDARD.encode(&bytes)}}]}}})).unwrap();
    let r = b
        .server(json!({"serverContent":{"turnComplete":true},"usageMetadata":gu()}))
        .unwrap();
    let done = r
        .downstream
        .iter()
        .find(|v| v["type"] == "response.output_audio.done")
        .unwrap();
    assert!(done.get("text").is_none());
    let mut b = gg();
    b.client(json!({"realtimeInput":{"activityStart":{}}}))
        .unwrap();
    let r=b.client(json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":STANDARD.encode(pcm(160))}}})).unwrap();
    let r2 = b
        .client(json!({"realtimeInput":{"activityEnd":{}}}))
        .unwrap();
    let size = r
        .upstream
        .iter()
        .chain(&r2.upstream)
        .filter_map(|v| v["audio"].as_str())
        .map(|s| STANDARD.decode(s).unwrap().len())
        .sum::<usize>();
    assert_eq!(size, 480);
    assert_eq!(r2.upstream.last().unwrap()["type"], "response.create");
}
#[test]
fn audio_chunk_invariance_rates_and_partial_sample_error() {
    let bytes = pcm(4801);
    for rate in [8000, 16000, 24000, 48000] {
        let mut whole =
            AudioConverter::new(AudioFormat::Pcm16(24000), AudioFormat::Pcm16(rate)).unwrap();
        let mut expected = whole.push(&bytes).unwrap();
        expected.extend(whole.finish().unwrap());
        assert_eq!(expected.len(), 4801 * rate as usize / 24000 * 2);
        for chunk in [1, 7, 319, 1024] {
            let mut c =
                AudioConverter::new(AudioFormat::Pcm16(24000), AudioFormat::Pcm16(rate)).unwrap();
            let mut got = Vec::new();
            for part in bytes.chunks(chunk) {
                got.extend(c.push(part).unwrap());
            }
            got.extend(c.finish().unwrap());
            assert_eq!(got, expected, "rate {rate} chunk {chunk}");
        }
    }
    let mut c = AudioConverter::new(AudioFormat::Pcm16(24000), AudioFormat::Pcm16(16000)).unwrap();
    c.push(&[1]).unwrap();
    assert!(c.finish().is_err());
    assert!(AudioConverter::new(AudioFormat::Pcm16(44100), AudioFormat::MuLaw).is_err());
}
#[test]
fn g711_known_silence_and_quantization_round_trip() {
    for format in [AudioFormat::MuLaw, AudioFormat::ALaw] {
        let input = [-30000i16, -10000, -1000, -10, 0, 10, 1000, 10000, 30000];
        let raw = input
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect::<Vec<_>>();
        let mut enc = AudioConverter::new(AudioFormat::Pcm16(8000), format).unwrap();
        let coded = enc.push(&raw).unwrap();
        assert_eq!(
            coded[4],
            if format == AudioFormat::MuLaw {
                255
            } else {
                213
            }
        );
        let mut dec = AudioConverter::new(format, AudioFormat::Pcm16(8000)).unwrap();
        let decoded = dec.push(&coded).unwrap();
        for (raw, org) in decoded.chunks_exact(2).zip(input) {
            let sample = i16::from_le_bytes([raw[0], raw[1]]);
            assert!((i32::from(sample) - i32::from(org)).abs() < 1100);
        }
    }
}
#[test]
fn sinc_resampling_preserves_dc_and_rejects_high_frequency_aliases() {
    let resample = |freq: f64| {
        let bytes = (0..24000)
            .map(|n| ((n as f64 * freq * std::f64::consts::TAU / 24000.0).cos() * 10000.0) as i16)
            .flat_map(i16::to_le_bytes)
            .collect::<Vec<_>>();
        let mut c =
            AudioConverter::new(AudioFormat::Pcm16(24000), AudioFormat::Pcm16(16000)).unwrap();
        let mut out = c.push(&bytes).unwrap();
        out.extend(c.finish().unwrap());
        out.chunks_exact(2)
            .skip(50)
            .take(15900)
            .map(|b| f64::from(i16::from_le_bytes([b[0], b[1]])).powi(2))
            .sum::<f64>()
            / 15900.0
    };
    assert!(resample(0.0) > 99_000_000.0);
    assert!(resample(11000.0) < resample(1000.0) * 0.001);
}
#[test]
fn bounded_setup_queue_and_aggregate_output() {
    let mut b = bridge(Protocol::OpenaiRealtime, Protocol::GeminiLive);
    for _ in 0..16 {
        b.client(json!({"type":"response.cancel"})).unwrap();
    }
    assert!(b.client(json!({"type":"response.cancel"})).is_err());
    let mut b = RealtimeBridge::new(
        Protocol::OpenaiRealtime,
        Protocol::GeminiLive,
        "model",
        "s",
        128,
        false,
    )
    .unwrap();
    assert!(
        b.client(json!({"type":"session.update","session":{"instructions":"x".repeat(200)}}))
            .is_err()
    );
}
#[test]
fn early_gemini_tool_response_waits_for_native_terminal() {
    let mut b = gg();
    b.client(json!({"clientContent":{"turnComplete":true}}))
        .unwrap();
    b.server(json!({"type":"response.created","response":{"id":"r"}}))
        .unwrap();
    b.server(json!({"type":"response.output_item.added","item":{"id":"i","type":"function_call","call_id":"c","name":"f","arguments":""}})).unwrap();
    b.server(json!({"type":"response.function_call_arguments.delta","item_id":"i","delta":"{}"}))
        .unwrap();
    b.server(json!({"type":"response.output_item.done","item":{"id":"i","type":"function_call","call_id":"c","name":"f","arguments":"{}"}})).unwrap();
    assert!(
        b.client(json!({"toolResponse":{"functionResponses":[{"id":"c","response":{}}]}}))
            .unwrap()
            .upstream
            .is_empty()
    );
    let r = b
        .server(
            json!({"type":"response.done","response":{"id":"r","status":"completed","usage":ou()}}),
        )
        .unwrap();
    assert_eq!(r.upstream.last().unwrap()["type"], "response.create");
    assert!(r.downstream[0].get("serverContent").is_none());
}
#[test]
fn unrelated_known_fields_are_not_silently_ignored() {
    let mut b = oa();
    assert!(
        b.client(json!({"type":"response.create","item":{"id":"foreign"}}))
            .is_err()
    );
}
#[test]
fn interruption_is_not_a_terminal_and_cannot_release_next_turn() {
    let mut b = oa();
    b.client(json!({"type":"response.create"})).unwrap();
    assert!(
        b.server(json!({"serverContent":{"interrupted":true}}))
            .unwrap()
            .downstream
            .is_empty()
    );
    assert!(b.client(json!({"type":"response.create"})).is_err());
    assert_eq!(
        b.server(json!({"serverContent":{"turnComplete":true}}))
            .unwrap()
            .downstream
            .last()
            .unwrap()["response"]["status"],
        "cancelled"
    );
}
#[test]
fn cancellation_closes_existing_partial_item_without_leaking_hidden_text() {
    let mut b = oa();
    b.client(json!({"type":"response.create"})).unwrap();
    b.server(json!({"serverContent":{"modelTurn":{"parts":[{"text":"visible"}]}}}))
        .unwrap();
    b.client(json!({"type":"response.cancel"})).unwrap();
    b.server(json!({"serverContent":{"modelTurn":{"parts":[{"text":"hidden"}]}}}))
        .unwrap();
    let r = b
        .server(json!({"serverContent":{"turnComplete":true}}))
        .unwrap();
    assert_eq!(
        r.downstream.last().unwrap()["response"]["output"][0]["content"][0]["text"],
        "visible"
    );
    assert_eq!(
        r.downstream.last().unwrap()["response"]["output"][0]["status"],
        "incomplete"
    );
}
#[test]
fn native_terminal_replays_are_idempotent_and_missing_display_usage_is_not_zero() {
    let mut b = gg();
    b.client(json!({"clientContent":{"turnComplete":true}}))
        .unwrap();
    b.server(json!({"type":"response.created","response":{"id":"r"}}))
        .unwrap();
    let terminal =
        json!({"type":"response.done","response":{"id":"r","status":"completed","usage":null}});
    let result = b.server(terminal.clone()).unwrap();
    assert_eq!(result.downstream[0]["serverContent"]["turnComplete"], true);
    assert!(result.downstream[0].get("usageMetadata").is_none());
    assert!(b.server(terminal).unwrap().downstream.is_empty());
    assert!(
        b.server(
            json!({"type":"response.done","response":{"id":"r","status":"completed","usage":ou()}})
        )
        .is_err()
    );
}

#[test]
fn gemini_intermediate_turn_is_not_a_terminal() {
    let mut b = oa();
    b.client(json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}})).unwrap();
    b.client(json!({"type":"response.create"})).unwrap();
    let next=b.server(json!({"serverContent":{"turnComplete":true,"interactionStatus":"IN_PROGRESS"},"usageMetadata":gu()})).unwrap();
    assert!(next.downstream.is_empty());
    let next = b
        .server(json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"text":"ok"}]}}}))
        .unwrap();
    assert!(next.downstream.iter().any(|e| e["delta"] == "ok"));
    let end = json!({"serverContent":{"turnComplete":true,"interactionStatus":"IDLE"},"usageMetadata":gu()});
    assert_eq!(
        b.server(end.clone()).unwrap().downstream.last().unwrap()["type"],
        "response.done"
    );
    assert!(b.server(end).unwrap().downstream.is_empty());
}

#[test]
fn live_accepts_proto_aliases_in_setup_and_turns_but_not_ambiguous_spellings() {
    let mut b = bridge(Protocol::GeminiLive, Protocol::OpenaiRealtime);
    let frame = json!({"setup":{"model":"models/model","realtime_input_config":{"automatic_activity_detection":{"disabled":true}},
        "generation_config":{"response_modalities":["TEXT"],"max_output_tokens":60}}});
    let output = b.client(frame).unwrap();
    assert_eq!(output.upstream[0]["session"]["max_output_tokens"], 60);
    b.server(json!({"type":"session.updated","session":{}}))
        .unwrap();
    let out=b.client(json!({"client_content":{"turns":[{"role":"user","parts":[{"text":"hi"}]}],"turn_complete":true}})).unwrap();
    assert_eq!(out.upstream.last().unwrap()["type"], "response.create");
    assert!(
        b.client(json!({"client_content":{},"clientContent":{}}))
            .is_err()
    );
}

#[test]
fn realtime_default_overrides_preserve_effective_caps_and_manual_audio() {
    for limit in [None, Some(100)] {
        let mut b = bridge(Protocol::OpenaiRealtime, Protocol::GeminiLive);
        if let Some(n) = limit {
            b.set_output_limit(n).unwrap();
        }
        let setup=b.client(json!({"type":"session.update","session":{
            "max_output_tokens":"inf","output_modalities":["text"],"audio":{"input":{"noise_reduction":null,"transcription":null,"turn_detection":null},"output":{"speed":1.0}}
        }})).unwrap();
        assert_eq!(
            setup.upstream[0]["setup"]["generationConfig"]["maxOutputTokens"].as_u64(),
            limit
        );
        b.server(json!({"setupComplete":{}})).unwrap();
        b.client(json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"go"}]}})).unwrap();
        b.client(json!({"type":"response.create","response":{"max_output_tokens":"inf","output_modalities":["text"],"conversation":"auto","tool_choice":"auto"}})).unwrap();
    }
    let mut b = oa();
    assert!(
        b.client(json!({"type":"response.create","response":{"output_modalities":["audio"]}}))
            .is_err()
    );
}

#[test]
fn optional_session_hints_do_not_change_manual_turns_or_route_caps() {
    let event = json!({"type":"session.update","session":{"metadata":{"id":"secret"},"temperature":0.7,
        "max_output_tokens":100,"audio":{"input":{"turn_detection":null,
        "noise_reduction":{"type":"far_field"},"transcription":{"model":"secret"}},
        "output":{"speed":1.2,"voice":"secret"}}}});
    assert!(
        bridge(Protocol::OpenaiRealtime, Protocol::GeminiLive)
            .with_strict_conversion(true)
            .client(json!({"type":"session.update","session":{"audio":{"output":{"voice":"x"}}}}))
            .is_err()
    );
    let mut b = bridge(Protocol::OpenaiRealtime, Protocol::GeminiLive);
    b.set_output_limit(50).unwrap();
    let result = b.client(event.clone()).unwrap();
    assert_eq!(
        result.upstream[0]["setup"]["generationConfig"]["maxOutputTokens"],
        50
    );
    assert!(!result.upstream[0].to_string().contains("secret"));
    assert!(
        bridge(Protocol::OpenaiRealtime, Protocol::GeminiLive)
            .with_strict_conversion(true)
            .client(event)
            .is_err()
    );
    let mut b = bridge(Protocol::GeminiLive, Protocol::OpenaiRealtime);
    let result = b
        .client(json!({"setup":{"generation_config":{"candidate_count":3,
        "temperature":0.9,"top_k":8,"max_output_tokens":48,
        "speechConfig":{"voiceConfig":{"voice":"secret"}},"thinkingConfig":{"includeThoughts":true}},
        "inputAudioTranscription":{},"outputAudioTranscription":{},
        "realtimeInputConfig":{"automaticActivityDetection":{"disabled":true}}}}))
        .unwrap();
    assert_eq!(result.upstream[0]["session"]["max_output_tokens"], 48);
    assert!(result.upstream[0]["session"].get("temperature").is_none());
    let mut b = oa();
    let result = b
        .client(json!({"type":"response.create","response":{"metadata":{"id":"secret"}}}))
        .unwrap();
    assert!(!result.upstream[0].to_string().contains("secret"));
}

#[test]
fn loose_live_audio_uses_the_declared_rate_and_ignores_optional_hosted_tools() {
    let mut b = bridge(Protocol::OpenaiRealtime, Protocol::GeminiLive);
    let setup = json!({"type":"session.update","session":{
        "output_modalities":["text","audio"],
        "tools":[{"type":"mcp","authorization":"secret"}],
        "audio":{"input":{"format":{"type":"audio/pcm","rate":16000},"turn_detection":null},
            "output":{"format":{"type":"audio/pcm","rate":48000}}}}});
    let r = b.client(setup.clone()).unwrap();
    assert_eq!(
        r.upstream[0]["setup"]["generationConfig"]["responseModalities"],
        json!(["AUDIO"])
    );
    assert!(!r.upstream[0].to_string().contains("secret"));
    assert!(
        bridge(Protocol::OpenaiRealtime, Protocol::GeminiLive)
            .with_strict_conversion(true)
            .client(setup)
            .is_err()
    );
    let mut b = bridge(Protocol::GeminiLive, Protocol::OpenaiRealtime);
    let r=b.client(json!({"setup":{"generationConfig":{"responseModalities":["AUDIO","TEXT"]},
        "tools":[{"googleSearch":{}}],"realtimeInputConfig":{"automaticActivityDetection":{"disabled":true}}}})).unwrap();
    assert_eq!(
        r.upstream[0]["session"]["output_modalities"],
        json!(["audio"])
    );
}
