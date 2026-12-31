#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use restai::{
    plugin::Registry,
    server_tools::{McpServerConfig, ServerToolsConfig, ToolProfile, ToolRoute},
};
use restai_embed::{AuthPolicy, EmbeddedGateway, GatewayConfig, Route};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinHandle};
struct Server {
    url: String,
    task: JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn mock<F, Fut>(f: F) -> Server
where
    F: Fn(Request<Incoming>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Response<Full<Bytes>>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {accepted=listener.accept()=>{let(socket,_)=accepted.unwrap();let f=f.clone();connections.spawn(async move{let service=service_fn(move|r|{let future=f(r);async move{Ok::<_,Infallible>(future.await)}});let _=hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(socket),service).await;});},Some(_)=connections.join_next(),if !connections.is_empty()=>{}}
        }
    });
    Server { url, task }
}
fn reply(v: Value) -> Response<Full<Bytes>> {
    Response::builder()
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(v.to_string())))
        .unwrap()
}
#[derive(Default)]
struct McpOptions {
    legacy: bool,
    sse: bool,
    delay: bool,
    bad_result: bool,
    bad_schema: bool,
    input_required: bool,
    fail_modern: bool,
    wrong_id: bool,
    paging_cycle: bool,
    expected_token: Option<String>,
    durable_journal: Option<std::path::PathBuf>,
}
struct Mcp {
    server: Server,
    calls: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<Value>>>,
    started: Arc<tokio::sync::Notify>,
}
async fn mcp(o: McpOptions) -> Mcp {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let seen = Arc::new(Mutex::new(vec![]));
    let s = seen.clone();
    let started = Arc::new(tokio::sync::Notify::new());
    let start = started.clone();
    let o = Arc::new(o);
    let server=mock(move|req|{let(c,s,start,o)=(c.clone(),s.clone(),start.clone(),o.clone());async move{
  if req.method()==http::Method::DELETE {assert!(req.headers().get("mcp-session-id").is_some());return Response::builder().status(204).body(Full::new(Bytes::new())).unwrap();}
  let headers=req.headers().clone();
  if let Some(token)=&o.expected_token {assert_eq!(headers["authorization"].to_str().unwrap(),format!("Bearer {token}"));}
let v:Value=serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
  s.lock().unwrap().push(v.clone());let method=v["method"].as_str().unwrap();
  if method=="server/discover" && o.fail_modern{return Response::builder().status(400).header("content-type","application/json").body(Full::new(Bytes::from(json!({"jsonrpc":"2.0","id":v["id"],"error":{"code":-32020,"message":"header mismatch"}}).to_string()))).unwrap();}
  if method=="server/discover" && o.legacy{return Response::builder().status(400).header("content-type","application/json").body(Full::new(Bytes::from(json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"missing initialization/session"}}).to_string()))).unwrap();}
  if method=="notifications/initialized" {assert_eq!(headers["mcp-session-id"],"session-one");return Response::builder().status(202).body(Full::new(Bytes::new())).unwrap();}
  if !o.legacy{assert_eq!(headers["mcp-protocol-version"],"2026-07-28");assert_eq!(headers["mcp-method"],method);assert_eq!(v["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],"2026-07-28");assert!(v["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"].is_object());assert!(headers.get("mcp-session-id").is_none());}
  let mut result=match method {
   "server/discover"=>json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}),
   "initialize"=>json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"1"}}),
   "tools/list"=>{let schema=if o.bad_schema{json!({"type":"object","patternProperties":{}})}else{json!({"type":"object","properties":{"q":{"type":"string","minLength":1,"x-mcp-header":"Query"}},"required":["q"],"additionalProperties":false})};json!({"tools":[{"name":"search","description":"Search documents","inputSchema":schema,"outputSchema":{"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"]}}]})},
   "tools/call"=>{
    if let Some(path)=&o.durable_journal { let wal=std::fs::read_to_string(path).unwrap(); assert!(wal.lines().any(|line| line.contains("\"Pending\"") && line.contains("\"FINAL\"")), "paid model round must be durable before executing tool"); }
    c.fetch_add(1,Ordering::SeqCst);start.notify_one();assert_eq!(v["params"]["name"],"search");
    if !o.legacy{assert_eq!(headers["mcp-name"],"search");assert_eq!(headers["mcp-param-query"],v["params"]["arguments"]["q"].as_str().unwrap());}
    if o.delay{tokio::time::sleep(Duration::from_secs(60)).await;}
    if o.input_required{json!({"resultType":"input_required","inputRequests":{"approve":{"method":"elicitation/create","params":{}}}})}
    else if o.bad_result{json!({"content":[{"type":"text","text":"broken"}],"structuredContent":{"answer":42},"isError":false})}
    else{json!({"content":[{"type":"text","text":format!("found {}",v["params"]["arguments"]["q"].as_str().unwrap())},
        {"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="},
        {"type":"audio","mimeType":"audio/wav","data":"AQID"},
        {"type":"resource_link","uri":"repo://example/reference","name":"document"}],"structuredContent":{"answer":"found"},"isError":false})}
   },_=>panic!("unexpected MCP method {method}"),
  };
  if !o.legacy && result.get("resultType").is_none(){result["resultType"]=json!("complete");}
  if o.paging_cycle && method=="tools/list"{result["nextCursor"]=json!("same-page");}
  let packet=json!({"jsonrpc":"2.0","id":if o.wrong_id{json!(999999)}else{v["id"].clone()},"result":result});
  if o.sse && method=="tools/call" {let progress=json!({"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":v["id"],"progress":1}});return Response::builder().header("content-type","text/event-stream").body(Full::new(Bytes::from(format!("data: {progress}\n\ndata: {packet}\n\n")))).unwrap();}
  let mut response=reply(packet);if method=="initialize"{response.headers_mut().insert("mcp-session-id",http::HeaderValue::from_static("session-one"));}response
 }}).await;
    Mcp {
        server,
        calls,
        seen,
        started,
    }
}
#[derive(Default)]
struct ModelOptions {
    looping: bool,
    invalid_args: bool,
    parallel: bool,
    signature: bool,
    refuse: bool,
    bad_second: bool,
    durable_journal: Option<std::path::PathBuf>,
}
struct Model {
    server: Server,
    seen: Arc<Mutex<Vec<Value>>>,
    calls: Arc<AtomicUsize>,
}
async fn model(protocol: &str, o: ModelOptions) -> Model {
    let protocol = protocol.to_owned();
    let seen = Arc::new(Mutex::new(vec![]));
    let s = seen.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let o = Arc::new(o);
    let server=mock(move|req|{let(p,s,count,o)=(protocol.clone(),s.clone(),count.clone(),o.clone());async move{
  if let Some(path)=&o.durable_journal { let id=req.headers()["x-client-request-id"].to_str().unwrap(); let wal=std::fs::read_to_string(path).unwrap(); assert!(wal.lines().any(|line|line.contains("\"Intent\"") && line.contains(id)), "intent must be durable before sending each model round"); }
  let v:Value=serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();assert!(v.get("_restai").is_none());assert_ne!(v["stream"],true);let round=count.fetch_add(1,Ordering::SeqCst);s.lock().unwrap().push(v.clone());
  if o.refuse{return Response::builder().status(429).header("retry-after","2").header("content-type","application/json").body(Full::new(Bytes::from_static(br#"{"error":{"message":"Provider model rate limit exceeded"}}"#))).unwrap();}
  let name=match p.as_str(){"openai"=>v["tools"][0]["function"]["name"].as_str(),"anthropic"|"openai-responses"=>v["tools"][0]["name"].as_str(),"gemini"=>v["tools"][0]["functionDeclarations"][0]["name"].as_str(),_=>None}.unwrap_or("unexpected").to_string();
  let tool=round==0||o.looping;let n=if o.parallel{2}else{1};let args=if o.invalid_args{json!({"q":42})}else{json!({"q":"hello"})};let(input,output)=if round==0{(5,2)}else{(9,3)};
  match p.as_str(){
   "openai"=>{let mut msg=json!({"role":"assistant","content":if tool{Value::Null}else{json!("final answer")}});if tool{msg["tool_calls"]=json!((0..n).map(|i|json!({"id":format!("call_{round}_{i}"),"type":"function","function":{"name":name,"arguments":args.to_string()}})).collect::<Vec<_>>());}reply(json!({"id":"chat_1","model":"provider-model","object":"chat.completion","choices":[{"index":0,"message":msg,"finish_reason":if tool{"tool_calls"}else{"stop"}}],"usage":{"prompt_tokens":input,"completion_tokens":output,"total_tokens":input+output}}))},
   "anthropic"=>{let content=if tool{(0..n).map(|i|json!({"type":"tool_use","id":format!("call_{round}_{i}"),"name":name,"input":if o.bad_second && i==1{json!({"q":42})}else{args.clone()}})).collect()}else{vec![json!({"type":"text","text":"final answer"})]};reply(json!({"id":"msg_1","type":"message","role":"assistant","model":"provider-model","content":content,"stop_reason":if tool{"tool_use"}else{"end_turn"},"usage":{"input_tokens":input,"output_tokens":output}}))},
   "gemini"=>{let mut parts=if tool{(0..n).map(|i|json!({"functionCall":{"id":format!("call_{round}_{i}"),"name":name,"args":args}})).collect::<Vec<_>>()}else{vec![json!({"text":"final answer"})]};if o.signature && tool{parts[0]["thoughtSignature"]=json!("opaque-signature");}reply(json!({"responseId":"gem_1","modelVersion":"provider-model","candidates":[{"index":0,"content":{"role":"model","parts":parts},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":input,"candidatesTokenCount":output,"totalTokenCount":input+output}}))},
   "openai-responses"=>{let content=if tool{(0..n).map(|i|json!({"type":"function_call","id":format!("fc_{round}_{i}"),"call_id":format!("call_{round}_{i}"),"name":name,"arguments":args.to_string(),"status":"completed"})).collect::<Vec<_>>()}else{vec![json!({"id":"msg_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"final answer","annotations":[]}]})]};reply(json!({"id":"resp_1","object":"response","model":"provider-model","status":"completed","output":content,"usage":{"input_tokens":input,"output_tokens":output,"total_tokens":input+output}}))},_=>unreachable!()
  }
 }}).await;
    Model {
        server,
        seen,
        calls,
    }
}
fn settings(url: &str) -> ServerToolsConfig {
    ServerToolsConfig {
        servers: vec![McpServerConfig {
            id: "kb".into(),
            url: format!("{url}/mcp"),
            credential_ref: None,
            allowed_tools: vec!["search".into()],
            preauthorized_read_only: true,
            protocol_versions: vec!["2026-07-28".into(), "2025-11-25".into()],
            allow_http: true,
            allow_private_network: true,
            max_inflight: 16,
        }],
        profiles: vec![ToolProfile {
            id: "support".into(),
            servers: vec!["kb".into()],
            ..Default::default()
        }],
        routes: vec![ToolRoute {
            path: "/v1/chat/completions".into(),
            profiles: vec!["support".into()],
            default_profile: Some("support".into()),
        }],
        ..Default::default()
    }
}
fn gwconfig(url: &str, client: &str, upstream: &str) -> GatewayConfig {
    GatewayConfig {
        routes: vec![Route {
            path: if client == "gemini" {
                "/v1beta/models/client-model:generateContent".into()
            } else {
                "/v1/chat/completions".into()
            },
            client_protocol: client.into(),
            upstream_protocol: upstream.into(),
            upstream_url: if upstream == "gemini" {
                format!("{url}/v1beta/models/provider-model:generateContent")
            } else {
                format!("{url}/upstream")
            },
            upstream_model: if upstream == "gemini" {
                None
            } else {
                Some("provider-model".into())
            },
            api_key_env: None,
            byok: false,
            stream: None,
            filters: vec![],
            portal_models: false,
        }],
        ..Default::default()
    }
}
async fn gateway(
    url: &str,
    client: &str,
    upstream: &str,
    mut tools: ServerToolsConfig,
) -> EmbeddedGateway {
    let config = gwconfig(url, client, upstream);
    tools.routes[0].path = config.routes[0].path.clone();
    EmbeddedGateway::builder(config)
        .registry(Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .server_tools(tools)
        .build()
        .await
        .unwrap()
}
fn input(client: &str, stream: bool) -> Value {
    match client {
        "openai" => {
            json!({"model":"client-model","messages":[{"role":"user","content":"find docs"}],"max_tokens":32,"stream":stream,"stream_options":{"include_usage":true}})
        }
        "anthropic" => {
            json!({"model":"client-model","messages":[{"role":"user","content":"find docs"}],"max_tokens":32,"stream":stream})
        }
        "gemini" => {
            json!({"model":"client-model","contents":[{"role":"user","parts":[{"text":"find docs"}]}],"generationConfig":{"maxOutputTokens":32},"stream":stream})
        }
        "openai-responses" => {
            json!({"model":"client-model","input":"find docs","max_output_tokens":32,"stream":stream})
        }
        _ => unreachable!(),
    }
}
async fn request(g: &EmbeddedGateway, v: Value) -> (StatusCode, Bytes) {
    let path = if v.get("contents").is_some() {
        "/v1beta/models/client-model:generateContent"
    } else {
        "/v1/chat/completions"
    };
    let response = g
        .handle(
            Request::post(path)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(v.to_string())))
                .unwrap(),
        )
        .await;
    let status = response.status();
    (
        status,
        response.into_body().collect().await.unwrap().to_bytes(),
    )
}

#[tokio::test]
async fn server_tools_json_protocol_matrix_and_per_round_usage() {
    for upstream in ["openai", "anthropic", "gemini", "openai-responses"] {
        for client in ["openai", "anthropic", "gemini", "openai-responses"] {
            let m = mcp(McpOptions::default()).await;
            let model = model(upstream, ModelOptions::default()).await;
            let g = gateway(&model.server.url, client, upstream, settings(&m.server.url)).await;
            let mut body = input(client, false);
            if client != upstream {
                body["private_hint"] = json!("do-not-forward");
            }
            let (status, bytes) = request(&g, body).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{client}->{upstream}: {}",
                String::from_utf8_lossy(&bytes)
            );
            assert!(
                model
                    .seen
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|v| v.get("private_hint").is_none())
            );
            let result = model.seen.lock().unwrap()[1].to_string();
            for marker in ["iVBORw0KGgo=", "audio/wav", "repo://example/reference"] {
                assert!(
                    result.contains(marker),
                    "{client}->{upstream} lost {marker}"
                );
            }
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(
                bytes
                    .windows(b"final answer".len())
                    .any(|w| w == b"final answer")
            );
            let (i, o) = if client == "openai" {
                (
                    &v["usage"]["prompt_tokens"],
                    &v["usage"]["completion_tokens"],
                )
            } else if client == "gemini" {
                (
                    &v["usageMetadata"]["promptTokenCount"],
                    &v["usageMetadata"]["candidatesTokenCount"],
                )
            } else {
                (&v["usage"]["input_tokens"], &v["usage"]["output_tokens"])
            };
            assert_eq!(i, 14);
            assert_eq!(o, 5);
            assert_eq!(m.calls.load(Ordering::SeqCst), 1);
            assert_eq!(model.calls.load(Ordering::SeqCst), 2);
            let seen = model.seen.lock().unwrap();
            assert!(!seen[0].to_string().contains("/mcp"));
            assert!(seen[1].to_string().contains("structuredContent"));
        }
    }
}
#[tokio::test]
async fn server_tools_legacy_handshake_sse_result_and_session_cleanup() {
    let m = mcp(McpOptions {
        legacy: true,
        sse: true,
        ..Default::default()
    })
    .await;
    let model = model("anthropic", ModelOptions::default()).await;
    let g = gateway(
        &model.server.url,
        "openai",
        "anthropic",
        settings(&m.server.url),
    )
    .await;
    let (status, b) = request(&g, input("openai", false)).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&b));
    let seen = m.seen.lock().unwrap();
    assert!(seen.iter().any(|v| v["method"] == "initialize"));
    assert!(
        seen.iter()
            .any(|v| v["method"] == "notifications/initialized")
    );
}
#[tokio::test]
async fn server_tools_stream_has_one_logical_terminal_and_aggregate_usage() {
    for client in ["openai", "anthropic", "openai-responses"] {
        let m = mcp(McpOptions {
            sse: true,
            ..Default::default()
        })
        .await;
        let model = model("openai", ModelOptions::default()).await;
        let g = gateway(&model.server.url, client, "openai", settings(&m.server.url)).await;
        let (status, b) = request(&g, input(client, true)).await;
        assert_eq!(status, 200);
        let text = String::from_utf8(b.to_vec()).unwrap();
        assert!(text.contains("final answer"), "{text}");
        assert!(!text.contains("\"tool_calls\":["));
        assert!(!text.contains("\"type\":\"function_call\""));
        match client {
            "openai" => {
                assert_eq!(text.matches("data: [DONE]").count(), 1);
                assert!(text.contains("\"prompt_tokens\":14"));
            }
            "anthropic" => assert_eq!(text.matches("event: message_stop").count(), 1),
            _ => assert_eq!(text.matches("event: response.completed").count(), 1),
        }
    }
}
#[tokio::test]
async fn server_tools_rejects_invalid_model_arguments_before_execution() {
    let m = mcp(McpOptions::default()).await;
    let model = model(
        "openai",
        ModelOptions {
            invalid_args: true,
            ..Default::default()
        },
    )
    .await;
    let g = gateway(
        &model.server.url,
        "openai",
        "openai",
        settings(&m.server.url),
    )
    .await;
    let (s, _) = request(&g, input("openai", false)).await;
    assert!(!s.is_success());
    assert_eq!(m.calls.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn server_tools_validates_entire_parallel_batch_and_preserves_order() {
    let m = mcp(McpOptions::default()).await;
    let model = model(
        "anthropic",
        ModelOptions {
            parallel: true,
            ..Default::default()
        },
    )
    .await;
    let g = gateway(
        &model.server.url,
        "openai",
        "anthropic",
        settings(&m.server.url),
    )
    .await;
    assert_eq!(request(&g, input("openai", false)).await.0, 200);
    assert_eq!(m.calls.load(Ordering::SeqCst), 2);
    let seen = model.seen.lock().unwrap();
    let results = seen[1]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .unwrap();
    assert_eq!(results[0]["tool_use_id"], "call_0_0");
    assert_eq!(results[1]["tool_use_id"], "call_0_1");
}
#[tokio::test]
async fn server_tools_round_limit_stops_before_unanswerable_tool_call() {
    let m = mcp(McpOptions::default()).await;
    let model = model(
        "openai",
        ModelOptions {
            looping: true,
            ..Default::default()
        },
    )
    .await;
    let mut t = settings(&m.server.url);
    t.profiles[0].max_inference_rounds = 2;
    let g = gateway(&model.server.url, "openai", "openai", t).await;
    assert!(!request(&g, input("openai", false)).await.0.is_success());
    assert_eq!(m.calls.load(Ordering::SeqCst), 1);
    assert_eq!(model.calls.load(Ordering::SeqCst), 2);
}
#[tokio::test]
async fn server_tools_does_not_downgrade_modern_header_errors() {
    let m = mcp(McpOptions {
        fail_modern: true,
        ..Default::default()
    })
    .await;
    let model = model("openai", ModelOptions::default()).await;
    let g = gateway(
        &model.server.url,
        "openai",
        "openai",
        settings(&m.server.url),
    )
    .await;
    assert!(!request(&g, input("openai", false)).await.0.is_success());
    assert!(
        !m.seen
            .lock()
            .unwrap()
            .iter()
            .any(|v| v["method"] == "initialize")
    );
    assert_eq!(model.calls.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn server_tools_rejects_unknown_schema_output_and_interaction() {
    for o in [
        McpOptions {
            bad_schema: true,
            ..Default::default()
        },
        McpOptions {
            bad_result: true,
            ..Default::default()
        },
        McpOptions {
            input_required: true,
            ..Default::default()
        },
    ] {
        let m = mcp(o).await;
        let model = model("openai", ModelOptions::default()).await;
        let g = gateway(
            &model.server.url,
            "openai",
            "openai",
            settings(&m.server.url),
        )
        .await;
        assert!(!request(&g, input("openai", false)).await.0.is_success());
        assert!(model.calls.load(Ordering::SeqCst) <= 1);
    }
}
#[tokio::test]
async fn server_tools_native_gemini_signature_survives_continuation() {
    let m = mcp(McpOptions::default()).await;
    let model = model(
        "gemini",
        ModelOptions {
            signature: true,
            ..Default::default()
        },
    )
    .await;
    let g = gateway(
        &model.server.url,
        "openai",
        "gemini",
        settings(&m.server.url),
    )
    .await;
    let (s, b) = request(&g, input("openai", false)).await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&b));
    assert_eq!(
        model.seen.lock().unwrap()[1]["contents"][1]["parts"][0]["thoughtSignature"],
        "opaque-signature"
    );
}
#[tokio::test]
async fn server_tools_client_cannot_expand_allowlist_or_mix_tools() {
    let m = mcp(McpOptions::default()).await;
    let model = model("openai", ModelOptions::default()).await;
    let g = gateway(
        &model.server.url,
        "openai",
        "openai",
        settings(&m.server.url),
    )
    .await;
    let mut v = input("openai", false);
    v["_restai"] = json!({"server_tools":{"profile":"support","allow":["kb.delete_all"]}});
    assert_eq!(request(&g, v).await.0, 403);
    let mut v = input("openai", false);
    v["tools"] = json!([{"type":"function","function":{"name":"client_tool","description":"client tool","parameters":{"type":"object"}}}]);
    assert_eq!(request(&g, v).await.0, 400);
    let g = gateway(
        &model.server.url,
        "anthropic",
        "openai",
        settings(&m.server.url),
    )
    .await;
    let mut missing_cap = input("anthropic", false);
    missing_cap.as_object_mut().unwrap().remove("max_tokens");
    assert_eq!(request(&g, missing_cap).await.0, 400);
    let mut hosted = input("anthropic", false);
    hosted["tools"] = json!([{"type":"web_search_20250305","name":"web_search"}]);
    assert_eq!(request(&g, hosted).await.0, 400);
    assert!(m.seen.lock().unwrap().is_empty());
    assert_eq!(model.calls.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn server_tools_cancelled_body_releases_run_and_request_capacity() {
    let m = mcp(McpOptions {
        delay: true,
        ..Default::default()
    })
    .await;
    let model = model("openai", ModelOptions::default()).await;
    let mut t = settings(&m.server.url);
    t.max_inflight_runs = 1;
    let g = gateway(&model.server.url, "openai", "openai", t).await;
    let response = g
        .handle(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(input("openai", true).to_string())))
                .unwrap(),
        )
        .await;
    let task = tokio::spawn(async move { response.into_body().collect().await });
    tokio::time::timeout(Duration::from_secs(3), m.started.notified())
        .await
        .unwrap();
    task.abort();
    let _ = task.await;
    for _ in 0..30 {
        if g.control().status().tasks.is_idle() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(g.control().status().tasks.is_idle());
    assert_eq!(g.control().status().buffered_body_bytes, 0);
}
#[tokio::test]
async fn server_tools_preserves_upstream_rejection_status() {
    let m = mcp(McpOptions::default()).await;
    let model = model(
        "openai",
        ModelOptions {
            refuse: true,
            ..Default::default()
        },
    )
    .await;
    let g = gateway(
        &model.server.url,
        "openai",
        "openai",
        settings(&m.server.url),
    )
    .await;
    let (status, body) = request(&g, input("openai", false)).await;
    assert_eq!(status, 429);
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        body["error"]["message"],
        "Provider model rate limit exceeded"
    );
    assert_eq!(m.calls.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn server_tools_requires_explicit_http_private_and_read_only_grants() {
    let m = mcp(McpOptions::default()).await;
    let model = model("openai", ModelOptions::default()).await;
    for variant in 0..3 {
        let mut t = settings(&m.server.url);
        match variant {
            0 => t.servers[0].allow_http = false,
            1 => t.servers[0].allow_private_network = false,
            _ => t.servers[0].preauthorized_read_only = false,
        }
        assert!(
            EmbeddedGateway::builder(gwconfig(&model.server.url, "openai", "openai"))
                .registry(Registry::builtins())
                .auth(AuthPolicy::HostManaged)
                .server_tools(t)
                .build()
                .await
                .is_err()
        );
    }
}

fn auth_policy(path: Option<std::path::PathBuf>) -> restai_embed::access::AccessConfig {
    use restai_embed::access::*;
    let accounting = path.map(|journal| AccountingConfig {
        reconciliation_file: None,
        speech_models: vec![],
        video_models: vec![],
        tariffs: Vec::new(),
        max_video_tasks: 100_000,
        prewarm_accounts: vec![42],
        journal,
        accounts: vec![AccountConfig {
            id: 42,
            currency: "USD".into(),
            initial_quanta: 1_000_000_000,
            grant_quanta: 10_000_000,
            daily_spend_quanta: None,
            monthly_spend_quanta: None,
            daily_tokens: None,
            monthly_tokens: None,
        }],
        models: vec![ModelConfig {
            model: "provider-model".into(),
            price_version: 1,
            max_input_tokens: 1024,
            max_output_tokens: 32,
            pricing: restai::kernel::Pricing {
                currency: "USD".into(),
                input_per_million: Some("1".into()),
                output_per_million: Some("4".into()),
                cached_input_per_million: None,
                cache_creation_per_million: None,
                cache_writes: None,
                context_tiers: None,
                media_tiers: None,
                max_units: None,
                minimum_units: None,
            },
        }],
        max_pending: 8,
        batch_records: 8,
        flush_interval_ms: 2,
        credit_block_requests: 2,
    });
    AccessConfig {
        edge_rate: None,
        edge_buckets: 4096,
        pepper_secret: "pepper".into(),
        tenants: vec![TenantConfig {
            id: 1,
            account_id: accounting.as_ref().map(|_| 42),
            rate: None,
            max_reading: 4,
            max_inflight: 1,
            tokens_per_minute: accounting.as_ref().map(|_| 10000),
        }],
        keys: vec![
            KeyConfig {
                id: 7,
                tenant_id: 1,
                secret_ref: "key".into(),
                rate: None,
                routes: vec!["/v1/chat/completions".into()],
                models: vec!["provider-model".into()],
            },
            KeyConfig {
                id: 8,
                tenant_id: 1,
                secret_ref: "other_key".into(),
                rate: None,
                routes: vec!["/v1/chat/completions".into()],
                models: vec!["provider-model".into()],
            },
        ],
        token_models: vec![],
        accounting,
    }
}
async fn authenticated(
    model: &Model,
    mcp: &Mcp,
    path: Option<std::path::PathBuf>,
) -> EmbeddedGateway {
    let mut c = gwconfig(&model.server.url, "openai", "openai");
    c.access = Some(Arc::new(auth_policy(path)));
    let mut t = settings(&mcp.server.url);
    t.profiles[0].tenant_ids = vec![1];
    t.profiles[0].credential_ids = vec![7];
    let secrets = restai_embed::MapSecrets(std::collections::HashMap::from([
        ("pepper".into(), "p".repeat(32)),
        ("key".into(), "a".repeat(64)),
        ("other_key".into(), "b".repeat(64)),
    ]));
    EmbeddedGateway::builder(c)
        .registry(Registry::builtins())
        .secrets(Arc::new(secrets))
        .server_tools(t)
        .build()
        .await
        .unwrap()
}
fn authenticated_request(key: u64, secret: char, v: Value) -> Request<Full<Bytes>> {
    Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .header(
            "authorization",
            format!("Bearer {key}.{}", secret.to_string().repeat(64)),
        )
        .body(Full::new(Bytes::from(v.to_string())))
        .unwrap()
}
#[tokio::test]
async fn server_tools_native_access_checks_credential_grant_and_does_not_double_acquire_tenant() {
    let m = mcp(McpOptions::default()).await;
    let model = model("openai", ModelOptions::default()).await;
    let g = authenticated(&model, &m, None).await;
    assert_eq!(
        g.handle(authenticated_request(8, 'b', input("openai", false)))
            .await
            .status(),
        403
    );
    assert!(m.seen.lock().unwrap().is_empty());
    let r = g
        .handle(authenticated_request(7, 'a', input("openai", false)))
        .await;
    let status = r.status();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(model.calls.load(Ordering::SeqCst), 2);
}
#[tokio::test]
async fn server_tools_paid_rounds_settle_independently_and_sum_exact_usage() {
    static N: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "restai-mcp-paid-{}-{}.jsonl",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let m = mcp(McpOptions::default()).await;
    let model = model("openai", ModelOptions::default()).await;
    let g = authenticated(&model, &m, Some(path.clone())).await;
    let r = g
        .handle(authenticated_request(7, 'a', input("openai", false)))
        .await;
    let status = r.status();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if g.control()
                .status()
                .accounting
                .is_some_and(|s| s.settled == 2 && s.pending == 0)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let records: Vec<Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["event"] == "Batch")
        .flat_map(|v| v["records"].as_array().unwrap().clone())
        .collect();
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|r| r["outcome"] == "final"));
    assert_eq!(
        records
            .iter()
            .map(|r| r["usage"]["input"].as_u64().unwrap())
            .sum::<u64>(),
        14
    );
    assert_eq!(
        records
            .iter()
            .map(|r| r["usage"]["output"].as_u64().unwrap())
            .sum::<u64>(),
        5
    );
    let charges: Vec<_> = records
        .iter()
        .map(|r| r["charge_peta"].as_str().unwrap())
        .collect();
    assert!(charges.contains(&"13000000000"));
    assert!(charges.contains(&"21000000000"));
    g.control().shutdown(Duration::from_secs(1)).await;
}
#[tokio::test]
async fn server_tools_known_paid_first_round_survives_later_tool_failure() {
    static N: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "restai-mcp-failure-{}-{}.jsonl",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let m = mcp(McpOptions {
        bad_result: true,
        ..Default::default()
    })
    .await;
    let model = model("openai", ModelOptions::default()).await;
    let g = authenticated(&model, &m, Some(path)).await;
    let r = g
        .handle(authenticated_request(7, 'a', input("openai", false)))
        .await;
    assert!(!r.status().is_success());
    drop(r);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if g.control()
                .status()
                .accounting
                .is_some_and(|s| s.settled == 1 && s.pending == 0)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(g.control().status().accounting.unwrap().unknown, 0);
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    g.control().shutdown(Duration::from_secs(1)).await;
}
#[tokio::test]
async fn server_tools_reload_policy_is_atomic_and_global_capacity_is_not_reset() {
    let m = mcp(McpOptions::default()).await;
    let model = model("openai", ModelOptions::default()).await;
    let mut t = settings(&m.server.url);
    t.max_inflight_runs = 1;
    let c = gwconfig(&model.server.url, "openai", "openai");
    let g = gateway(&model.server.url, "openai", "openai", t.clone()).await;
    let held = g
        .handle(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(input("openai", false).to_string())))
                .unwrap(),
        )
        .await;
    assert_eq!(held.status(), 200);
    g.control()
        .reload_server_tools(c.clone(), Some(t.clone()))
        .await
        .unwrap();
    assert_eq!(request(&g, input("openai", false)).await.0, 503);
    drop(held);
    let mut changed = t.clone();
    changed.max_inflight_runs = 2;
    assert!(
        g.control()
            .reload_server_tools(c.clone(), Some(changed))
            .await
            .is_err()
    );
    let mut revoked = t.clone();
    revoked.routes[0].profiles = vec![];
    assert!(
        g.control()
            .reload_server_tools(c.clone(), Some(revoked))
            .await
            .is_err()
    );
    assert!(g.control().ready());
    g.control().reload(c).await.unwrap();
}
#[tokio::test]
async fn server_tools_gemini_client_stream_uses_path_and_preserves_one_terminal() {
    let m = mcp(McpOptions::default()).await;
    let model = model("anthropic", ModelOptions::default()).await;
    let mut c = gwconfig(&model.server.url, "gemini", "anthropic");
    c.routes[0].path = "/v1beta/models/client-model:streamGenerateContent".into();
    let mut t = settings(&m.server.url);
    t.routes[0].path = c.routes[0].path.clone();
    let g = EmbeddedGateway::builder(c)
        .registry(Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .server_tools(t)
        .build()
        .await
        .unwrap();
    let r = g
        .handle(
            Request::post("/v1beta/models/client-model:streamGenerateContent")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(input("gemini", false).to_string())))
                .unwrap(),
        )
        .await;
    assert_eq!(
        r.headers()["content-type"],
        "text/event-stream; charset=utf-8"
    );
    let text =
        String::from_utf8(r.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(text.contains("final answer"));
    assert_eq!(text.matches("\"finishReason\":\"STOP\"").count(), 1);
}

#[tokio::test]
async fn server_tools_rejects_mismatched_rpc_id_and_pagination_cycles_before_inference() {
    for o in [
        McpOptions {
            wrong_id: true,
            ..Default::default()
        },
        McpOptions {
            paging_cycle: true,
            ..Default::default()
        },
    ] {
        let m = mcp(o).await;
        let model = model("openai", ModelOptions::default()).await;
        let g = gateway(
            &model.server.url,
            "openai",
            "openai",
            settings(&m.server.url),
        )
        .await;
        assert!(!request(&g, input("openai", false)).await.0.is_success());
        assert_eq!(model.calls.load(Ordering::SeqCst), 0);
        assert!(m.seen.lock().unwrap().len() <= 3);
    }
}
#[tokio::test]
async fn server_tools_tool_deadline_is_enforced_without_retry() {
    let m = mcp(McpOptions {
        delay: true,
        ..Default::default()
    })
    .await;
    let model = model("openai", ModelOptions::default()).await;
    let mut t = settings(&m.server.url);
    t.profiles[0].max_tool_timeout_ms = 200;
    let g = gateway(&model.server.url, "openai", "openai", t).await;
    assert_eq!(request(&g, input("openai", false)).await.0, 504);
    assert_eq!(m.calls.load(Ordering::SeqCst), 1);
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn server_tools_credentials_are_separate_from_gateway_key_and_model_context() {
    let token = "private-mcp-token";
    let m = mcp(McpOptions {
        expected_token: Some(token.into()),
        ..Default::default()
    })
    .await;
    let model = model("openai", ModelOptions::default()).await;
    let mut t = settings(&m.server.url);
    t.servers[0].credential_ref = Some("mcp-token".into());
    let secrets = restai_embed::MapSecrets(std::collections::HashMap::from([
        ("gateway-key".into(), "downstream-only".into()),
        ("mcp-token".into(), token.into()),
    ]));
    let g = EmbeddedGateway::builder(gwconfig(&model.server.url, "openai", "openai"))
        .registry(Registry::builtins())
        .auth(AuthPolicy::ApiKey {
            secret: "gateway-key".into(),
        })
        .secrets(Arc::new(secrets))
        .server_tools(t)
        .build()
        .await
        .unwrap();
    let r = g
        .handle(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer downstream-only")
                .body(Full::new(Bytes::from(input("openai", false).to_string())))
                .unwrap(),
        )
        .await;
    assert_eq!(r.status(), 200);
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    assert!(!String::from_utf8_lossy(&bytes).contains(token));
    assert!(
        model
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|v| !v.to_string().contains(token))
    );
}
#[tokio::test]
async fn server_tools_check_is_offline_and_legacy_loader_never_silently_drops_policy() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/server_tools.toml");
    let (c, r) = restai::runtime::load_config(&path).await.unwrap();
    assert!(r.server_tools().is_some());
    assert!(c.validate(&r).is_ok());
    assert!(restai::config::Config::load(path).is_err());
}
#[tokio::test]
async fn server_tools_real_cli_loads_http_mcp_and_reloads_allowlist() {
    struct Child {
        process: std::process::Child,
        dir: std::path::PathBuf,
    }
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    static N: AtomicUsize = AtomicUsize::new(0);
    let m = mcp(McpOptions::default()).await;
    let model = model("anthropic", ModelOptions::default()).await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let dir = std::env::temp_dir().join(format!(
        "restai-mcp-cli-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("restai.toml");
    let original = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/server_tools.toml"),
    )
    .unwrap();
    let config = original
        .replace("127.0.0.1:8080", &address.to_string())
        .replace("http://127.0.0.1:9090", &model.server.url)
        .replace("http://127.0.0.1:9092", &m.server.url)
        .replace("YOUR_AVAILABLE_MODEL", "provider-model")
        .replace("search_documents", "search");
    std::fs::write(&path, &config).unwrap();
    let mut child = Child {
        process: std::process::Command::new(env!("CARGO_BIN_EXE_restai"))
            .args(["--config", path.to_str().unwrap()])
            .current_dir(&dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
        dir,
    };
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let base = format!("http://{address}");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            assert!(child.process.try_wait().unwrap().is_none());
            if client.get(format!("{base}/healthz")).send().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&input("openai", false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["usage"]["total_tokens"],
        19
    );
    assert_eq!(m.calls.load(Ordering::SeqCst), 1);
    std::fs::write(
        &path,
        config.replace(
            "allowed_tools = [\"search\"]",
            "allowed_tools = [\"disabled\"]",
        ),
    )
    .unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_restai"))
        .args(["--config", path.to_str().unwrap(), "-s", "reload"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !client
            .post(format!("{base}/v1/chat/completions"))
            .json(&input("openai", false))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    assert_eq!(m.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn server_tools_catalogue_is_pinned_until_explicit_policy_reload() {
    let m = mcp(McpOptions::default()).await;
    let model = model("openai", ModelOptions::default()).await;
    let c = gwconfig(&model.server.url, "openai", "openai");
    let t = settings(&m.server.url);
    let g = gateway(&model.server.url, "openai", "openai", t.clone()).await;
    for _ in 0..2 {
        assert_eq!(request(&g, input("openai", false)).await.0, 200);
    }
    assert_eq!(
        m.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["method"] == "tools/list")
            .count(),
        1
    );
    g.control().reload(c.clone()).await.unwrap();
    assert_eq!(request(&g, input("openai", false)).await.0, 200);
    assert_eq!(
        m.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["method"] == "tools/list")
            .count(),
        1
    );
    g.control().reload_server_tools(c, Some(t)).await.unwrap();
    assert_eq!(request(&g, input("openai", false)).await.0, 200);
    assert_eq!(
        m.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["method"] == "tools/list")
            .count(),
        2
    );
}

#[tokio::test]
async fn server_tools_invalid_second_call_cannot_partially_execute_batch() {
    let m = mcp(McpOptions::default()).await;
    let model = model(
        "anthropic",
        ModelOptions {
            parallel: true,
            bad_second: true,
            ..Default::default()
        },
    )
    .await;
    let g = gateway(
        &model.server.url,
        "openai",
        "anthropic",
        settings(&m.server.url),
    )
    .await;
    assert!(!request(&g, input("openai", false)).await.0.is_success());
    assert_eq!(m.calls.load(Ordering::SeqCst), 0);
}
fn routed_config(a: &str, b: &str, limited: bool) -> GatewayConfig {
    use restai::routing::*;
    let mut c = gwconfig(a, "openai", "openai");
    c.max_inflight = 1;
    c.routing = RoutingConfig {
        binding: None,
        policies: Vec::new(),
        deployments: vec![("a", a), ("b", b)]
            .into_iter()
            .map(|(id, url)| DeploymentConfig {
                id: id.into(),
                protocol: "openai".into(),
                url: format!("{url}/upstream"),
                model: Some("provider-model".into()),
                metering_model: None,
                api_key_env: None,
                byok: false,
                weight: 1,
                max_inflight: 1,
                failure_threshold: 3,
                cooldown_ms: 1000,
                rate: None,
                tokens: Some(DeploymentTokenLimit {
                    tokens_per_minute: 10000,
                    max_input_tokens: 1024,
                    max_output_tokens: 32,
                }),
                quota: Some("account".into()),
            })
            .collect(),
        models: vec![ModelRoute {
            path: "/v1/chat/completions".into(),
            model: "client-model".into(),
            deployments: vec!["a".into(), "b".into()],
            retry: None,
            strategy: "weighted".into(),
        }],
        quotas: vec![QuotaConfig {
            id: "account".into(),
            max_inflight: 1,
            rate: if limited {
                Some(restai::access::RateConfig {
                    worker_slices: 0,
                    requests: 1,
                    period_ms: 60_000,
                    burst_extra: 0,
                })
            } else {
                None
            },
            tokens_per_minute: Some(10000),
        }],
    };
    c
}
#[tokio::test]
async fn server_tools_pins_deployment_and_releases_each_round_model_quota() {
    let m = mcp(McpOptions::default()).await;
    let a = model("openai", ModelOptions::default()).await;
    let b = model("openai", ModelOptions::default()).await;
    let c = routed_config(&a.server.url, &b.server.url, false);
    let g = EmbeddedGateway::builder(c)
        .registry(Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .server_tools(settings(&m.server.url))
        .build()
        .await
        .unwrap();
    let (s, bytes) = request(&g, input("openai", false)).await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(a.calls.load(Ordering::SeqCst), 2);
    assert_eq!(b.calls.load(Ordering::SeqCst), 0);
    assert!(
        g.control()
            .deployment_status()
            .iter()
            .all(|s| s.inflight == 0)
    );
}
#[tokio::test]
async fn server_tools_rechecks_provider_rpm_on_every_round_without_fallback() {
    let m = mcp(McpOptions::default()).await;
    let a = model("openai", ModelOptions::default()).await;
    let b = model("openai", ModelOptions::default()).await;
    let c = routed_config(&a.server.url, &b.server.url, true);
    let g = EmbeddedGateway::builder(c)
        .registry(Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .server_tools(settings(&m.server.url))
        .build()
        .await
        .unwrap();
    assert_eq!(request(&g, input("openai", false)).await.0, 503);
    assert_eq!(a.calls.load(Ordering::SeqCst), 1);
    assert_eq!(b.calls.load(Ordering::SeqCst), 0);
    assert_eq!(m.calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn server_tools_paid_cross_protocol_attempts_keep_conservative_metering() {
    use restai_embed::MapSecrets;
    use std::collections::HashMap;
    static N: AtomicUsize = AtomicUsize::new(0);
    for upstream in ["anthropic", "gemini", "openai-responses"] {
        let m = mcp(McpOptions::default()).await;
        let model = model(upstream, ModelOptions::default()).await;
        let mut c = gwconfig(&model.server.url, "openai", upstream);
        let path = std::env::temp_dir().join(format!(
            "restai-mcp-paid-matrix-{}-{}.jsonl",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        c.access = Some(Arc::new(auth_policy(Some(path))));
        let mut t = settings(&m.server.url);
        t.profiles[0].tenant_ids = vec![1];
        t.profiles[0].credential_ids = vec![7];
        let g = EmbeddedGateway::builder(c)
            .registry(Registry::builtins())
            .secrets(Arc::new(MapSecrets(HashMap::from([
                ("pepper".into(), "p".repeat(32)),
                ("key".into(), "a".repeat(64)),
                ("other_key".into(), "b".repeat(64)),
            ]))))
            .server_tools(t)
            .build()
            .await
            .unwrap();
        let r = g
            .handle(authenticated_request(7, 'a', input("openai", false)))
            .await;
        let s = r.status();
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(s, 200, "{upstream}: {}", String::from_utf8_lossy(&bytes));
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["usage"]["total_tokens"],
            19
        );
        g.control().shutdown(Duration::from_secs(1)).await;
        assert_eq!(g.control().status().accounting.unwrap().settled, 2);
    }
}

#[tokio::test]
async fn server_tools_portal_durable_per_round_before_tools_or_client_success() {
    use std::{collections::HashMap, sync::atomic::AtomicBool};
    for stream in [false, true] {
        let directory = std::env::temp_dir().join(format!(
            "restai-durable-mcp-{}-{}",
            std::process::id(),
            stream
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let journal = directory.join("portal.jsonl");
        let allow = Arc::new(AtomicBool::new(false));
        let allowed = allow.clone();
        let portal = mock(move |req| { let allowed=allowed.clone(); async move {
            let path = req.uri().path().to_owned();
            let v: Value = if req.method() == http::Method::POST { serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap() } else { json!({}) };
            let prices = json!([{"model":"provider-model","price_version":"1","max_input_tokens":64,"max_output_tokens":64,"pricing":{"currency":"USD","input_per_million":"1","output_per_million":"2"}}]);
            match path.as_str() {
                "/api/billing/gateway/resolve" => reply(json!({"key_id":"1","tenant_id":"1","account_id":"account-1","currency":"USD","version":1,"routes":["/v1/chat/completions"],"models":prices,"valid_for_ms":5000})),
                "/api/billing/gateway/grants" => reply(json!({"grant_id":"grant-1","account_id":"account-1","key_id":"1","money_peta":"1000000000000000","tokens":"1000000","expires_at_ms":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64+60000,"models":prices})),
                "/api/billing/gateway/settle" => { while !allowed.load(Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(5)).await; } reply(json!({"accepted":v["records"].as_array().unwrap().len(),"duplicates":0})) },
                "/api/billing/gateway/returns" => reply(json!({"returned":true})),
                "/api/billing/gateway/changes" => reply(json!({"events":[],"cursor":"0"})),
                _ => panic!("unexpected portal endpoint {path}"),
            }
        }}).await;
        let m = mcp(McpOptions {
            durable_journal: Some(journal.clone()),
            ..Default::default()
        })
        .await;
        let model = model(
            "openai",
            ModelOptions {
                durable_journal: Some(journal.clone()),
                ..Default::default()
            },
        )
        .await;
        let mut config = gwconfig(&model.server.url, "openai", "openai");
        config.portal = Some(Arc::new(restai_embed::portal::PortalConfig {
            url: portal.url.clone(),
            journal: journal.clone(),
            durable_request: true,
            ..Default::default()
        }));
        let mut tools = settings(&m.server.url);
        tools.profiles[0].tenant_ids = vec![1];
        tools.profiles[0].credential_ids = vec![1];
        let g = EmbeddedGateway::builder(config)
            .registry(Registry::builtins())
            .secrets(Arc::new(restai_embed::MapSecrets(HashMap::from([(
                "RESTAI_PORTAL_TOKEN".into(),
                "service-credential-for-durable-mcp-test".into(),
            )]))))
            .server_tools(tools)
            .build()
            .await
            .unwrap();
        let response = g
            .handle(
                Request::post("/v1/chat/completions")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer request-key-for-durable-test")
                    .body(Full::new(Bytes::from(input("openai", stream).to_string())))
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), 200);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("final answer"));
        let wal = std::fs::read_to_string(&journal).unwrap();
        assert_eq!(
            wal.lines()
                .filter(|line| line.contains("\"Pending\"") && line.contains("\"FINAL\""))
                .count(),
            2,
            "both paid rounds must be persisted before client success"
        );
        allow.store(true, Ordering::Release);
        let stopped = g.control().shutdown(Duration::from_secs(5)).await;
        assert!(
            stopped.status.native_idle(),
            "stream={stream}, shutdown={stopped:?}"
        );
        assert!(
            stopped
                .status
                .accounting
                .as_ref()
                .is_some_and(|a| a.closed && a.healthy),
            "stream={stream}, shutdown={stopped:?}"
        );
        drop(g);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[tokio::test]
async fn byok_server_tools_reuses_request_key_for_model_rounds_but_not_mcp_and_records_total_cost()
{
    let tools = mcp(McpOptions {
        expected_token: Some("tool-only-secret".into()),
        ..Default::default()
    })
    .await;
    let rounds = Arc::new(AtomicUsize::new(0));
    let count = rounds.clone();
    let provider = mock(move |req| { let count = count.clone(); async move {
        assert_eq!(req.headers()["authorization"], "Bearer byok-provider-secret");
        let v: Value = serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let name = v["tools"][0]["function"]["name"].as_str().unwrap();
        let round = count.fetch_add(1, Ordering::SeqCst);
        let message = if round == 0 { json!({"role":"assistant","tool_calls":[{"id":"byok-call","type":"function","function":{"name":name,"arguments":"{\"q\":\"hello\"}"}}]}) } else { json!({"role":"assistant","content":"final answer"}) };
        reply(json!({"id":"byok-model","model":"provider-model","choices":[{"index":0,"message":message,"finish_reason":if round == 0 { "tool_calls" } else { "stop" }}],"usage":{"prompt_tokens":5,"completion_tokens":2}}))
    }}).await;
    let mut c = gwconfig(&provider.url, "openai", "openai");
    c.observability.enabled = true;
    c.observability.usage = true;
    c.routes[0].byok = true;
    c.byok = Some(Arc::new(restai_embed::ByokConfig {
        prices: vec![restai_embed::ByokPrice {
            protocol: "openai".into(),
            origin: None,
            model: "provider-model".into(),
            pricing: restai::billing::Pricing {
                currency: "USD".into(),
                input_per_million: Some("1".into()),
                output_per_million: Some("2".into()),
                cached_input_per_million: None,
                cache_creation_per_million: None,
                cache_writes: None,
                context_tiers: None,
                media_tiers: None,
                max_units: None,
                minimum_units: None,
            },
        }],
        ..Default::default()
    }));
    let mut settings = settings(&tools.server.url);
    settings.servers[0].credential_ref = Some("mcp-token".into());
    let queue = Arc::new(restai_embed::telemetry::ReportQueue::new(8).unwrap());
    let g = EmbeddedGateway::builder(c)
        .auth(AuthPolicy::HostManaged)
        .registry(Registry::builtins())
        .observer(queue.clone())
        .server_tools(settings)
        .secrets(Arc::new(restai_embed::MapSecrets(
            std::collections::HashMap::from([("mcp-token".into(), "tool-only-secret".into())]),
        )))
        .build()
        .await
        .unwrap();
    let response = g
        .handle(
            Request::post("/v1/chat/completions")
                .header("authorization", "Bearer byok-provider-secret")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(input("openai", false).to_string())))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), 200);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&bytes).contains("final answer"));
    assert_eq!(rounds.load(Ordering::SeqCst), 2);
    assert_eq!(tools.calls.load(Ordering::SeqCst), 1);
    let r = queue.pop().unwrap();
    assert!(r.byok);
    assert_eq!((r.input_tokens, r.output_tokens), (Some(10), Some(4)));
    assert_eq!(r.estimated_cost.as_deref(), Some("0.000018"));
}

#[tokio::test]
async fn server_tools_drains_only_the_final_client_stream() {
    use restai_embed::{
        Result,
        plugin::{Filter, Module, RequestContext},
        sse::Event,
    };
    #[derive(Default)]
    struct Terminal(Option<Event>);
    impl Module for Terminal {
        fn name(&self) -> &str {
            "hold-terminal"
        }
        fn create(&self) -> Box<dyn Filter> {
            Box::new(Self::default())
        }
    }
    impl Filter for Terminal {
        fn on_event(&mut self, _: &mut RequestContext, event: Event) -> Result<Vec<Event>> {
            if event.data == "[DONE]" {
                self.0 = Some(event);
                Ok(vec![])
            } else {
                Ok(vec![event])
            }
        }
        fn on_sse_end(&mut self, _: &mut RequestContext) -> Result<Vec<Event>> {
            let terminal = self.0.take().expect("one terminal per client stream");
            Ok(vec![Event::data("flushed"), terminal])
        }
    }
    let m = mcp(McpOptions::default()).await;
    let model = model("openai", ModelOptions::default()).await;
    let mut c = gwconfig(&model.server.url, "openai", "openai");
    let mut registry = Registry::builtins();
    registry
        .register_module(Arc::new(Terminal::default()))
        .unwrap();
    c.routes[0].filters.push("hold-terminal".into());
    let g = EmbeddedGateway::builder(c)
        .registry(registry)
        .auth(AuthPolicy::HostManaged)
        .server_tools(settings(&m.server.url))
        .build()
        .await
        .unwrap();
    let (status, b) = request(&g, input("openai", true)).await;
    let wire = std::str::from_utf8(&b).unwrap();
    assert_eq!(status, 200, "{wire}");
    assert_eq!(model.calls.load(Ordering::SeqCst), 2);
    assert!(
        wire.ends_with("data: flushed\n\ndata: [DONE]\n\n"),
        "{wire}"
    );
    assert_eq!(wire.matches("flushed").count(), 1);
    assert_eq!(wire.matches("[DONE]").count(), 1);
}
