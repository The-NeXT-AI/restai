#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]

use restai_kernel::{
    Result,
    protocol::{builtin_adapter, compatibility::Conversion, operations::*},
};
use serde_json::{Value, json};

const CHAT: &str = "openai";
const RESP: &str = "openai-responses";
const CLAUDE: &str = "anthropic";
const GOOGLE: &str = "gemini";
const INTER: &str = "gemini-interactions";

fn wire(source: &str, target: &str, mut body: Value, loose: bool) -> Result<Value> {
    body["model"] = json!("demo");
    let plan = Conversion::prepare(source, loose.then_some(target), &mut body)?;
    let mut r = builtin_adapter(source)?.decode_request(body)?;
    if loose {
        Conversion::adapt_request(target, &mut r, false);
    }
    plan.finish(builtin_adapter(target)?.encode_request(&r)?)
}
fn relaxed(source: &str, target: &str, body: Value) -> Value {
    assert!(
        wire(source, target, body.clone(), false).is_err(),
        "strict request unexpectedly accepted: {source}->{target}"
    );
    wire(source, target, body, true).unwrap_or_else(|e| panic!("{source}->{target}: {e}"))
}

#[test]
fn optional_storage_and_response_options_do_not_require_state() {
    let out = relaxed(
        RESP,
        CHAT,
        json!({"input":"keep","store":true,"storage_routing":"auto",
        "stream_options":{"include_obfuscation":true},"reasoning":{"summary":"auto","generate_summary":"auto","effort":"medium"}}),
    );
    assert_eq!(out["store"], false);
    assert_eq!(out["messages"][0]["content"], "keep");
    assert_eq!(out["reasoning_effort"], "medium");
    assert!(out.get("stream_options").is_none());
}

#[test]
fn image_detail_and_filename_are_hints_not_payload() {
    let data = "aGVsbG8=";
    for target in [CLAUDE, GOOGLE, INTER] {
        let body = json!({"messages":[{"role":"user","content":[
            {"type":"image_url","image_url":{"url":"data:image/png;base64,aGVsbG8=","detail":"high"}},
            {"type":"file","file":{"filename":"memo.pdf","file_data":"data:application/pdf;base64,bWVtbw=="}}]}]});
        let out = relaxed(CHAT, target, body).to_string();
        assert!(out.contains(data) && out.contains("bWVtbw=="));
        assert!(!out.contains("detail"));
        assert_eq!(out.contains("memo.pdf"), target == CLAUDE);
    }
}

#[test]
fn claude_document_context_and_cache_hints_are_separated() {
    let out = relaxed(
        CLAUDE,
        RESP,
        json!({"max_tokens":80,"messages":[{"role":"user","content":[
        {"type":"document","title":"doc","context":"preface","source":{"type":"text","media_type":"text/plain","data":"keep"},
        "cache_control":{"type":"ephemeral","ttl":"1h"},"citations":{"enabled":true}}]}]}),
    );
    let parts = &out["input"][0]["content"];
    assert_eq!(parts[0]["text"], "preface");
    assert_eq!(parts[1]["filename"], "doc");
    assert_eq!(parts[1]["file_data"], "data:text/plain;base64,a2VlcA==");
}

#[test]
fn thought_metadata_and_audio_transcript_preserve_assistant_turn() {
    let body = json!({"messages":[{"role":"assistant","content":null,"audio":{"id":"ref","transcript":"answer"},
        "reasoning_details":[{"type":"reasoning.encrypted","data":"opaque"}],"annotations":[]},
        {"role":"user","content":"again"}],"modalities":["text","audio"],"audio":{"voice":"alloy"}});
    for target in [RESP, CLAUDE, GOOGLE, INTER] {
        let out = relaxed(CHAT, target, body.clone()).to_string();
        assert!(out.contains("answer") && out.contains("again") && !out.contains("opaque"));
    }
}

#[test]
fn optional_provider_tools_do_not_hide_function_schemas() {
    let body = json!({"input":"keep","tools":[{"type":"code_interpreter","container":{"type":"auto"}},
        {"type":"function","name":"echo","defer_loading":true,"parameters":{"type":"object","properties":{"store":{"type":"string"}}}}]});
    let out = relaxed(RESP, CHAT, body.clone());
    assert_eq!(out["tools"].as_array().unwrap().len(), 1);
    assert_eq!(
        out["tools"][0]["function"]["parameters"]["properties"]["store"]["type"],
        "string"
    );
    let mut required = body;
    required["tool_choice"] = json!({"type":"code_interpreter"});
    assert!(wire(RESP, CHAT, required, true).is_err());
}

#[test]
fn google_generation_mixed_with_legacy_text_hints() {
    let out = relaxed(
        GOOGLE,
        CHAT,
        json!({"contents":[{"role":"user","parts":[{"text":"keep","partMetadata":{"debug":true}}]}],
        "generation_config":{"response_format":{"text":{"mime_type":"APPLICATION_JSON"}},
        "response_modalities":["TEXT"],"response_mime_type":"application/json"},"tool_config":{"include_server_side_tool_invocations":true}}),
    );
    assert_eq!(out["response_format"]["type"], "json_object");
    assert_eq!(out["messages"][0]["content"], "keep");
}
#[test]
fn interaction_step_metadata_and_text_results_are_portable() {
    let out = relaxed(
        INTER,
        CHAT,
        json!({"store":true,"input":[
        {"type":"user_input","id":"step","content":[{"type":"text","text":"ask"}]},
        {"type":"function_call","id":"call","name":"tool","arguments":{"id":"keep"}},
        {"type":"function_result","call_id":"call","result":[{"type":"text","text":"A"},{"type":"text","text":"B"}]}]}),
    );
    assert_eq!(out["messages"][2]["content"], "AB");
    assert_eq!(out["messages"][2]["tool_call_id"], "call");
    assert!(
        out["messages"][1]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap()
            .contains("keep")
    );
}
#[test]
fn interactions_skip_unreplayable_thoughts_but_keep_answer_and_tool_output() {
    let out = relaxed(
        RESP,
        INTER,
        json!({"input":[
        {"type":"reasoning","summary":[{"type":"summary_text","text":"private"}]},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"keep"}]},
        {"type":"function_call","call_id":"t","name":"echo","arguments":"{}"},
        {"type":"function_call_output","call_id":"t","output":[{"type":"input_text","text":"out"}]}]}),
    );
    assert!(!out.to_string().contains("private"));
    assert_eq!(out["input"][0]["content"][0]["text"], "keep");
    assert_eq!(out["input"][2]["result"], "out");
}
#[test]
fn safety_missing_inputs_and_caps_still_fail() {
    for (s, t, request) in [
        (
            CHAT,
            GOOGLE,
            json!({"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"https://example.org/unknown"}}]}]}),
        ),
        (
            RESP,
            CHAT,
            json!({"input":"hi","previous_response_id":"required"}),
        ),
        (RESP, GOOGLE, json!({"input":"hi","background":true})),
        (
            CLAUDE,
            CHAT,
            json!({"messages":[{"role":"user","content":"hi"}],"safeguards":{"enabled":true}}),
        ),
        (
            INTER,
            CHAT,
            json!({"input":"hi","previous_interaction_id":"required"}),
        ),
        (
            GOOGLE,
            CHAT,
            json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"cachedContent":"required"}),
        ),
        (
            CHAT,
            RESP,
            json!({"messages":[{"role":"user","content":"hi"}],"max_tokens":8}),
        ),
    ] {
        assert!(wire(s, t, request, true).is_err());
    }
}

fn op(source: &str, target: &str, mut input: Value, model: &str) -> Result<Value> {
    let spec = |name| specs().into_iter().find(|s| s.name == name).unwrap();
    let (source, target) = (spec(source), spec(target));
    adapt_options(source, target, &mut input, model);
    convert_json_request(source, target, &input, model)
}

#[test]
fn images_skip_render_hints_and_cap_the_result_count() {
    let out=op("openai-images","imagen-images",json!({"prompt":"keep","n":10,"background":"opaque",
        "complexity":"high","reasoning":{"effort":"low"},"partial_images":2,"store":true,"safety_identifier":"id"}),"fixed").unwrap();
    assert_eq!(
        out,
        json!({"instances":[{"prompt":"keep"}],"parameters":{"sampleCount":8}})
    );
    assert!(
        op(
            "openai-images",
            "gemini-images",
            json!({"prompt":"x","stream":true}),
            "fixed"
        )
        .is_err()
    );
}

#[test]
fn google_media_falls_back_without_changing_format_or_text() {
    let out=op("gemini-images","openai-images",json!({"contents":[{"role":"user","parts":[{"text":"paint"}]}],
        "generationConfig":{"responseModalities":["IMAGE"],"imageConfig":{"aspectRatio":"16:9","imageSize":"4K"}}}),"gpt-image-1").unwrap();
    assert_eq!(out["prompt"], "paint");
    assert!(out.get("size").is_none());
    let out=op("gemini-speech","openai-speech",json!({"contents":[{"role":"user","parts":[{"text":"A","speechMetadata":{"style":"warm"}},{"text":"B"}]}],
        "generationConfig":{"responseModalities":["AUDIO"],"speechConfig":{"voiceConfig":{"prebuiltVoiceConfig":{"voiceName":"alloy"}}}}}),"tts-1").unwrap();
    assert_eq!(out["input"], "AB");
}

#[test]
fn optional_controls_work_across_all_twenty_directions() {
    let mut errors = vec![];
    let mut cases = 0;
    let protocols = [CHAT, RESP, CLAUDE, GOOGLE, INTER];
    for source in protocols {
        let (base, options) = match source {
            CHAT => (
                json!({"messages":[{"role":"user","content":"keep"}]}),
                vec![
                    json!({"store":true}),
                    json!({"stream_options":{"include_usage":true}}),
                    json!({"max_tokens":256,"max_completion_tokens":128}),
                    json!({"reasoning_effort":"high"}),
                    json!({"reasoning_effort":"none"}),
                    json!({"thinking_budget":256}),
                    json!({"enable_thinking":false}),
                    json!({"reasoning":{"enabled":true,"exclude":true}}),
                    json!({"n":4,"seed":12,"verbosity":"high","logprobs":true,"top_logprobs":3}),
                    json!({"modalities":["text","audio"],"audio":{"voice":"alloy","format":"pcm16"}}),
                    json!({"messages":[{"role":"user","content":[{"type":"text","text":"keep"},
                    {"type":"image_url","image_url":{"url":"https://example.org/image.PNG?f=.jpg","detail":"auto"}}]}]}),
                    json!({"tools":[{"type":"function","function":{"name":"f","strict":true,"parameters":{"type":"object"}}}]}),
                ],
            ),
            RESP => (
                json!({"input":"keep"}),
                vec![
                    json!({"store":true,"background":false,"background_options":{}}),
                    json!({"max_tool_calls":1}),
                    json!({"text":{"verbosity":"high"}}),
                    json!({"reasoning":{"effort":"none","summary":"detailed"}}),
                    json!({"include":["reasoning.encrypted_content"],"stream_options":{"include_obfuscation":true}}),
                    json!({"input":[{"type":"reasoning","summary":[]},{"role":"user","content":"keep"}]}),
                    json!({"tools":[{"type":"web_search","filters":{"allowed_domains":["example.org"]}}]}),
                    json!({"tools":[{"type":"file_search","vector_store_ids":["private"]}],"tool_choice":"none"}),
                ],
            ),
            CLAUDE => (
                json!({"messages":[{"role":"user","content":"keep"}],"max_tokens":4096}),
                vec![
                    json!({"safeguards":{"enabled":false}}),
                    json!({"metadata":{"user_id":"id","other":"x"}}),
                    json!({"service_tier":"standard_only"}),
                    json!({"speed":"fast","inference_geo":"global"}),
                    json!({"thinking":{"type":"enabled","budget_tokens":1024,"display":"omitted"}}),
                    json!({"thinking":{"type":"disabled"}}),
                    json!({"output_config":{"effort":"max"}}),
                    json!({"tools":[{"type":"web_search_20250305","name":"web_search","max_uses":1}]}),
                ],
            ),
            GOOGLE => (
                json!({"contents":[{"role":"user","parts":[{"text":"keep"}]}]}),
                vec![
                    json!({"store":true,"serviceTier":"flex","labels":{"key":"value"}}),
                    json!({"generationConfig":{"candidateCount":2,"responseLogprobs":true,"logprobs":5}}),
                    json!({"generationConfig":{"thinkingConfig":{"thinkingBudget":512,"includeThoughts":false}}}),
                    json!({"generationConfig":{"thinkingConfig":{"thinkingBudget":0}}}),
                    json!({"generationConfig":{"responseModalities":["TEXT","IMAGE"]}}),
                    json!({"generationConfig":{"responseFormat":{"text":{"mimeType":"APPLICATION_JSON"}},"responseSchema":{"type":"object"}}}),
                    json!({"tools":[{"codeExecution":{}}],"toolConfig":{"functionCallingConfig":{"mode":"NONE"}}}),
                ],
            ),
            INTER => (
                json!({"input":"keep"}),
                vec![
                    json!({"store":true,"background":false}),
                    json!({"generation_config":{"thinking_summaries":"none"}}),
                    json!({"generation_config":{"thinking_level":"high","stream_function_call_arguments":true}}),
                    json!({"response_format":[{"type":"text"},{"type":"image"}]}),
                    json!({"generation_config":{"image_config":{"aspect_ratio":"16:9"}}}),
                    json!({"tools":[{"type":"code_execution"}],"generation_config":{"tool_choice":"none"}}),
                ],
            ),
            _ => unreachable!(),
        };
        for target in protocols.into_iter().filter(|&t| t != source) {
            for option in &options {
                cases += 1;
                let mut v = base.clone();
                v.as_object_mut()
                    .unwrap()
                    .extend(option.as_object().unwrap().clone());
                match wire(source, target, v, true) {
                    Ok(out) => assert!(out.to_string().contains("keep"), "{out}"),
                    Err(e) => errors.push(format!("{source}->{target} {option} {e}")),
                }
            }
        }
    }
    assert_eq!(cases, 164);
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn smallest_cap_and_schema_survive_legacy_aliases() {
    let out = relaxed(
        CHAT,
        RESP,
        json!({"messages":[{"role":"user","content":"hi"}],
        "max_tokens":128,"max_completion_tokens":256}),
    );
    assert_eq!(out["max_output_tokens"], 128);
    let out = relaxed(
        GOOGLE,
        CHAT,
        json!({"contents":[{"parts":[{"text":"hi"}]}],
        "max_tokens":128,"generationConfig":{"maxOutputTokens":64,
        "responseFormat":{"text":{"mimeType":"APPLICATION_JSON"}},"responseSchema":{"type":"OBJECT",
            "properties":{"data":{"type":"STRING"}}}}}),
    );
    assert_eq!(out["max_tokens"], 64);
    assert_eq!(
        out["response_format"]["json_schema"]["schema"]["properties"]["data"]["type"],
        "string"
    );
    let out = relaxed(
        CLAUDE,
        CHAT,
        json!({"max_tokens":64,"messages":[{"role":"user","content":"hi"}],
        "thinking":{"type":"enabled","budget_tokens":32}}),
    );
    assert_eq!(out["max_tokens"], 64);
    assert_eq!(out["reasoning_effort"], "low");
}

#[test]
fn tool_restrictions_never_expand_permissions_or_forward_server_secrets() {
    for choice in ["auto", "none"] {
        let out = wire(
            CLAUDE,
            GOOGLE,
            json!({"messages":[{"role":"user","content":"keep"}],
            "tool_choice":{"type":choice},"mcp_servers":[{"authorization_token":"secret"}],
            "tools":[{"type":"web_search_20250305","name":"web_search","max_uses":1},
                     {"name":"f","input_schema":{"type":"object"}}]}),
            true,
        )
        .unwrap();
        assert_eq!(out["tools"].as_array().unwrap().len(), 1);
        assert_eq!(out["tools"][0]["functionDeclarations"][0]["name"], "f");
        assert!(!out.to_string().contains("secret"));
    }
    let out = wire(
        RESP,
        GOOGLE,
        json!({"input":"keep","tool_choice":"none",
        "tools":[{"type":"web_search"}]}),
        true,
    )
    .unwrap();
    assert!(out.get("tools").is_none());
}

#[test]
fn resolved_claude_model_keeps_only_the_named_tool_and_adapts_manual_thinking() {
    let mut body = json!({"model":"alias","messages":[{"role":"user","content":"hi"}],
        "tools":[{"type":"function","function":{"name":"keep","parameters":{"type":"object"}}},
        {"type":"function","function":{"name":"other","parameters":{"type":"object"}}}],
        "tool_choice":{"type":"function","function":{"name":"keep"}},
        "thinking":{"type":"enabled","budget_tokens":1024},"max_tokens":64});
    let plan = Conversion::prepare(CHAT, Some(CLAUDE), &mut body).unwrap();
    let mut r = builtin_adapter(CHAT).unwrap().decode_request(body).unwrap();
    r.model = "claude-sonnet-5-6".into();
    Conversion::adapt_request(CLAUDE, &mut r, true);
    let out = plan
        .finish(builtin_adapter(CLAUDE).unwrap().encode_request(&r).unwrap())
        .unwrap();
    assert_eq!(out["thinking"], json!({"type":"adaptive"}));
    assert_eq!(out["tool_choice"]["type"], "auto");
    assert_eq!(out["tools"].as_array().unwrap().len(), 1);
    assert_eq!(out["tools"][0]["name"], "keep");
    assert_eq!(out["max_tokens"], 64);
}

#[test]
fn media_and_retrieval_keep_explicit_outputs_and_overrides() {
    let embed = |body| op("openai-embeddings", "cohere-embeddings", body, "embed-v4.0");
    assert_eq!(
        embed(json!({"input":"sample","user":"id"})).unwrap()["input_type"],
        "search_document"
    );
    assert_eq!(
        embed(json!({"input":"sample","input_type":"search_query"})).unwrap()["input_type"],
        "search_query"
    );
    assert!(embed(json!({"input":[42]})).is_err());
    let out = op(
        "cohere-rerank",
        "dashscope-rerank",
        json!({"query":"hi","documents":[{"text":"keep"}],
        "rank_fields":["text"],"priority":1,"relevant_spans":{"enabled":true}}),
        "fixed",
    )
    .unwrap();
    assert_eq!(out["input"]["documents"][0], "keep");
    let out=op("gemini-images","openai-images",json!({"contents":[{"parts":[{"text":"keep","thoughtSignature":"opaque"}]}],
        "generationConfig":{"responseFormat":{"image":{"aspectRatio":"ASPECT_RATIO_ONE_BY_ONE","imageSize":"IMAGE_SIZE_ONE_K","mimeType":"IMAGE_PNG"}},
            "responseModalities":["IMAGE"],"imageConfig":{"imageSize":"4K"}}}),"gpt-image-1").unwrap();
    assert_eq!(out["size"], "1024x1024");
    assert_eq!(out["output_format"], "png");
    let out = op(
        "imagen-images",
        "openai-images",
        json!({"instances":[{"prompt":"keep"}],
        "parameters":{"sampleCount":10,"aspectRatio":"16:9","enhancePrompt":true}}),
        "gpt-image-1",
    )
    .unwrap();
    assert_eq!(out["n"], 8);
}

#[test]
fn ranking_only_forwards_selected_fields_and_keeps_token_limits() {
    let rank = |options| op("cohere-rerank", "dashscope-rerank", options, "fixed");
    let mut body = json!({"query":"hi","documents":[{"title":"A","main":"B","secret":"private"}],
        "rank_fields":["title","main","main"]});
    let out = rank(body.clone()).unwrap();
    assert_eq!(out["input"]["documents"], json!(["A\nB"]));
    assert!(!out.to_string().contains("private"));
    body["rank_fields"] = json!(["missing"]);
    assert!(rank(body.clone()).is_err());
    body["rank_fields"] = json!(["title"]);
    body["max_tokens_per_doc"] = json!(32);
    assert!(rank(body).is_err());
}

#[test]
fn plain_chat_owned_matches_borrowed_and_preserves_validation() {
    let chat = builtin_adapter(CHAT).unwrap();
    let claude = builtin_adapter(CLAUDE).unwrap();
    let path = "/v1/chat/completions";
    let mut body = json!({"model":"demo","messages":[
        {"role":"system","content":"rules"},
        {"role":"user","content":"引号\"\n\\\u{0000}"},
        {"role":"assistant","content":""},
        {"role":"developer","content":"instructions"},
        {"role":"user","content":"next"}
    ]});
    for stream in [false, true] {
        body["stream"] = json!(stream);
        for params in [
            json!({}),
            json!({"max_tokens":1,"temperature":0.25,"top_p":0.75}),
        ] {
            let mut input = body.clone();
            input
                .as_object_mut()
                .unwrap()
                .extend(params.as_object().unwrap().clone());
            let mut buf = serde_json::to_vec(&input).unwrap();
            let (_, borrowed) = chat.decode_request_buffer(&mut buf, path).unwrap();
            let original = input.clone();
            let plan = Conversion::prepare(CHAT, Some(CLAUDE), &mut input).unwrap();
            assert!(plan.adjustments().is_empty());
            assert_eq!(input, original);
            let owned = chat.decode_request(input).unwrap();
            assert_eq!(json!(owned), json!(borrowed));
            assert_eq!(
                plan.finish(claude.encode_request(&owned).unwrap()).unwrap(),
                claude.encode_request(&borrowed).unwrap()
            );
        }
    }
    for patch in [
        json!({"stream":null}),
        json!({"temperature":false}),
        json!({"top_p":"bad"}),
        json!({"max_tokens":0}),
        json!({"messages":[]}),
        json!({"messages":[{"role":"bogus","content":"x"}]}),
    ] {
        let mut input = body.clone();
        input
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        let mut buf = serde_json::to_vec(&input).unwrap();
        assert!(chat.decode_request_buffer(&mut buf, path).is_err());
        assert!(chat.decode_request(input.clone()).is_err());
        assert!(wire(CHAT, CLAUDE, input, true).is_err());
    }
}

#[test]
fn plain_chat_extensions_still_use_compatibility_rules() {
    let mut input = json!({"model":"m","max_tokens":100,"max_completion_tokens":7,
         "messages":[{"role":"user","name":"a","content":"hi"}],"vendor":1});
    let plan = Conversion::prepare(CHAT, Some(CLAUDE), &mut input).unwrap();
    assert!(plan.adjustments().contains(&"token_limit"));
    assert!(plan.adjustments().contains(&"vendor_extension"));
    assert!(input["messages"][0].get("name").is_none());
    let r = builtin_adapter(CHAT)
        .unwrap()
        .decode_request(input)
        .unwrap();
    assert_eq!(r.max_tokens, Some(7));
    let unresolved =
        json!({"messages":[{"role":"user","content":"x"}],"previous_response_id":"unresolved"});
    assert!(wire(CHAT, CLAUDE, unresolved, true).is_err());
}
