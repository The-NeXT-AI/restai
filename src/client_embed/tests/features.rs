use restai_client_embed::{ClientConfig, Session, compiled_protocols};
#[test]
fn compiled_protocols_fail_closed_when_disabled() {
    for protocol in [
        restai_client_embed::protocol::WireProtocol::Openai,
        restai_client_embed::protocol::WireProtocol::Anthropic,
        restai_client_embed::protocol::WireProtocol::Gemini,
    ] {
        let name = protocol.name();
        let enabled = protocol.is_enabled();
        assert_eq!(compiled_protocols().contains(&name), enabled);
        let config = ClientConfig {
            client_protocol: name.into(),
            upstream_protocol: name.into(),
            client_path: if name == "gemini" {
                "/v1beta/models/a:generateContent".into()
            } else {
                "/api".into()
            },
            upstream_url: "https://example.test/v1beta/models/a:generateContent".into(),
            ..Default::default()
        };
        assert_eq!(Session::new(config).is_ok(), enabled);
    }
}

#[test]
fn responses_chat_session_capability_is_advertised_but_media_io_is_not() {
    let enabled = restai_client_embed::protocol::WireProtocol::Openai.is_enabled();
    assert_eq!(compiled_protocols().contains(&"openai-responses"), enabled);
    let config = ClientConfig {
        client_protocol: "openai-responses".into(),
        upstream_protocol: "openai-responses".into(),
        upstream_url: "https://provider.test/v1/responses".into(),
        ..Default::default()
    };
    assert_eq!(Session::new(config).is_ok(), enabled);
    assert!(!compiled_protocols().contains(&"openai-speech"));
}

#[test]
fn interactions_capability_follows_gemini_and_excludes_resource_sessions() {
    let enabled = restai_client_embed::protocol::WireProtocol::Gemini.is_enabled();
    assert_eq!(
        compiled_protocols().contains(&"gemini-interactions"),
        enabled
    );
    assert_eq!(
        Session::new(ClientConfig {
            client_protocol: "gemini-interactions".into(),
            upstream_protocol: "gemini-interactions".into(),
            upstream_url: "https://provider.test/v1beta/interactions".into(),
            ..Default::default()
        })
        .is_ok(),
        enabled
    );
    assert!(!compiled_protocols().contains(&"gemini-interaction-get"));
}
