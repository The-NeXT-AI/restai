use http::StatusCode;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("request policy rejected: {reason}")]
    Policy {
        status: http::StatusCode,
        reason: &'static str,
        retry_after: Option<u64>,
    },
    #[error("invalid request: {0}")]
    Invalid(String),
    #[error("unsupported conversion: {0}")]
    Unsupported(String),
    #[error("configured limit exceeded: {0}")]
    Limit(&'static str),
    #[error("upstream response limit exceeded: {0}")]
    UpstreamLimit(&'static str),
    #[error("invalid SSE: {0}")]
    Sse(&'static str),
    #[error("upstream protocol error: {0}")]
    Protocol(String),
    /// A bounded, sanitized HTTP rejection. Never contains raw provider bodies or keys.
    #[error("upstream HTTP request rejected ({status})")]
    Upstream {
        status: StatusCode,
        message: String,
        retry_after: Option<http::HeaderValue>,
    },
    #[error("timeout: {0}")]
    Timeout(&'static str),
    #[error("gateway is at capacity")]
    Busy,
    #[error("plugin: {0}")]
    Plugin(String),
    #[error("configuration: {0}")]
    Config(String),
    #[error(transparent)]
    Json(#[from] simd_json::Error),
    /// Preserve existing plugins' `serde_json::from_slice(..)?` source API.
    /// The gateway's own parsing paths never construct this compatibility variant.
    #[error(transparent)]
    CompatJson(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Native transports box their error only on failure; no HTTP dependency.
    #[error(transparent)]
    Http(Box<dyn std::error::Error + Send + Sync>),
}
impl Error {
    pub fn http(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Http(Box::new(error))
    }
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Policy { status, .. } | Self::Upstream { status, .. } => *status,
            Self::Invalid(_) | Self::Unsupported(_) | Self::Json(_) | Self::CompatJson(_) => {
                StatusCode::BAD_REQUEST
            }
            Self::Limit(_) => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
            Self::Busy => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::BAD_GATEWAY,
        }
    }
}
