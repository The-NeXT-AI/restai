use bytes::Bytes;
use restai_kernel::{Error, protocol::operations::speech_ws::*};
use serde_json::{Value, json};
fn tts(value: Value) -> restai_kernel::Result<SpeechRequest> {
    SpeechRequest::parse(
        Backend::Cosyvoice,
        serde_json::to_vec(&value).unwrap().into(),
        "application/json",
        300,
        16000,
    )
}
fn input() -> Value {
    json!({"input":"你好","voice":"provider-voice","response_format":"wav"})
}
fn event(kind: &str) -> Value {
    json!({"header":{"task_id":"id","event":kind},"payload":{}})
}
fn sentence(begin: u64, text: &str, final_: bool) -> Value {
    let mut v = event("result-generated");
    v["payload"]["output"] =
        json!({"sentence":{"begin_time":begin,"text":text,"sentence_end":final_}});
    v
}
fn multipart(file: &[u8], fields: &[(&str, &str)]) -> Bytes {
    let mut body =
        b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio\"\r\n\r\n"
            .to_vec();
    body.extend_from_slice(file);
    body.extend_from_slice(b"\r\n");
    for (k, v) in fields {
        body.extend_from_slice(
            format!("--b\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(b"--b--\r\n");
    body.into()
}
fn asr(file: &[u8], fields: &[(&str, &str)]) -> restai_kernel::Result<SpeechRequest> {
    SpeechRequest::parse(
        Backend::Paraformer,
        multipart(file, fields),
        "multipart/form-data; boundary=b",
        1,
        16000,
    )
}
#[test]
fn tts_parameters_map_to_explicit_pcm_task() {
    let r = tts(input()).unwrap();
    assert_eq!(r.output, OutputFormat::Wav);
    let run = r.run_task("id", "fixed");
    assert_eq!(run["payload"]["model"], "fixed");
    assert_eq!(run["payload"]["task"], "tts");
    assert_eq!(run["payload"]["parameters"]["format"], "pcm");
    assert_eq!(run["payload"]["parameters"]["sample_rate"], 24000);
    assert_eq!(run["payload"]["parameters"]["enable_ssml"], false);
    assert_eq!(r.continue_task("id")["payload"]["input"]["text"], "你好");
}
#[test]
fn tts_rejects_unmapped_fields_stream_and_implicit_codecs() {
    for (key, value) in [
        ("instructions", json!("whisper")),
        ("stream", json!(true)),
        ("response_format", json!("mp3")),
        ("speed", json!(1.5)),
        ("voice", json!("")),
        ("model", json!(null)),
        ("sample_rate", json!(12345)),
    ] {
        let mut v = input();
        v[key] = value;
        assert!(tts(v).is_err(), "{key}");
    }
    let mut v = input();
    v.as_object_mut().unwrap().remove("response_format");
    assert!(tts(v).is_err());
}
#[test]
fn duplicate_json_fields_are_rejected() {
    let b = Bytes::from_static(br#"{"input":"a","input":"b","voice":"v","response_format":"pcm"}"#);
    assert!(SpeechRequest::parse(Backend::Cosyvoice, b, "application/json", 1, 100).is_err());
}
#[test]
fn tts_text_limit_is_enforced_before_dispatch() {
    let mut v = input();
    v["input"] = json!("a".repeat(16001));
    assert!(tts(v).is_err());
}
#[test]
fn wav_roundtrip_skips_padded_unknown_chunks() {
    let mut file = wav_header(4, 16000).unwrap().to_vec();
    file.extend_from_slice(&[0, 1, 2, 3]);
    file.splice(12..12, b"JUNK\x01\0\0\0x\0".iter().copied());
    let len = file.len() as u32 - 8;
    file[4..8].copy_from_slice(&len.to_le_bytes());
    let r = asr(&file, &[("language", "zh")]).unwrap();
    assert_eq!(r.sample_rate, 16000);
    assert_eq!(&r.audio[..], &[0, 1, 2, 3]);
    assert_eq!(
        r.run_task("id", "asr")["payload"]["parameters"]["language_hints"],
        json!(["zh"])
    );
}
#[test]
fn wav_rejects_stereo_compression_truncation_and_wrong_rates() {
    let mut file = wav_header(4, 16000).unwrap().to_vec();
    file.extend_from_slice(&[0; 4]);
    for offset in [20, 22, 28, 34] {
        let mut b = file.clone();
        b[offset] = 7;
        assert!(asr(&b, &[]).is_err());
    }
    assert!(asr(&file[..file.len() - 1], &[]).is_err());
    assert!(asr(&file, &[("sample_rate", "24000")]).is_err());
}
#[test]
fn raw_pcm_requires_explicit_format_rate_alignment_and_duration() {
    assert!(asr(&[0, 0], &[]).is_err());
    assert!(asr(&[0, 0], &[("audio_format", "pcm")]).is_err());
    assert!(asr(&[0], &[("audio_format", "pcm"), ("sample_rate", "16000")]).is_err());
    assert!(
        asr(
            &vec![0; 32002],
            &[("audio_format", "pcm"), ("sample_rate", "16000")]
        )
        .is_err()
    );
    assert!(
        asr(
            &[0, 0],
            &[("audio_format", "pcm"), ("sample_rate", "16000")]
        )
        .is_ok()
    );
}
#[test]
fn asr_unknown_and_duplicate_fields_are_not_silently_dropped() {
    let base = [("audio_format", "pcm"), ("sample_rate", "16000")];
    for pair in [
        ("prompt", "x"),
        ("response_format", "srt"),
        ("language", "invalid"),
        ("sample_rate", "16000"),
    ] {
        let mut fields = base.to_vec();
        fields.push(pair);
        assert!(asr(&[0, 0], &fields).is_err());
    }
}
#[test]
fn hypotheses_replace_and_final_duplicates_do_not_duplicate_text() {
    let mut s = Session::new(Backend::Paraformer, "id".into(), 4096);
    s.server(&event("task-started")).unwrap();
    s.server(&sentence(0, "你", false)).unwrap();
    s.server(&sentence(0, "你好", true)).unwrap();
    s.server(&sentence(0, "你好", true)).unwrap();
    s.server(&sentence(10, "世界", true)).unwrap();
    s.input_finished().unwrap();
    s.server(&event("task-finished")).unwrap();
    let (ct, body) = s.response(OutputFormat::Json, 16000).unwrap();
    assert_eq!(ct, "application/json");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"text":"你好世界"})
    );
}
#[test]
fn asr_heartbeat_is_not_an_empty_final_sentence() {
    let mut s = Session::new(Backend::Paraformer, "id".into(), 4096);
    s.server(&event("task-started")).unwrap();
    let mut v = event("result-generated");
    v["payload"]["output"] = json!({"sentence":{"heartbeat":true}});
    s.server(&v).unwrap();
    s.input_finished().unwrap();
    s.server(&event("task-finished")).unwrap();
    assert_eq!(s.response(OutputFormat::Text, 16000).unwrap().1, b"");
}
#[test]
fn terminal_requires_finished_input_and_final_hypotheses() {
    let mut s = Session::new(Backend::Paraformer, "id".into(), 4096);
    assert!(s.server(&event("task-finished")).is_err());
    s.server(&event("task-started")).unwrap();
    assert!(s.server(&event("task-finished")).is_err());
    s.server(&sentence(0, "partial", false)).unwrap();
    s.input_finished().unwrap();
    assert!(s.server(&event("task-finished")).is_err());
}
#[test]
fn conflicting_finals_and_mismatched_tasks_fail_closed() {
    let mut s = Session::new(Backend::Paraformer, "id".into(), 4096);
    s.server(&event("task-started")).unwrap();
    s.server(&sentence(0, "a", true)).unwrap();
    assert!(s.server(&sentence(0, "b", true)).is_err());
    let mut v = event("task-finished");
    v["header"]["task_id"] = json!("other");
    assert!(s.server(&v).is_err());
    assert!(s.server(&event("unknown")).is_err());
    assert!(s.server(&event("task-started")).is_err());
}
#[test]
fn vendor_error_text_is_not_exposed() {
    let mut s = Session::new(Backend::Cosyvoice, "id".into(), 4096);
    let mut v = event("task-failed");
    v["header"]["error_message"] = json!("Bearer SECRET text");
    let e = s.server(&v).unwrap_err();
    assert!(!e.to_string().contains("SECRET"));
}
#[test]
fn tts_odd_frame_boundaries_are_allowed_but_partial_samples_are_not() {
    let mut s = Session::new(Backend::Cosyvoice, "id".into(), 4096);
    assert!(s.binary(&[0]).is_err());
    s.server(&event("task-started")).unwrap();
    s.binary(&[0]).unwrap();
    s.input_finished().unwrap();
    assert!(s.server(&event("task-finished")).is_err());
    s.binary(&[1]).unwrap();
    s.server(&event("task-finished")).unwrap();
    let (ct, wav) = s.response(OutputFormat::Wav, 24000).unwrap();
    assert_eq!(ct, "audio/wav");
    assert_eq!(&wav[44..], &[0, 1]);
}
#[test]
fn audio_text_and_sentence_node_exposure_are_bounded() {
    let mut s = Session::new(Backend::Cosyvoice, "id".into(), 2);
    s.server(&event("task-started")).unwrap();
    assert!(matches!(s.binary(&[0; 3]), Err(Error::UpstreamLimit(_))));
    let mut s = Session::new(Backend::Paraformer, "id".into(), 256);
    s.server(&event("task-started")).unwrap();
    assert!(s.server(&sentence(0, "x", true)).is_err());
}
#[test]
fn eof_is_not_an_implicit_terminal_and_empty_tts_is_rejected() {
    let mut s = Session::new(Backend::Cosyvoice, "id".into(), 4096);
    s.server(&event("task-started")).unwrap();
    s.input_finished().unwrap();
    assert!(s.server(&event("task-finished")).is_err());
    assert!(s.response(OutputFormat::Pcm, 24000).is_err());
}
#[test]
fn transport_bridge_is_not_a_canonical_json_conversion() {
    use restai_kernel::protocol::operations::{convert_json_request, specs};
    for source in specs() {
        for target in specs() {
            let expected = matches!(
                (source.name, target.name),
                ("openai-transcriptions", "dashscope-asr-ws")
                    | ("openai-speech", "dashscope-tts-ws")
            );
            assert_eq!(source.can_bridge_speech(target), expected);
            if expected {
                assert!(!source.can_convert(target));
                assert!(convert_json_request(source, target, &json!({}), "m").is_err());
            }
        }
    }
}
#[test]
fn ambiguous_upstream_json_is_a_protocol_error_not_client_error() {
    let mut s = Session::new(Backend::Cosyvoice, "id".into(), 1024);
    let e = s
        .server_json(
            br#"{"header":{"task_id":"id","task_id":"other","event":"task-started"},"payload":{}}"#,
        )
        .unwrap_err();
    assert_eq!(e.status(), http::StatusCode::BAD_GATEWAY);
}
#[test]
fn wav_header_rejects_invalid_rate_and_partial_sample_without_panicking() {
    assert!(wav_header(1, 24000).is_err());
    assert!(wav_header(0, u32::MAX).is_err());
}

#[test]
fn pcm_payload_limit_excludes_wav_container_bytes() {
    let mut s = Session::new(Backend::Cosyvoice, "id".into(), 2);
    s.server(&event("task-started")).unwrap();
    s.binary(&[0, 0]).unwrap();
    s.input_finished().unwrap();
    s.server(&event("task-finished")).unwrap();
    assert_eq!(s.response(OutputFormat::Wav, 24000).unwrap().1.len(), 46);
}
