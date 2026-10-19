use restai_client_embed::{ClientConfig, Session};
fn main() -> restai_client_embed::Result<()> {
    let config = ClientConfig {
        upstream_protocol: "anthropic".into(),
        upstream_url: "https://example.test/v1/messages".into(),
        created_at: 123,
        ..Default::default()
    };
    let mut session = Session::new(config)?;
    let plan = session.prepare_request(
        br#"{"model":"alias","messages":[{"role":"user","content":"hi"}],"max_tokens":32}"#,
    )?;
    println!(
        "Send with the HOST HTTP client: {} {}",
        plan.method, plan.url
    );
    // This example deliberately performs no network calls or billable requests.
    session.start_response(200, "application/json")?;
    session.push_response(br#"{"id":"msg","model":"provider","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}"#)?;
    println!(
        "{}",
        String::from_utf8(session.finish()?).expect("JSON is UTF-8")
    );
    println!(
        "{}",
        restai_client_embed::json::to_string(&session.billing())?
    );
    Ok(())
}
