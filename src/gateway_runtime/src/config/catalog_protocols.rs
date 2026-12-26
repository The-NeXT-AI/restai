//! Closed Portal adapter contract; transport and operation families never mix.
pub(crate) const UPSTREAMS: &[&str] = &[
    "openai",
    "openai-responses",
    "anthropic",
    "gemini",
    "gemini-interactions",
    "openai-images",
    "openai-image-edits",
    "gemini-images",
    "imagen-images",
    "openai-speech",
    "gemini-speech",
    "openai-transcriptions",
    "openai-translations",
    "openai-videos",
    "veo-videos",
    "openai-embeddings",
    "cohere-embeddings",
    "cohere-rerank",
    "openai-completions",
    "openai-moderations",
    "openai-response-compact",
    "deepseek-search",
    "deepseek-fetch",
    "mj-imagine",
    "mj-blend",
    "mj-describe",
    "mj-shorten",
    "mj-edit",
    "mj-retexture",
    "mj-action",
    "mj-modal",
    "mj-video",
    "mj-tasks",
    "bedrock-converse",
    "vertex-generate",
    "dashscope-embeddings",
    "dashscope-rerank",
    "openai-responses-ws",
    "openai-realtime",
    "openai-live",
    "gemini-live",
    "dashscope-asr-ws",
    "dashscope-tts-ws",
    "typesafe-systemone",
    "cloudflare-clairic",
];
pub(crate) const CLIENTS: &[&str] = &[
    "openai",
    "openai-responses",
    "anthropic",
    "gemini-interactions",
    "openai-images",
    "openai-image-edits",
    "gemini-images",
    "imagen-images",
    "openai-speech",
    "gemini-speech",
    "openai-transcriptions",
    "openai-translations",
    "openai-videos",
    "veo-videos",
    "openai-embeddings",
    "cohere-embeddings",
    "cohere-rerank",
    "openai-completions",
    "openai-moderations",
    "openai-response-compact",
    "deepseek-search",
    "deepseek-fetch",
    "mj-imagine",
    "mj-blend",
    "mj-describe",
    "mj-shorten",
    "mj-edit",
    "mj-retexture",
    "mj-action",
    "mj-modal",
    "mj-video",
    "mj-tasks",
    "bedrock-converse",
    "vertex-generate",
    "dashscope-embeddings",
    "dashscope-rerank",
    "openai-responses-ws",
    "openai-realtime",
    "openai-live",
    "gemini-live",
    "dashscope-asr-ws",
    "dashscope-tts-ws",
    "typesafe-systemone",
    "cloudflare-clairic",
];
pub(crate) fn websocket(protocol: &str) -> bool {
    matches!(
        protocol,
        "openai-responses-ws"
            | "openai-realtime"
            | "openai-live"
            | "gemini-live"
            | "dashscope-asr-ws"
            | "dashscope-tts-ws"
    )
}
pub(crate) fn compatible(client: &str, upstream: &str) -> bool {
    if client == upstream {
        return true;
    }
    let text = [
        "openai",
        "openai-responses",
        "anthropic",
        "gemini",
        "gemini-interactions",
    ];
    let images = ["openai-images", "gemini-images", "imagen-images"];
    (text.contains(&client) && text.contains(&upstream))
        || (images.contains(&client) && images.contains(&upstream))
        || matches!(
            (client, upstream),
            ("openai-speech", "gemini-speech")
                | ("gemini-speech", "openai-speech")
                | ("openai-realtime", "gemini-live")
                | ("gemini-live", "openai-realtime")
                | ("openai-embeddings", "cohere-embeddings")
                | ("openai-embeddings", "dashscope-embeddings")
                | ("cohere-rerank", "dashscope-rerank")
                | ("openai-transcriptions", "dashscope-asr-ws")
                | ("openai-speech", "dashscope-tts-ws")
                | ("gemini-speech", "dashscope-tts-ws")
        )
}
pub(crate) fn pending(protocol: &str) -> &'static str {
    if websocket(protocol) {
        "ws://127.0.0.1:9/restai-portal-models-pending"
    } else {
        super::catalog::PENDING_UPSTREAM_URL
    }
}
pub(crate) fn is_pending(url: &str) -> bool {
    url == super::catalog::PENDING_UPSTREAM_URL || url == pending("openai-realtime")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_contract_and_conversion_families() {
        assert_eq!(UPSTREAMS.len(), 45);
        assert_eq!(CLIENTS.len(), 44);
        for client in CLIENTS {
            assert!(UPSTREAMS.contains(client));
            assert!(compatible(client, client));
        }
        for (client, upstream) in [
            ("openai", "anthropic"),
            ("openai-images", "imagen-images"),
            ("openai-speech", "gemini-speech"),
            ("openai-realtime", "gemini-live"),
            ("openai-transcriptions", "dashscope-asr-ws"),
            ("openai-speech", "dashscope-tts-ws"),
            ("gemini-speech", "dashscope-tts-ws"),
            ("openai-embeddings", "cohere-embeddings"),
            ("openai-embeddings", "dashscope-embeddings"),
            ("cohere-rerank", "dashscope-rerank"),
        ] {
            assert!(compatible(client, upstream), "{client} -> {upstream}");
        }
        for (client, upstream) in [
            ("openai", "openai-realtime"),
            ("openai-realtime", "openai-live"),
            ("openai-responses-ws", "openai-responses"),
            ("openai-images", "openai-videos"),
            ("openai-image-edits", "gemini-images"),
            ("openai-translations", "dashscope-asr-ws"),
            ("cohere-embeddings", "openai-embeddings"),
            ("dashscope-tts-ws", "openai-speech"),
            ("veo-videos", "openai-videos"),
        ] {
            assert!(!compatible(client, upstream), "{client} -> {upstream}");
        }
    }

    #[test]
    fn pending_routes_use_the_correct_transport() {
        for protocol in UPSTREAMS {
            let url = reqwest::Url::parse(pending(protocol)).unwrap();
            assert_eq!(
                url.scheme(),
                if websocket(protocol) { "ws" } else { "http" }
            );
            assert_eq!(url.port(), Some(9));
            assert!(is_pending(url.as_str()));
        }
        assert!(!is_pending("http://127.0.0.1:9/not-the-sentinel"));
    }
}
