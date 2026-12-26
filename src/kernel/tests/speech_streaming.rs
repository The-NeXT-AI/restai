use bytes::Bytes;
use restai_kernel::{
    billing::speech::{Meter, Unit},
    protocol::operations::speech_ws::*,
};
use serde_json::{Value, json};
const ID: &str = "e6d57c2a-7b05-4f02-9150-001122334455";
fn session(asr: bool) -> StreamingSession {
    StreamingSession::new(
        if asr {
            Backend::Paraformer
        } else {
            Backend::Cosyvoice
        },
        300,
        4096,
        1_000_000,
        None,
    )
}
fn run(asr: bool) -> Value {
    json!({"header":{"action":"run-task","task_id":ID,"streaming":"duplex"},"payload":{
        "task_group":"audio","task":if asr {"asr"} else {"tts"},
        "function":if asr {"recognition"} else {"SpeechSynthesizer"},"model":"untrusted-model",
        "parameters":{"format":"pcm","sample_rate":if asr {16000} else {24000},"voice":"v"},"input":{}}})
}
fn command(action: &str, input: Value) -> Value {
    json!({"header":{"action":action,"task_id":ID,"streaming":"duplex"},"payload":{"input":input}})
}
fn event(kind: &str) -> Value {
    json!({"header":{"event":kind,"task_id":ID},"payload":{}})
}
fn ready(asr: bool) -> StreamingSession {
    let mut s = session(asr);
    s.client(&mut run(asr), "fixed").unwrap();
    assert_eq!(s.server(&event("task-started")).unwrap(), Event::Started);
    s
}
fn usage() -> Value {
    json!({"duration":2,"input_tokens":84,"output_tokens":4,"total_tokens":88})
}
fn sentence(text: &str, final_: bool) -> Value {
    let mut v = event("result-generated");
    v["payload"]["output"] =
        json!({"sentence":{"sentence_id":1,"begin_time":120,"text":text,"sentence_end":final_}});
    v
}
#[test]
fn native_run_uses_existing_backend_and_pins_model_without_guessing_names() {
    let mut s = session(true);
    let mut v = run(true);
    v["payload"]["parameters"]["intermediate_result_enabled"] = json!(true);
    v["payload"]["parameters"]["vocabulary"] = json!({"专有词":5});
    v["payload"]["input"]["context"] =
        json!([{"role":"user","content":[{"type":"input_text","text":"上下文"}]}]);
    s.client(&mut v, "qwen-audio-3.1-asr-flash-message")
        .unwrap();
    assert_eq!(v["payload"]["model"], "qwen-audio-3.1-asr-flash-message");
    assert_eq!(v["payload"]["parameters"]["vocabulary"]["专有词"], 5);
    assert!(s.waiting_started());
    assert!(s.client_binary(&[0, 0]).is_err());
    assert!(s.client(&mut run(true), "fixed").is_err());
}
#[test]
fn streaming_asr_delivers_partial_and_final_before_task_end() {
    let mut s = ready(true);
    s.client_binary(&[0]).unwrap();
    s.client_binary(&[0, 1, 0]).unwrap();
    assert_eq!(s.server(&sentence("你", false)).unwrap(), Event::Progress);
    assert!(!s.complete());
    s.client(&mut command("finish-task", json!({})), "fixed")
        .unwrap();
    let mut final_ = sentence("你好", true);
    final_["payload"]["usage"] = usage();
    s.server(&final_).unwrap();
    let mut terminal = event("task-finished");
    terminal["payload"]["usage"] = usage();
    assert_eq!(s.server(&terminal).unwrap(), Event::Finished);
    assert!(s.billing_usage().complete);
    assert_eq!(s.billing_usage().final_units, Some(2));
    assert!(s.client_binary(&[0, 0]).is_err());
}
#[test]
fn streaming_tts_accepts_multiple_text_chunks_and_audio_before_finish() {
    let mut s = ready(false);
    s.client(
        &mut command("continue-task", json!({"text":"hello"})),
        "fixed",
    )
    .unwrap();
    s.server_binary(&[0]).unwrap();
    s.client(
        &mut command("continue-task", json!({"text":" world"})),
        "fixed",
    )
    .unwrap();
    s.server_binary(&[1, 2, 3]).unwrap();
    s.client(&mut command("finish-task", json!({})), "fixed")
        .unwrap();
    let mut terminal = event("task-finished");
    terminal["payload"]["usage"] = json!({"characters":11});
    s.server(&terminal).unwrap();
    assert_eq!(s.billing_usage().final_units, Some(11));
}
#[test]
fn live_audio_limits_include_funded_exposure_and_incomplete_samples() {
    let mut s = StreamingSession::new(Backend::Paraformer, 300, 100, 100, Some(1));
    s.client(&mut run(true), "fixed").unwrap();
    s.server(&event("task-started")).unwrap();
    s.client_binary(&vec![0; 32000]).unwrap();
    assert!(s.client_binary(&[0]).is_err());
    let mut s = ready(true);
    s.client_binary(&[0]).unwrap();
    assert!(
        s.client(&mut command("finish-task", json!({})), "fixed")
            .is_err()
    );
}
#[test]
fn tts_text_and_output_are_bounded_across_chunks() {
    let mut s = StreamingSession::new(Backend::Cosyvoice, 1, 5, 3, Some(5));
    s.client(&mut run(false), "fixed").unwrap();
    s.server(&event("task-started")).unwrap();
    s.client(
        &mut command("continue-task", json!({"text":"hello"})),
        "fixed",
    )
    .unwrap();
    assert!(
        s.client(&mut command("continue-task", json!({"text":"!"})), "fixed")
            .is_err()
    );
    assert!(s.server_binary(&[0, 0, 0, 0]).is_err());
    let mut s = ready(false);
    s.client(
        &mut command("continue-task", json!({"text":"hello"})),
        "fixed",
    )
    .unwrap();
    s.server_binary(&[0]).unwrap();
    s.client(&mut command("finish-task", json!({})), "fixed")
        .unwrap();
    assert!(s.server(&event("task-finished")).is_err());
}
#[test]
fn native_control_order_direction_and_task_ids_are_enforced() {
    for asr in [true, false] {
        let mut s = session(asr);
        assert!(
            s.client(&mut command("finish-task", json!({})), "fixed")
                .is_err()
        );
        let mut s = ready(asr);
        assert!(s.server(&event("task-started")).is_err());
        assert!(s.server(&event("task-finished")).is_err());
        let mut wrong = command("continue-task", json!({"text":"hello"}));
        wrong["header"]["task_id"] = json!("other");
        assert!(s.client(&mut wrong, "fixed").is_err());
        let mut wrong = event("result-generated");
        wrong["header"]["task_id"] = json!("other");
        assert!(s.server(&wrong).is_err());
    }
    assert!(ready(true).server_binary(&[0, 0]).is_err());
    assert!(ready(false).client_binary(&[0, 0]).is_err());
    let mut s = ready(false);
    assert!(
        s.client(&mut command("finish-task", json!({})), "fixed")
            .is_err()
    );
}
#[test]
fn malformed_uuid_task_format_rate_and_channels_fail_before_dispatch() {
    for (path, value) in [
        ("/header/task_id", json!("not-a-uuid")),
        ("/header/streaming", json!("simplex")),
        ("/payload/task", json!("tts")),
        ("/payload/function", json!("other")),
        ("/payload/parameters/format", json!("mp3")),
        ("/payload/parameters/sample_rate", json!(12345)),
    ] {
        let mut v = run(true);
        *v.pointer_mut(path).unwrap() = value;
        assert!(session(true).client(&mut v, "fixed").is_err(), "{path}");
    }
    let mut v = run(true);
    v["payload"]["parameters"]["channels"] = json!(2);
    assert!(session(true).client(&mut v, "fixed").is_err());
    for value in [json!(""), json!(null), json!("bad\nvoice")] {
        let mut v = run(false);
        v["payload"]["parameters"]["voice"] = value;
        assert!(session(false).client(&mut v, "fixed").is_err());
    }
}
#[test]
fn context_updates_are_allowed_but_reconfiguration_and_ssml_are_not() {
    let mut s = ready(true);
    s.client(
        &mut command("continue-task", json!({"context":[]})),
        "fixed",
    )
    .unwrap();
    let mut v = command("continue-task", json!({"context":[]}));
    v["payload"]["model"] = json!("other");
    assert!(s.client(&mut v, "fixed").is_err());
    let mut v = run(false);
    v["payload"]["parameters"]["enable_ssml"] = json!(true);
    assert!(session(false).client(&mut v, "fixed").is_err());
}
#[test]
fn native_json_rejects_nested_and_escaped_duplicates_and_excess_depth() {
    for bytes in [
        br#"{"header":{"task_id":"a","task_id":"b"}}"#.as_slice(),
        br#"{"payload":{"usage":{"input_tokens":1,"\u0069nput_tokens":2}}}"#,
        br#"{"payload":{"input":{"context":[{"role":"user","role":"assistant"}]}}}"#,
        b"[]",
        b"{bad",
    ] {
        assert!(parse_message(bytes).is_err());
    }
    let deep = format!("{{\"v\":{}0{}}}", "[".repeat(65), "]".repeat(65));
    assert!(parse_message(deep.as_bytes()).is_err());
}
#[test]
fn generic_asr_meter_accepts_final_terminal_snapshot_with_token_metadata() {
    let mut m = Meter::new(Unit::Seconds);
    m.require_coverage(2);
    let mut terminal = event("task-finished");
    terminal["payload"]["usage"] = usage();
    m.observe(&terminal, true).unwrap();
    assert!(m.usage().complete);
    assert_eq!(m.usage().final_units, Some(2));
}
#[test]
fn malformed_incomplete_and_regressed_token_metadata_never_settle() {
    for metadata in [
        json!({"duration":2,"input_tokens":84}),
        json!({"duration":2,"input_tokens":84,"output_tokens":4,"total_tokens":87}),
        json!({"duration":2,"input_tokens":-1,"output_tokens":4,"total_tokens":3}),
    ] {
        let mut v = event("task-finished");
        v["payload"]["usage"] = metadata;
        assert!(Meter::new(Unit::Seconds).observe(&v, true).is_err());
    }
    let mut m = Meter::streaming(Unit::Seconds);
    let mut v = sentence("hi", true);
    v["payload"]["usage"] = usage();
    m.observe(&v, false).unwrap();
    v["payload"]["usage"] =
        json!({"duration":2,"input_tokens":83,"output_tokens":4,"total_tokens":87});
    assert!(m.observe(&v, true).is_err());
}
#[test]
fn partial_live_snapshot_is_not_final_evidence() {
    let mut m = Meter::streaming(Unit::Seconds);
    let mut partial = sentence("hi", false);
    partial["payload"]["usage"] = usage();
    m.observe(&partial, true).unwrap();
    m.observe(&event("task-finished"), true).unwrap();
    assert!(!m.usage().complete);
}
#[test]
fn heartbeat_live_snapshot_does_not_finalize_or_abort_the_task() {
    let mut s = ready(true);
    s.client_binary(&[0, 0]).unwrap();
    let mut heartbeat = event("result-generated");
    heartbeat["payload"] = json!({"output":{"sentence":{"heartbeat":true}},"usage":usage()});
    assert_eq!(s.server(&heartbeat).unwrap(), Event::Progress);
    assert_eq!(s.billing_usage().observed_units, Some(2));
    assert!(!s.billing_usage().observed_after_input);
    s.client(&mut command("finish-task", json!({})), "fixed")
        .unwrap();
    s.server(&heartbeat).unwrap();
    s.server(&event("task-finished")).unwrap();
    assert!(!s.billing_usage().complete);
}
#[test]
fn integer_second_coverage_handles_fractional_audio_without_a_whole_second_tolerance() {
    for (samples, reported, floor, complete) in [
        (26 * 16000 + 8000, 26, 26, true),
        (27 * 16000 - 1, 26, 26, true),
        (27 * 16000, 26, 27, false),
        (28 * 16000 + 8000, 26, 28, false),
        (8000, 0, 1, false),
        (8000, 1, 1, true),
    ] {
        let mut s = ready(true);
        s.client_binary(&vec![0; samples * 2]).unwrap();
        s.client(&mut command("finish-task", json!({})), "fixed")
            .unwrap();
        assert_eq!(s.coverage_floor(), floor);
        let mut terminal = event("task-finished");
        terminal["payload"]["usage"] = json!({"duration":reported});
        assert_eq!(s.server(&terminal).unwrap(), Event::Finished);
        assert_eq!(s.billing_usage().observed_units, Some(reported));
        assert_eq!(s.billing_usage().complete, complete);
        assert_eq!(s.billing_usage().final_units, complete.then_some(reported));
    }
}
#[test]
fn http_bridge_also_accepts_generic_token_metadata_and_sentence_id_revisions() {
    let mut s = Session::new(Backend::Paraformer, ID.into(), 4096);
    s.server(&event("task-started")).unwrap();
    let mut partial = sentence("he", false);
    partial["payload"]["output"]["sentence"]["begin_time"] = json!(0);
    partial["payload"]["usage"] = usage();
    s.server_json(&serde_json::to_vec(&partial).unwrap())
        .unwrap();
    s.input_finished().unwrap();
    let mut final_ = sentence("hello", true);
    final_["payload"]["usage"] = usage();
    s.server_json(&serde_json::to_vec(&final_).unwrap())
        .unwrap();
    let mut terminal = event("task-finished");
    terminal["payload"]["usage"] = usage();
    s.server_json(&serde_json::to_vec(&terminal).unwrap())
        .unwrap();
    assert!(s.billing_usage().complete);
    assert_eq!(
        s.response(OutputFormat::Json, 16000).unwrap().1,
        Bytes::from_static(br#"{"text":"hello"}"#)
    );
}
#[test]
fn provider_errors_do_not_expose_secrets() {
    let mut v = event("task-failed");
    v["header"]["error_message"] = json!("Bearer SECRET");
    let err = ready(true).server(&v).unwrap_err();
    assert!(!err.to_string().contains("SECRET"));
}

#[test]
fn cosyvoice_cancel_completes_without_more_audio_or_fabricated_usage() {
    let mut s = ready(false);
    let mut cancel = command("finish-task", json!({"directive":"cancel"}));
    assert!(
        s.client(
            &mut command("finish-task", json!({"directive":"invalid"})),
            "fixed"
        )
        .is_err()
    );
    s.client(&mut cancel, "fixed").unwrap();
    assert!(s.client(&mut cancel, "fixed").is_err());
    assert!(s.server_binary(&[0, 0]).is_err());
    assert_eq!(s.server(&event("task-finished")).unwrap(), Event::Finished);
    assert!(s.complete());
    let mut asr = ready(true);
    assert!(asr.client(&mut cancel, "fixed").is_err());
}

#[test]
fn native_compressed_tts_checks_frames_across_websocket_boundaries() {
    for (codec, audio) in [
        ("mp3", &include_bytes!("fixtures/silence.mp3")[..]),
        ("opus", &include_bytes!("fixtures/silence.opus")[..]),
    ] {
        let mut s = session(false);
        let mut v = run(false);
        v["payload"]["parameters"]["format"] = json!(codec);
        s.client(&mut v, "fixed").unwrap();
        s.server(&event("task-started")).unwrap();
        s.client(
            &mut command("continue-task", json!({"text":"hello"})),
            "fixed",
        )
        .unwrap();
        for b in audio.chunks(1) {
            s.server_binary(b).unwrap();
        }
        s.client(&mut command("finish-task", json!({})), "fixed")
            .unwrap();
        let mut terminal = event("task-finished");
        terminal["payload"]["usage"] = json!({"characters":5});
        s.server(&terminal).unwrap();
        assert_eq!(s.billing_usage().final_units, Some(5));
    }
}
