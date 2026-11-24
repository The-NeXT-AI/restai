use bytes::{Buf, Bytes};
use restai_kernel::protocol::{builtin_adapter, operations::*};
#[cfg(feature = "protocol-openai")]
use serde_json::json;
#[cfg(feature = "protocol-openai")]
fn spec(name: &str) -> Spec {
    specs().into_iter().find(|s| s.name == name).unwrap()
}
#[cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
#[test]
fn images_map_openai_gemini_and_imagen() {
    let a = spec("openai-images");
    let g = spec("gemini-images");
    let i = spec("imagen-images");
    let request = json!({"model":"a","prompt":"draw cat","response_format":"b64_json"});
    let v = convert_json_request(a, g, &request, "b").unwrap();
    assert_eq!(
        v["generationConfig"]["responseModalities"],
        json!(["TEXT", "IMAGE"])
    );
    let v = convert_json_request(a, i, &request, "b").unwrap();
    assert_eq!(v["instances"][0]["prompt"], "draw cat");
    let response =
        json!({"predictions":[{"mimeType":"image/png","bytesBase64Encoded":"aGVsbG8="}]});
    let response = convert_json_response(i, a, &response, &request, "b").unwrap();
    assert_eq!(response["data"][0]["b64_json"], "aGVsbG8=");
    assert!(convert_json_request(a, g, &json!({"prompt":"x","quality":"high"}), "b").is_err());
    assert!(
        convert_json_response(
            i,
            a,
            &json!({"predictions":[{"mimeType":"image/png","bytesBase64Encoded":"aGVsbG8="}]}),
            &json!({"response_format":"url"}),
            "b"
        )
        .is_err()
    );
}
#[cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
#[test]
fn speech_pcm_wav_and_no_fake_mp3_transcoding() {
    let a = spec("openai-speech");
    let g = spec("gemini-speech");
    assert!(
        convert_json_request(
            a,
            g,
            &json!({"input":"hello","voice":"provider-voice","response_format":"mp3"}),
            "m"
        )
        .is_err()
    );
    let request = convert_json_request(
        a,
        g,
        &json!({"input":"hello","voice":"provider-voice","response_format":"wav"}),
        "m",
    )
    .unwrap();
    assert_eq!(
        request["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"],
        "provider-voice"
    );
    let response = json!({"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"audio/L16;codec=pcm;rate=24000","data":"AQACAA=="}}]}}]});
    let pcm = speech_bytes(&response, 100, false).unwrap();
    assert_eq!(pcm, [1, 0, 2, 0]);
    let wav = speech_bytes(&response, 100, true).unwrap();
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(&wav[44..], pcm);
    assert!(speech_bytes(&response, 3, true).is_err());
}
#[cfg(feature = "protocol-openai")]
#[test]
fn embeddings_have_explicit_input_semantics() {
    let a = spec("openai-embeddings");
    let c = spec("cohere-embeddings");
    let v = convert_json_request(
        a,
        c,
        &json!({"input":["hello","world"],"input_type":"search_document"}),
        "m",
    )
    .unwrap();
    assert_eq!(v["texts"], json!(["hello", "world"]));
    assert_eq!(v["input_type"], "search_document");
    assert!(convert_json_request(a, c, &json!({"input":"x"}), "m").is_err());
    let out = convert_json_response(
        c,
        a,
        &json!({"embeddings":{"float":[[0.1,0.2]]},"meta":{"billed_units":{"input_tokens":3}}}),
        &json!({}),
        "m",
    )
    .unwrap();
    assert_eq!(out["usage"]["total_tokens"], 3);
    assert!(convert_json_request(a, c, &json!({"input":[1,2,3]}), "m").is_err());
}
#[test]
fn resource_binding_rejects_path_traversal_and_arbitrary_urls() {
    assert_eq!(
        resource_id("/v1/videos/{id}/content", "/v1/videos/video_1/content"),
        Some(Some("video_1"))
    );
    for id in ["../x", "a/b", "a%2Fb", "a?b", "https://evil/"] {
        assert!(resource_id("/v1/videos/{id}", &format!("/v1/videos/{id}")).is_none());
    }
    let url = url::Url::parse("https://provider.example/v1/videos/{id}/content").unwrap();
    let out = bind_resource(url, Some("video_1")).unwrap();
    assert_eq!(
        out.as_str(),
        "https://provider.example/v1/videos/video_1/content"
    );
    assert!(bind_query(out, Operation::VideoContent, "api_key=secret").is_err());
}
#[test]
fn borrowed_multipart_preserves_binary_and_handles_model_insert() {
    let input=Bytes::from_static(b"--abc\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n\x00\x01\xff\r\n--abc\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nold\r\n--abc--\r\n");
    let parts = multipart::parse(&input, "abc").unwrap();
    assert_eq!(&input[parts[0].data.clone()], b"\x00\x01\xff");
    let mut chain = multipart::rewrite_model(input.clone(), "abc", "new").unwrap();
    assert!(chain.chunks_vectored(&mut [std::io::IoSlice::new(&[]); 8]) >= 2);
    let bytes = chain.copy_to_bytes(chain.remaining());
    let parts = multipart::parse(&bytes, "abc").unwrap();
    assert_eq!(&bytes[parts[0].data.clone()], b"\x00\x01\xff");
    assert_eq!(&bytes[parts[1].data.clone()], b"new");
    let input = Bytes::from_static(
        b"--abc\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nx\r\n--abc--\r\n",
    );
    let mut out = multipart::rewrite_model(input, "abc", "m").unwrap();
    let bytes = out.copy_to_bytes(out.remaining());
    let parts = multipart::parse(&bytes, "abc").unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[1].name, "model");
}
#[test]
fn multipart_ambiguity_and_bad_boundaries_fail() {
    for ct in [
        "application/json",
        "multipart/form-data",
        "multipart/form-data; boundary=abc; boundary=def",
        "multipart/form-data; boundary=bad space",
    ] {
        assert!(multipart::boundary(ct).is_err());
    }
    assert!(multipart::parse(b"--abc\r\nmissing headers", "abc").is_err());
    let body=Bytes::from_static(b"--x\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\na\r\n--x\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nb\r\n--x--\r\n");
    assert!(multipart::rewrite_model(body, "x", "m").is_err());
}
#[test]
fn operation_registration_respects_compiled_features() {
    assert_eq!(
        builtin_adapter("openai-speech").is_ok(),
        cfg!(feature = "protocol-openai")
    );
    assert_eq!(
        builtin_adapter("veo-videos").is_ok(),
        cfg!(feature = "protocol-gemini")
    );
}

#[cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
#[test]
fn image_text_and_usage_metadata_are_not_silently_lost() {
    let out=convert_json_response(spec("gemini-images"),spec("openai-images"),&json!({"candidates":[{"content":{"role":"model","parts":[{"text":"caption"},{"inlineData":{"mimeType":"image/png","data":"aGVsbG8="}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":7}}),&json!({"response_format":"b64_json"}),"model").unwrap();
    assert_eq!(
        out["restai"]["provider_metadata"]["candidates"][0]["content"]["parts"][0]["text"],
        "caption"
    );
    assert_eq!(
        out["restai"]["provider_metadata"]["usageMetadata"]["promptTokenCount"],
        7
    );
    assert!(
        out["restai"]["provider_metadata"]
            .to_string()
            .find("aGVsbG8=")
            .is_none()
    );
}

#[test]
fn resource_templates_are_validated_before_any_paid_dispatch() {
    for path in ["/x/{id}", "/x/{id}/content"] {
        validate_template(path, true).unwrap();
    }
    for path in [
        "/x/no-placeholder",
        "/x/{id}/{id}",
        "/x/prefix{id}",
        "/x/{id}suffix",
        "/x/{other}",
    ] {
        assert!(validate_template(path, true).is_err(), "{path}");
    }
    assert!(validate_template("/x/{id}", false).is_err());
    assert!(
        bind_resource(
            url::Url::parse("https://provider.test/x/{id}").unwrap(),
            Some("")
        )
        .is_err()
    );
}

#[test]
fn rewriting_large_uploads_shares_file_storage_instead_of_copying_binary() {
    let mut bytes =
        b"--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"x.wav\"\r\n\r\n"
            .to_vec();
    bytes.extend(std::iter::repeat_n(b'a', 1024 * 1024));
    bytes.extend_from_slice(
        b"\r\n--x\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nold\r\n--x--\r\n",
    );
    let bytes = Bytes::from(bytes);
    let pointer = bytes.as_ptr();
    let info = allocation_counter::measure(|| {
        let out = multipart::rewrite_model(bytes.clone(), "x", "new").unwrap();
        assert_eq!(out.into_iter().next().unwrap().as_ptr(), pointer);
    });
    assert!(info.bytes_total < 4096, "{info:?}");
}

#[cfg(feature = "protocol-openai")]
#[test]
fn native_json_conversion_rejects_nonobjects_instead_of_panicking() {
    let s = spec("openai-images");
    for value in [json!([]), json!(null), json!("text")] {
        assert!(convert_json_request(s, s, &value, "m").is_err());
    }
}

#[cfg(feature = "protocol-openai")]
#[test]
fn dashscope_retrieval_preserves_legacy_wire_and_response_shapes() {
    let openai = spec("openai-embeddings");
    let embeddings = spec("dashscope-embeddings");
    let prompt = json!({"model":"public","input":["hello"],"dimensions":2});
    assert_eq!(
        convert_json_request(openai, embeddings, &prompt, "qwen3-vl-embedding").unwrap(),
        json!({"model":"qwen3-vl-embedding","input":{"contents":[{"text":"hello"}]},"parameters":{"dimension":2}})
    );
    let output = json!({"output":{"embeddings":[{"index":0,"type":"text","embedding":[0.25,-0.5]}]},"usage":{"input_tokens":3}});
    assert_eq!(
        convert_json_response(embeddings, openai, &output, &prompt, "qwen3-vl-embedding").unwrap(),
        json!({"object":"list","model":"qwen3-vl-embedding","data":[{"object":"embedding","index":0,"embedding":[0.25,-0.5]}],"usage":{"prompt_tokens":3,"total_tokens":3}})
    );
    for invalid in [
        json!({"input":["a","b"]}),
        json!({"input":"a","encoding_format":"base64"}),
    ] {
        assert!(convert_json_request(openai, embeddings, &invalid, "qwen3-vl-embedding").is_err());
    }

    let cohere = spec("cohere-rerank");
    let rerank = spec("dashscope-rerank");
    let query = json!({"query":"q","documents":[{"text":"a"},"b"],"return_documents":true});
    assert_eq!(
        convert_json_request(cohere, rerank, &query, "qwen3-vl-rerank").unwrap(),
        json!({"model":"qwen3-vl-rerank","input":{"query":"q","documents":["a","b"]},"parameters":{"top_n":2,"return_documents":true}})
    );
    let results = json!([{"index":1,"relevance_score":0.9,"document":{"text":"b"}}]);
    let output = json!({"output":{"results":results},"usage":{"input_tokens":4}});
    assert_eq!(
        convert_json_response(rerank, cohere, &output, &query, "qwen3-vl-rerank").unwrap(),
        json!({"results":results,"meta":{"billed_units":{"input_tokens":4}}})
    );
    assert!(
        convert_json_request(
            cohere,
            rerank,
            &json!({"query":"q","documents":["a"],"top_n":2}),
            "qwen3-vl-rerank"
        )
        .is_err()
    );
}
