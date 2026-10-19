use bytes::Bytes;
use restai_kernel::{
    json::{self, raw},
    sse::{self, Event},
};
use serde_json::{Value, json as j};
use std::borrow::Cow;
fn flattened(c: restai_kernel::buffer::BufferChain) -> Vec<u8> {
    c.into_iter().flatten().collect()
}
#[test]
fn raw_metadata_is_borrowed_and_nested_decoys_are_ignored() {
    let input=br#" {"model":"real","messages":[{"model":"fake","content":"\"stream\":false"}],"stream":true,"stream_options":{"include_usage":true}} "#;
    let m = raw::scan(input, None).unwrap();
    assert!(matches!(m.model, Cow::Borrowed(_)));
    assert_eq!(m.model, "real");
    assert!(m.stream && m.include_usage);
    let ptr = m.model.as_ptr() as usize;
    assert!(ptr >= input.as_ptr() as usize && ptr < input.as_ptr() as usize + input.len());
}
#[test]
fn escaping_unicode_and_routing_keys_are_handled() {
    let meta = raw::scan(br#"{"model":"a","stream_options":null}"#, None).unwrap();
    assert!(!meta.include_usage);
    let input=br#"{"\u006dodel":"a\u4e2db\"c","strea\u006d":false,"stream_options":{"include_usag\u0065":true},"x":"\uD83D\uDE00"}"#;
    let m = raw::scan(input, None).unwrap();
    assert_eq!(m.model, "a中b\"c");
    assert!(!m.stream);
    assert!(m.include_usage);
}
#[test]
fn duplicate_routing_fields_are_rejected_even_if_escaped() {
    for input in [
        r#"{"model":"a","model":"b"}"#,
        r#"{"model":"a","\u006dodel":"b"}"#,
        r#"{"model":"a","stream":true,"stream":false}"#,
        r#"{"model":"a","stream_options":{"include_usage":true,"include_usage":false}}"#,
    ] {
        assert!(raw::scan(input.as_bytes(), None).is_err(), "{input}");
    }
}
#[test]
fn rejects_invalid_types_json_and_surrogates() {
    for input in [
        r#"[]"#,
        r#"{"model":1}"#,
        r#"{"model":""}"#,
        r#"{"model":"a","stream":null}"#,
        r#"{"model":"a","stream_options":1}"#,
        r#"{"model":"a","stream_options":{"include_usage":"yes"}}"#,
        r#"{"model":"a",}"#,
        r#"{"model":"a","x":[1,]}"#,
        r#"{"model":"a","x":01}"#,
        r#"{"model":"a","x":1.}"#,
        r#"{"model":"a","x":1e+}"#,
        r#"{"model":"a","x":truex}"#,
        r#"{"model":"a","x":"\uD800"}"#,
        r#"{"model":"a","x":"\uDC00"}"#,
        r#"{"model":"a","x":"\uD800\u0000"}"#,
        r#"{"model":"a","x":"\q"}"#,
        r#"{"model":"a"}null"#,
    ] {
        assert!(raw::scan(input.as_bytes(), None).is_err(), "{input}");
    }
    assert!(raw::scan(b"{\"model\":\"a\",\"x\":\"\xff\"}", None).is_err());
    assert!(raw::scan(b"{\"model\":\"a\",\"x\":\"raw\nline\"}", None).is_err());
}
#[test]
fn splice_preserves_unknown_bytes_whitespace_and_number_lexemes() {
    let input=Bytes::from_static(r#" { "unknown": 1.2300e+04, "model" : "client", "stream":false, "messages":[{"content":"你好"}] } "#.as_bytes());
    let m = raw::scan(&input, None).unwrap();
    let out = raw::rewrite(input.clone(), &m, Some("provider\"\n"), Some(true), 4096).unwrap();
    let out = String::from_utf8(flattened(out)).unwrap();
    assert!(out.contains("1.2300e+04"));
    assert!(out.starts_with(" { "));
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["model"], "provider\"\n");
    assert_eq!(v["stream"], true);
    assert!(input.starts_with(b" { "));
}
#[test]
fn unchanged_splice_and_large_payload_share_original_allocation() {
    let input = Bytes::from(
        serde_json::to_vec(&j!({"model":"a","messages":[{"content":"x".repeat(262144)}]})).unwrap(),
    );
    let m = raw::scan(&input, None).unwrap();
    let original = input.as_ptr();
    let chain = raw::rewrite(input.clone(), &m, None, None, 1048576).unwrap();
    assert_eq!(chain.len(), 1);
    assert_eq!(chain.into_iter().next().unwrap().as_ptr(), original);
    let chain = raw::rewrite(input.clone(), &m, Some("b"), Some(true), 1048576).unwrap();
    let segments: Vec<_> = chain.into_iter().collect();
    assert!(segments.iter().any(|s| s.len() > 260000
        && (s.as_ptr() as usize) >= (original as usize)
        && (s.as_ptr() as usize) < original as usize + input.len()));
    assert_eq!(
        serde_json::from_slice::<Value>(
            &segments
                .iter()
                .flat_map(|s| s.iter().copied())
                .collect::<Vec<_>>()
        )
        .unwrap()["stream"],
        true
    );
}
#[test]
fn mutable_simd_parse_borrows_the_input_and_preserves_numbers() {
    let mut input=br#"{"text":"he\u006clo","large":18446744073709551615,"negative":-42,"float":1.5,"array":[true,null]}"#.to_vec();
    let ptr = input.as_ptr() as usize;
    let end = ptr + input.len();
    json::with_tape(&mut input, |v| {
        let text = v.at("text").as_str().unwrap();
        assert_eq!(text, "hello");
        assert!((ptr..end).contains(&(text.as_ptr() as usize)));
        let owned = v.to_owned();
        assert_eq!(owned["large"], u64::MAX);
        assert_eq!(owned["negative"], -42);
        assert_eq!(owned["float"], 1.5);
        assert_eq!(
            serde_json::from_slice::<Value>(&json::to_vec(&v)?).unwrap(),
            owned
        );
        Ok(())
    })
    .unwrap();
}
#[test]
fn shared_or_static_bytes_are_never_mutated() {
    let input = Bytes::from_static(br#"{"text":"he\u006clo"}"#);
    let snapshot = input.clone();
    json::with_bytes(input.clone(), |v| {
        assert_eq!(v.at("text").as_str(), Some("hello"));
        Ok(())
    })
    .unwrap();
    assert_eq!(input, snapshot);
    assert!(input.windows(6).any(|w| w == br"\u006c"));
}
#[test]
fn scratch_reuse_survives_errors_and_nested_tool_parsing() {
    for _ in 0..20 {
        let mut bad = b"{bad".to_vec();
        assert!(json::with_tape(&mut bad, |_| Ok(())).is_err());
        let mut good = br#"{"nested":"{\"a\":1}"}"#.to_vec();
        json::with_tape(&mut good, |v| {
            let nested: Value = json::from_str(v.at("nested").as_str().unwrap())?;
            assert_eq!(nested["a"], 1);
            Ok(())
        })
        .unwrap();
    }
}
#[test]
fn nesting_is_bounded() {
    let input = format!(
        "{{\"model\":\"a\",\"x\":{}0{}}}",
        "[".repeat(200),
        "]".repeat(200)
    );
    assert!(raw::scan(input.as_bytes(), None).is_err());
    let mut bytes = input.into_bytes();
    assert!(json::with_tape(&mut bytes, |_| Ok(())).is_err());
}
#[test]
fn byte_sse_data_slices_transport_memory_and_multiline_roundtrips() {
    let input = Bytes::from_static("event: x\ndata: 你好\n\n".as_bytes());
    let mut decoder = sse::Decoder::new(1024);
    let events = decoder.push_bytes(input.clone()).unwrap();
    assert_eq!(events[0].data, "你好");
    assert_eq!(events[0].data.as_ptr(), input[15..].as_ptr());
    let mut decoder = sse::Decoder::new(1024);
    let e = decoder
        .push_bytes(Bytes::from_static(b"data: one\ndata:\ndata: three\n\n"))
        .unwrap();
    assert_eq!(e[0].data, "one\n\nthree");
}
#[test]
fn byte_sse_all_split_boundaries_equal_slice_decoder() {
    let wire = "\u{feff}:beat\r\nevent: x\r\ndata: he\r\ndata: 你好\r\n\r\n";
    let bytes = Bytes::copy_from_slice(wire.as_bytes());
    let expected = sse::Decoder::new(1024).push(&bytes).unwrap();
    for i in 0..=bytes.len() {
        let mut d = sse::Decoder::new(1024);
        let mut events = d.push_bytes(bytes.slice(..i)).unwrap();
        events.extend(d.push_bytes(bytes.slice(i..)).unwrap());
        d.finish().unwrap();
        assert_eq!(events, expected);
    }
}
#[test]
fn length_validation_is_exact_for_every_sse_field() {
    for n in [0, 1, 9, 10, 99, 100, u64::MAX] {
        for text in ["", "a", "a\nb\n", "你好"] {
            let e = Event {
                event: Some("x".into()),
                id: Some("id".into()),
                retry: Some(n),
                comments: vec!["hello".into()],
                ..Event::data(Bytes::copy_from_slice(text.as_bytes()))
            };
            assert_eq!(e.encoded_len().unwrap(), e.encode().unwrap().byte_len());
        }
    }
}
#[test]
#[cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
fn builtin_mutable_buffer_apis_match_sdk_value_paths() {
    use restai_kernel::protocol::{BuiltinAdapter, ProtocolAdapter, WireProtocol};
    let raw =
        j!({"model":"m","max_tokens":32,"messages":[{"role":"user","content":"hi"}],"stream":true});
    let adapter = BuiltinAdapter(WireProtocol::Openai);
    let a = adapter.decode_request(raw.clone()).unwrap();
    let mut bytes = serde_json::to_vec(&raw).unwrap();
    let (meta, b) = adapter
        .decode_request_buffer(&mut bytes, "/v1/chat/completions")
        .unwrap();
    assert_eq!(meta.model, "m");
    assert!(meta.stream);
    for target in [
        WireProtocol::Openai,
        WireProtocol::Anthropic,
        WireProtocol::Gemini,
    ] {
        let adapter = BuiltinAdapter(target);
        assert_eq!(
            adapter.encode_request(&a).unwrap(),
            adapter.encode_request(&b).unwrap()
        );
    }
}

#[test]
fn deterministic_generated_json_and_mutations_match_reference() {
    fn value(seed: &mut u64, depth: usize) -> Value {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let n = *seed;
        if depth == 0 {
            return match n % 5 {
                0 => j!(null),
                1 => j!(n % 10000),
                2 => j!(n.is_multiple_of(2)),
                _ => j!(["plain", "你好", "line\n\t\"\\", "\u{0000}", "😀"][(n % 5) as usize]),
            };
        }
        match n % 4 {
            0 => Value::Array((0..n % 5).map(|_| value(seed, depth - 1)).collect()),
            1 => {
                let mut m = serde_json::Map::new();
                for i in 0..n % 5 {
                    m.insert(format!("k{i}"), value(seed, depth - 1));
                }
                Value::Object(m)
            }
            _ => value(seed, 0),
        }
    }
    let mut seed = 1;
    for i in 0..500 {
        let expected = j!({"model":"client","stream":i%2==0,"stream_options":{"include_usage":i%3==0},"unknown":value(&mut seed,4)});
        let raw = if i % 2 == 0 {
            serde_json::to_vec(&expected).unwrap()
        } else {
            serde_json::to_vec_pretty(&expected).unwrap()
        };
        let meta = raw::scan(&raw, None).unwrap();
        assert_eq!(meta.stream, i % 2 == 0);
        let mut mutable = raw.clone();
        json::with_tape(&mut mutable, |v| {
            assert_eq!(v.to_owned(), expected);
            Ok(())
        })
        .unwrap();
        let rewritten = flattened(
            raw::rewrite(
                Bytes::copy_from_slice(&raw),
                &meta,
                Some("other"),
                Some(true),
                1048576,
            )
            .unwrap(),
        );
        let mut expected = expected;
        expected["model"] = j!("other");
        expected["stream"] = j!(true);
        assert_eq!(
            serde_json::from_slice::<Value>(&rewritten).unwrap(),
            expected
        );
    }
    let original = br#"{"model":"a","stream":true,"unknown":[1,false,{"key":"value"}]}"#;
    for i in 0..original.len() {
        for replacement in [
            0, b'"', b'\\', b'[', b']', b'{', b'}', b',', b':', b'0', b'a', 0xff,
        ] {
            let mut bytes = original.to_vec();
            bytes[i] = replacement;
            if raw::scan(&bytes, None).is_ok() {
                let expected: Value =
                    serde_json::from_slice(&bytes).expect("scanner must never accept invalid JSON");
                assert!(expected.is_object());
            }
        }
    }
}
#[test]
fn swar_control_detection_covers_every_byte_and_word_offset() {
    for byte in 0..128u8 {
        for position in 0..24 {
            let mut value = vec![b'x'; 24];
            value[position] = byte;
            let mut raw = br#"{"model":"a","unknown":""#.to_vec();
            raw.extend(value);
            raw.extend_from_slice(br#""}"#);
            let expected = serde_json::from_slice::<Value>(&raw).is_ok();
            assert_eq!(
                raw::scan(&raw, None).is_ok(),
                expected,
                "byte={byte} position={position}"
            );
        }
    }
}
#[test]
fn simd_tape_duplicate_keys_match_sdk_last_wins() {
    let mut raw = br#"{"model":"first","model":"last","x":{"a":1,"a":2}}"#.to_vec();
    json::with_tape(&mut raw, |v| {
        assert_eq!(v.at("model").as_str(), Some("last"));
        assert_eq!(v.at("x").at("a").as_u64(), Some(2));
        assert_eq!(v.to_owned()["x"]["a"], 2);
        Ok(())
    })
    .unwrap();
}
#[test]
fn zero_allocation_scan_and_cached_splice() {
    let input = Bytes::from_static(
        br#"{"model":"client","stream":false,"messages":[{"content":"hello"}]}"#,
    );
    let cached = Bytes::from_static(br#""provider""#);
    let info = allocation_counter::measure(|| {
        let meta = raw::scan(&input, None).unwrap();
        std::hint::black_box(
            raw::rewrite_cached(
                input.clone(),
                &meta,
                Some(("provider", &cached)),
                Some(true),
                1024,
            )
            .unwrap(),
        );
    });
    assert_eq!(info.count_total, 0, "{info:?}");
}
#[test]
fn warmed_simd_tape_has_zero_per_parse_allocations() {
    let original = br#"{"content":"hello","index":0}"#;
    let mut bytes = original.to_vec();
    json::with_tape(&mut bytes, |v| {
        std::hint::black_box(v.at("content").as_str());
        Ok(())
    })
    .unwrap();
    let info = allocation_counter::measure(|| {
        bytes.copy_from_slice(original);
        json::with_tape(&mut bytes, |v| {
            std::hint::black_box(v.at("content").as_str());
            Ok(())
        })
        .unwrap();
    });
    assert_eq!(info.count_total, 0, "{info:?}");
}

#[test]
fn legacy_plugin_json_errors_are_source_compatible() {
    let error: restai_kernel::Error = serde_json::from_slice::<Value>(b"{invalid")
        .unwrap_err()
        .into();
    assert_eq!(error.status(), 400);
}

#[test]
fn complete_sse_frame_with_reused_output_is_zero_allocation() {
    let bytes = Bytes::from_static(b"data: payload\n\n");
    let mut decoder = sse::Decoder::new(1024);
    let mut output = Vec::with_capacity(1);
    decoder.push_bytes_into(bytes.clone(), &mut output).unwrap();
    output.clear();
    let info = allocation_counter::measure(|| {
        decoder.push_bytes_into(bytes.clone(), &mut output).unwrap();
        std::hint::black_box(output.drain(..).next().unwrap());
    });
    assert_eq!(info.count_total, 0, "{info:?}");
}

#[test]
fn selected_raw_json_pointers_preserve_spans_validate_unknowns_and_reject_ambiguity() {
    let paths = vec![vec!["a".into(), "0".into(), "x".into()], vec!["raw".into()]];
    let input = br#" {"a":[{"x":"hello"}],"raw": [ 1 ,2 ],"huge":9007199254740993} "#;
    let spans = restai_kernel::json::raw::select(input, &paths).unwrap();
    assert_eq!(spans[0], Some(br#""hello""#.as_slice()));
    assert_eq!(spans[1], Some(b"[ 1 ,2 ]".as_slice()));
    for raw in [
        br#"{"a":{},"a":[{"x":1}]}"#.as_slice(),
        br#"{"a":[],"\u0061":[{"x":1}]}"#,
        br#"{"a":[{"x":1}],"unused":[}"#,
    ] {
        assert!(restai_kernel::json::raw::select(raw, &paths).is_err());
    }
    for i in 0..200 {
        let v = serde_json::json!({"a":[{"x":format!("{}\\\"世界",i)},null],"raw":[i,true],"unused":{"body":"x".repeat(i)}});
        let bytes = restai_kernel::json::to_vec(&v).unwrap();
        let selected = restai_kernel::json::raw::select(&bytes, &paths).unwrap();
        for (n, pointer) in ["/a/0/x", "/raw"].iter().enumerate() {
            let value: serde_json::Value =
                restai_kernel::json::from_slice(selected[n].unwrap()).unwrap();
            assert_eq!(&value, v.pointer(pointer).unwrap());
        }
    }
}

#[test]
fn operation_model_rewrite_handles_missing_alias_escapes_and_duplicate_fields() {
    let encoded = Bytes::from_static(br#""fixed""#);
    for input in [
        r#"{}"#,
        r#"{ "input" : "hi", "model":"alias" }"#,
        r#"{"input":"hi"}"#,
        r#"{"\u006dodel":"alias","opaque":9007199254740993}"#,
    ] {
        let bytes = Bytes::copy_from_slice(input.as_bytes());
        let out = flattened(raw::rewrite_optional_model(bytes, "fixed", &encoded, 1024).unwrap());
        let v: Value = json::from_slice(&out).unwrap();
        assert_eq!(v["model"], "fixed");
    }
    assert!(
        raw::rewrite_optional_model(
            Bytes::from_static(br#"{"model":"a","model":"b"}"#),
            "fixed",
            &encoded,
            1024
        )
        .is_err()
    );
    assert!(raw::rewrite_optional_model(Bytes::from_static(b"{}"), "fixed", &encoded, 2).is_err());
    let bytes = Bytes::from_static(br#"{"model":"alias","input":"hi"}"#);
    let info = allocation_counter::measure(|| {
        std::hint::black_box(
            raw::rewrite_optional_model(bytes.clone(), "fixed", &encoded, 1024).unwrap(),
        );
    });
    assert_eq!(info.count_total, 0, "{info:?}");
}
