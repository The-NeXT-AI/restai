use restai_kernel::protocol::builtin_adapter;

#[test]
fn registration_is_feature_gated() {
    assert_eq!(
        builtin_adapter("typesafe-systemone").is_ok(),
        cfg!(feature = "protocol-typesafe")
    );
}

#[cfg(feature = "protocol-typesafe")]
mod native {
    use super::*;
    use bytes::{Buf, Bytes};
    use http::{HeaderMap, HeaderValue, StatusCode};
    use restai_kernel::{
        buffer::BufferChain,
        protocol::operations::{self, Format, Operation, typesafe},
    };
    use serde_json::{Value, json};

    fn flatten(mut chain: BufferChain) -> Bytes {
        chain.copy_to_bytes(chain.remaining())
    }
    fn rewrite(input: &[u8], max: usize) -> restai_kernel::Result<BufferChain> {
        typesafe::rewrite_json(
            Bytes::copy_from_slice(input),
            "jev-latest",
            &Bytes::from_static(br#""jev-latest""#),
            max,
        )
    }
    #[test]
    fn system_one_is_not_a_chat_or_cross_provider_operation() {
        let a = builtin_adapter("typesafe-systemone").unwrap();
        let spec = a.operation().unwrap();
        assert_eq!(spec.operation, Operation::SystemOne);
        assert_eq!(spec.format, Format::Typesafe);
        assert_eq!(spec.allow(), "POST");
        assert!(spec.upload() && spec.model_in_body());
        assert!(!spec.resource());
        assert!(a.builtin_protocol().is_none());
        assert!(a.metering_capabilities().trusted_usage);
        assert!(!a.metering_capabilities().bounded_text_tools);
        for other in operations::specs()
            .into_iter()
            .filter(|s| s.name != spec.name)
        {
            assert!(!spec.can_convert(other));
            assert!(!other.can_convert(spec));
        }
        assert!(
            a.decode_request(
                json!({"model":"jev-latest","state":"hi","questions":{"q":{"type":"noul"}}})
            )
            .is_err()
        );
        assert_eq!(
            a.error_body(StatusCode::BAD_REQUEST, "invalid state"),
            json!({"detail":"invalid state"})
        );
        let headers = a.upstream_headers(Some("provider-key")).unwrap();
        assert_eq!(headers["authorization"], "Bearer provider-key");
        assert!(headers["authorization"].is_sensitive());
        assert!(a.upstream_headers(Some("bad\nkey")).is_err());
    }
    #[test]
    fn json_preserves_structured_questions_assets_and_future_extensions() {
        let input = br#"{ "model" : "alias", "state":{"text":"hello","items":[true,null,42]},"questions":{"q":{"type":"noul","instructions":{"check":"spam"}},"c":{"type":"choice","criteria":{"yes":null,"no":{"detail":"negative"}}},"s":{"type":"score","criteria":["low","high"]},"b":{"type":"box","instructions":"image"}},"assets":{"image":{"type":"image","format":"png","data_base64":"aW1hZ2U="}},"future":{"keep":[1,2,3]} }"#;
        let out = flatten(rewrite(input, 8192).unwrap());
        let expected = String::from_utf8(input.to_vec())
            .unwrap()
            .replace("\"alias\"", "\"jev-latest\"");
        assert_eq!(out, expected.as_bytes());
        for state in [
            json!("text"),
            json!({"nested":[1,true]}),
            json!(["text",{"x":1}]),
        ] {
            let request = json!({"state":state,"questions":{"q":{"type":"noul"}}});
            let out: Value = serde_json::from_slice(&flatten(
                rewrite(&serde_json::to_vec(&request).unwrap(), 8192).unwrap(),
            ))
            .unwrap();
            assert_eq!(out["state"], state);
            assert_eq!(out["model"], "jev-latest");
        }
    }
    #[test]
    fn invalid_json_streaming_ambiguous_models_and_size_expansion_fail() {
        for input in [
            br#"{}"#.as_slice(),
            br#"[]"#,
            br#"{"state":null,"questions":{"q":{"type":"noul"}}}"#,
            br#"{"state":42,"questions":{"q":{"type":"noul"}}}"#,
            br#"{"state":"text","questions":{}}"#,
            br#"{"state":"text","questions":[]}"#,
            br#"{"state":"text","questions":{"q":{}},"stream":true}"#,
            br#"{"state":"text","questions":{"q":{}},"stream":"false"}"#,
            br#"{"model":"a","model":"b","state":"text","questions":{"q":{}}}"#,
            br#"{"model":"a","\u006dodel":"b","state":"text","questions":{"q":{}}}"#,
            br#"{"state":"text","questions":{"q":{}}"#,
        ] {
            assert!(
                rewrite(input, 8192).is_err(),
                "{}",
                String::from_utf8_lossy(input)
            );
        }
        let input = br#"{"state":"text","questions":{"q":{"type":"noul"}}}"#;
        assert!(rewrite(input, input.len()).is_err());
    }
    fn multipart(json: &str, tail: &[u8]) -> Bytes {
        let mut body = format!("--x\r\nContent-Disposition: form-data; name=\"request\"\r\nContent-Type: application/json\r\n\r\n{json}\r\n").into_bytes();
        body.extend_from_slice(tail);
        Bytes::from(body)
    }
    #[test]
    fn multipart_rewrites_json_instead_of_adding_a_model_part() {
        let input = multipart(r#"{"model":"alias","state":"photo","questions":{"q":{"type":"box"}},"assets":{"photo":{"type":"image","part":"photo"}}}"#, b"--x\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"photo.png\"\r\nContent-Type: image/png\r\n\r\n\0\xff\x01\r\n--x--\r\n");
        let out = flatten(
            typesafe::rewrite_multipart(
                input.clone(),
                "x",
                "jev-preview",
                &Bytes::from_static(br#""jev-preview""#),
                8192,
            )
            .unwrap(),
        );
        let parts = operations::multipart::parse(&out, "x").unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].name, "request");
        let request: Value = serde_json::from_slice(&out[parts[0].data.clone()]).unwrap();
        assert_eq!(request["model"], "jev-preview");
        assert_eq!(&out[parts[1].data.clone()], b"\0\xff\x01");
        assert!(
            typesafe::rewrite_multipart(
                input.clone(),
                "x",
                "jev-preview",
                &Bytes::from_static(br#""jev-preview""#),
                input.len()
            )
            .is_err()
        );
    }
    #[test]
    fn missing_misordered_or_duplicate_multipart_request_parts_fail() {
        for input in [
            Bytes::from_static(b"--x--\r\n"),
            Bytes::from_static(
                b"--x\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\nimage\r\n--x--\r\n",
            ),
            multipart(
                r#"{"state":"text","questions":{"q":{}}}"#,
                b"--x\r\nContent-Disposition: form-data; name=\"request\"\r\n\r\n{}\r\n--x--\r\n",
            ),
            multipart("{}", b"--x--\r\n"),
        ] {
            assert!(
                typesafe::rewrite_multipart(
                    input,
                    "x",
                    "jev-latest",
                    &Bytes::from_static(br#""jev-latest""#),
                    8192
                )
                .is_err()
            );
        }
    }
    #[test]
    fn only_explicit_single_true_opt_ins_are_forwarded() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer client-secret"),
        );
        headers.insert("cookie", HeaderValue::from_static("private"));
        assert!(typesafe::opt_in_headers(&headers).unwrap().is_empty());
        for name in [
            "typesafe-danger-zone-images",
            "typesafe-danger-zone-long-context",
        ] {
            headers.insert(name, HeaderValue::from_static("true"));
        }
        let out = typesafe::opt_in_headers(&headers).unwrap();
        assert_eq!(out.len(), 2);
        for value in ["false", "TRUE", "true, true", ""] {
            headers.insert(
                "typesafe-danger-zone-images",
                HeaderValue::from_str(value).unwrap(),
            );
            assert!(typesafe::opt_in_headers(&headers).is_err());
        }
        headers.insert(
            "typesafe-danger-zone-images",
            HeaderValue::from_static("true"),
        );
        headers.append(
            "typesafe-danger-zone-images",
            HeaderValue::from_static("true"),
        );
        assert!(typesafe::opt_in_headers(&headers).is_err());
    }
}

#[cfg(feature = "protocol-typesafe")]
mod byok_usage {
    use restai_kernel::{billing::BillingRecord, protocol::builtin_adapter};
    #[test]
    fn exact_counters_are_snapshots_and_escaped_keys_are_observed() {
        let adapter = builtin_adapter("typesafe-systemone").unwrap();
        let mut record = BillingRecord::default();
        for _ in 0..2 {
            adapter
                .observe_usage(
                    &mut record,
                    br#"{"us\u0061ge":{"input_tokens":120,"output_tokens":12}}"#,
                )
                .unwrap();
        }
        assert_eq!(record.input_tokens, Some(120));
        assert_eq!(record.output_tokens, Some(12));
        assert_eq!(record.total_tokens(), Some(132));
        assert_eq!(record.cached_input_tokens, None);
        record
            .observe(
                "typesafe-systemone",
                br#"{"usage":{"input_tokens":0,"output_tokens":0}}"#,
            )
            .unwrap();
        assert_eq!(record.total_tokens(), Some(0));
    }
    #[test]
    fn absent_and_partial_usage_remain_unknown() {
        for bytes in [
            br#"{}"#.as_slice(),
            br#"{"answers":{"q":{"usage":{"input_tokens":1,"output_tokens":2}}}}"#,
            br#"{"usage":{}}"#,
            br#"{"usage":{"input_tokens":5}}"#,
        ] {
            let mut record = BillingRecord::default();
            record.observe("typesafe-systemone", bytes).unwrap();
            assert_eq!(record.total_tokens(), None);
            assert_eq!(record.output_tokens, None);
        }
    }
    #[test]
    fn invalid_or_ambiguous_counters_never_mutate_a_previous_snapshot() {
        for bytes in [
            br#"{"usage":null}"#.as_slice(), br#"{"usage":[]}"#,
            br#"{"usage":{"input_tokens":-1,"output_tokens":2}}"#,
            br#"{"usage":{"input_tokens":1,"output_tokens":2,"total_tokens":1}}"#,
            br#"{"error":"failed","usage":{"input_tokens":1,"output_tokens":2}}"#,
            br#"{"success":true,"success":true,"usage":{"input_tokens":1,"output_tokens":2}}"#,
            br#"{"usage":{"input_tokens":1.5,"output_tokens":2}}"#,
            br#"{"usage":{"input_tokens":"1","output_tokens":2}}"#,
            br#"{"usage":{"input_tokens":true,"output_tokens":2}}"#,
            br#"{"usage":{"input_tokens":null,"output_tokens":2}}"#,
            br#"{"usage":{"input_tokens":18446744073709551615,"output_tokens":1}}"#,
            br#"{"usage":{"input_tokens":1,"input_tokens":2,"output_tokens":3}}"#,
            br#"{"usage":{"input_tokens":1,"\u0069nput_tokens":2,"output_tokens":3}}"#,
            br#"{"usage":{"input_tokens":1,"output_tokens":2},"us\u0061ge":{"input_tokens":3,"output_tokens":4}}"#,
            br#"{"usage":{"input_tokens":1,"output_tokens":2}"#,
        ] {
            let mut record = BillingRecord { input_tokens: Some(7), output_tokens: Some(8), ..Default::default() };
            let before = record.clone();
            assert!(record.observe("typesafe-systemone", bytes).is_err(), "{}", String::from_utf8_lossy(bytes));
            assert_eq!(record,before);
        }
    }
}
