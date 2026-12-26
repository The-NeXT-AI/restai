//! Shared-provider references are protocol fields, not arbitrary business keys.
use restai_kernel::{json, protocol::media::reject_shared_references};
use serde_json::{Value, json as value};

fn check(value: &Value) -> restai_kernel::Result<()> {
    reject_shared_references(json::Ref::Compat(value))
}

#[test]
fn provider_resource_references_are_rejected_in_wire_containers() {
    for request in [
        value!({"images":[{"file_id":"file_private"}]}),
        value!({"image":{"file_id":"file_private"}}),
        value!({"mask":{"file_id":"file_private"}}),
        value!({"instances":[{"referenceImages":[{"image":{"file_id":"file_private"}}]}]}),
        value!({"instances":[{"video":{"file_uri":"gs://private/video"}}]}),
        value!({"cachedContent":"cachedContents/private"}),
        value!({"cached_content":"cachedContents/private"}),
        value!({"type":"tool_use","input":[{"type":"input_file","file_id":"private"}]}),
        value!({"contents":[{"parts":[{"file_data":{"file_uri":"gs://private/file"}}]}]}),
        value!({"previous_response_id":"resp_private"}),
        value!({"prompt_cache_options":{"comparison_response_id":"resp_private"}}),
        value!({"continuationToken":"private"}),
        value!({"previous_request_id":"req_private"}),
        value!({"encrypted_edit_state":"private"}),
        value!({"markup":{"file_id":"private"}}),
        value!({"previous_interaction_id":"int_private"}),
        value!({"input":[{"type":"item_reference","id":"item_private"}]}),
        value!({"input":[{"type":"message","content":[{"type":"input_file","file_id":"file_private"}]}]}),
        value!({"messages":[{"role":"user","content":[{"type":"file","file":{"file_id":"file_private"}}]}]}),
        value!({"messages":[{"role":"user","content":[{"type":"document","source":{"type":"file","file_id":"file_private"}}]}]}),
        value!({"contents":[{"parts":[{"fileData":{"fileUri":"gs://private/file"}}]}]}),
        value!({"tools":[{"type":"file_search","vector_store_ids":["vs_private"]}]}),
        value!({"tool_resources":{"code_interpreter":{"file_ids":["file_private"]}}}),
        value!({"tools":[{"type":"code_interpreter","container":"container_private"}]}),
    ] {
        assert!(check(&request).is_err(), "{request}");
        let bytes = serde_json::to_vec(&request).unwrap();
        assert!(
            json::with_slice(&bytes, reject_shared_references).is_err(),
            "{request}"
        );
    }
}

#[test]
fn tool_schemas_metadata_and_function_payloads_are_not_provider_references() {
    let business = value!({"file_id":"business-id","conversation":"business-thread",
        "container":"business-container","type":"item_reference",
        "content":{"file_id":"nested-business-id"},
        "images":[{"file_id":"business-image"}],"mask":{"file_id":"business-mask"}});
    for request in [
        value!({"tools":[{"type":"function","function":{"name":"lookup","parameters":{
            "type":"object","properties":{"file_id":{"type":"string"},
            "conversation":{"type":"string"},"container":{"type":"string"}},
            "examples":[business.clone()]}}}]}),
        value!({"tools":[{"name":"lookup","input_schema":{"properties":{"file_id":{"type":"string"}}}}]}),
        value!({"tools":[{"functionDeclarations":[{"name":"lookup","parameters":{"properties":{"file_id":{"type":"string"}}}}]}]}),
        value!({"metadata":business.clone()}),
        value!({"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"lookup","input":business.clone()}]}]}),
        value!({"input":[{"type":"function_result","name":"lookup","call_id":"call_1","result":business.clone()}]}),
        value!({"contents":[{"parts":[{"functionCall":{"name":"lookup","args":business.clone()}},
            {"functionResponse":{"name":"lookup","response":business.clone()}}]}]}),
    ] {
        check(&request).unwrap_or_else(|e| panic!("{request}: {e}"));
        let bytes = serde_json::to_vec(&request).unwrap();
        json::with_slice(&bytes, reject_shared_references).unwrap();
    }
}
