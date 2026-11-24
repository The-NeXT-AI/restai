//! RestAI credentials authorize one SDP exchange for the configured Live model.
use super::*;
use crate::config::{
    LIVE_SECRETS_PATH, LIVE_SESSIONS_PATH, LiveWebRtcConfig, secrets::ResolvedSecrets,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http::{HeaderMap, HeaderValue, Method};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

const KEY_PREFIX: &str = "rlw_";
const MAX_PENDING: usize = 4096;
const MAX_SDP: usize = 64 * 1024;
const MAX_ANSWER_JSON: usize = 2 * MAX_SDP;
type Digest = [u8; 32];

struct Grant {
    scope: Digest,
    deadline: Instant,
}

#[derive(Default)]
pub(super) struct Grants(Mutex<HashMap<Digest, Grant>>);

impl Grants {
    fn issue(&self, scope: Digest, ttl: Duration) -> Result<(String, u64)> {
        let mut random = [0; 32];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| Error::Busy)?;
        let value = format!("{KEY_PREFIX}{}", URL_SAFE_NO_PAD.encode(random));
        let mut grants = self.0.lock().map_err(|_| Error::Busy)?;
        let now = Instant::now();
        let expires_at = (SystemTime::now() + ttl)
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Busy)?
            .as_secs();
        grants.retain(|_, grant| grant.deadline > now);
        let id = hash(&value);
        if grants.len() >= MAX_PENDING || grants.contains_key(&id) {
            return Err(Error::Busy);
        }
        grants.insert(
            id,
            Grant {
                scope,
                deadline: now + ttl,
            },
        );
        Ok((value, expires_at))
    }

    fn authorize(&self, value: &str, scope: Digest, consume: bool) -> Result<()> {
        let valid_format = value.strip_prefix(KEY_PREFIX).is_some_and(|suffix| {
            suffix.len() == 43
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        });
        if !valid_format {
            return Err(unauthorized());
        }
        let id = hash(value);
        let mut grants = self.0.lock().map_err(|_| Error::Busy)?;
        if grants
            .get(&id)
            .is_none_or(|grant| grant.scope != scope || grant.deadline <= Instant::now())
        {
            return Err(unauthorized());
        }
        if consume {
            grants.remove(&id);
        }
        Ok(())
    }
}

fn hash(value: &str) -> Digest {
    digest::digest(&digest::SHA256, value.as_bytes())
        .as_ref()
        .try_into()
        .expect("SHA-256 length")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Endpoint {
    Issue,
    Session,
}

impl Endpoint {
    pub(super) fn for_request(method: &Method, path: &str) -> Option<Self> {
        match path {
            LIVE_SECRETS_PATH => Some(Self::Issue),
            LIVE_SESSIONS_PATH if method != Method::GET => Some(Self::Session),
            _ => None,
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Issue => LIVE_SECRETS_PATH,
            Self::Session => LIVE_SESSIONS_PATH,
        }
    }
}

pub(super) struct Prepared {
    model: String,
    issuer_key: String,
    supplier_auth: HeaderValue,
    scope: Digest,
    upstream: reqwest::Url,
    upstream_admission: Arc<Scope>,
    pool: Option<Arc<transport::OriginPool>>,
    allowed_origins: Vec<String>,
    max_ttl_secs: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueRequest {
    model: String,
    ttl_secs: Option<u64>,
}

#[derive(Deserialize)]
struct ProviderResponse {
    transport: ProviderTransport,
}

#[derive(Deserialize)]
struct ProviderTransport {
    #[serde(rename = "type")]
    kind: String,
    sdp: String,
}

impl Prepared {
    pub(super) fn new(
        policy: &LiveWebRtcConfig,
        secrets: &ResolvedSecrets,
        http: &transport::ClientPool,
        resources: &Resources,
    ) -> Result<Self> {
        let upstream = reqwest::Url::parse(&policy.upstream_url).expect("validated Live URL");
        let issuer_key = secrets.get(&policy.issuer_key_env)?;
        let api_key = secrets.get(&policy.api_key_env)?;
        if constant_time_eq(issuer_key.as_bytes(), api_key.as_bytes()) {
            return Err(Error::Config(
                "Live WebRTC issuer and upstream keys must differ".into(),
            ));
        }
        let mut supplier_auth = HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|_| Error::Config("invalid Live WebRTC upstream key".into()))?;
        supplier_auth.set_sensitive(true);
        let mut scope = digest::Context::new(&digest::SHA256);
        for field in [
            policy.model.as_str(),
            upstream.as_str(),
            &issuer_key,
            &api_key,
        ] {
            scope.update(&(field.len() as u64).to_be_bytes());
            scope.update(field.as_bytes());
        }
        scope.update(&policy.max_ttl_secs.to_be_bytes());
        Ok(Self {
            model: policy.model.clone(),
            issuer_key,
            supplier_auth,
            scope: scope.finish().as_ref().try_into().expect("SHA-256 length"),
            upstream_admission: resources.upstream(&upstream.origin().ascii_serialization()),
            pool: http.origin(&upstream),
            upstream,
            allowed_origins: policy.allowed_origins.clone(),
            max_ttl_secs: policy.max_ttl_secs,
        })
    }

    pub(super) async fn handle<B>(
        &self,
        gateway: &PreparedGateway,
        endpoint: Endpoint,
        req: Request<B>,
        id: u64,
    ) -> Response<WireBody>
    where
        B: HttpBody<Data = Bytes> + Send + 'static,
        B::Error: Send,
    {
        let origin = unique(req.headers(), "origin").and_then(|origin| match origin {
            None => Ok(None),
            Some(origin)
                if endpoint == Endpoint::Session
                    && origin.to_str().is_ok_and(|value| {
                        self.allowed_origins.iter().any(|allowed| value == allowed)
                    }) =>
            {
                Ok(Some(origin.clone()))
            }
            Some(_) => Err(crate::access::Rejection::Forbidden.error()),
        });
        let result = match origin.as_ref() {
            Ok(origin) => {
                self.exchange(gateway, endpoint, req, origin.is_some())
                    .await
            }
            Err(_) => Err(crate::access::Rejection::Forbidden.error()),
        };
        let mut response = result.unwrap_or_else(|error| error_response(&error, None));
        let headers = response.headers_mut();
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(
            "x-request-id",
            id.to_string().parse().expect("numeric request ID"),
        );
        if endpoint == Endpoint::Session {
            headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        }
        if let Ok(Some(origin)) = origin {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        }
        response
    }

    async fn exchange<B>(
        &self,
        gateway: &PreparedGateway,
        endpoint: Endpoint,
        req: Request<B>,
        has_origin: bool,
    ) -> Result<Response<WireBody>>
    where
        B: HttpBody<Data = Bytes> + Send + 'static,
        B::Error: Send,
    {
        if req.uri().query().is_some() {
            return Err(Error::Invalid(
                "Live WebRTC endpoints take no query parameters".into(),
            ));
        }
        if endpoint == Endpoint::Session && req.method() == Method::OPTIONS {
            if !has_origin
                || unique(req.headers(), "access-control-request-method")?
                    .is_none_or(|method| method != "POST")
            {
                return Err(Error::Invalid(
                    "Live WebRTC preflight requires an allowed Origin and POST".into(),
                ));
            }
            return Ok(Response::builder()
                .status(StatusCode::NO_CONTENT)
                .header(header::ACCESS_CONTROL_ALLOW_METHODS, "POST")
                .header(
                    header::ACCESS_CONTROL_ALLOW_HEADERS,
                    "Authorization, Content-Type",
                )
                .body(full(Bytes::new()))
                .expect("static preflight"));
        }
        if req.method() != Method::POST {
            return Ok(Response::builder()
                .status(StatusCode::METHOD_NOT_ALLOWED)
                .header(
                    header::ALLOW,
                    if endpoint == Endpoint::Issue {
                        "POST"
                    } else {
                        "POST, OPTIONS"
                    },
                )
                .body(full(Bytes::new()))
                .expect("static method"));
        }
        let (parts, incoming) = req.into_parts();
        let bearer = unique(&parts.headers, "authorization")?
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or_else(unauthorized)?;
        let grants = &gateway.resources.live_webrtc_grants;
        let (content_type, max) = match endpoint {
            Endpoint::Issue => {
                if !constant_time_eq(bearer.as_bytes(), self.issuer_key.as_bytes()) {
                    return Err(unauthorized());
                }
                ("application/json", 4096)
            }
            Endpoint::Session => {
                grants.authorize(bearer, self.scope, false)?;
                ("application/sdp", MAX_SDP)
            }
        };
        let max = max.min(gateway.config.max_request_bytes);
        validate_body_headers(&parts.headers, content_type, max)?;
        let (input, budget) = read_body(gateway, endpoint, incoming, max).await?;
        match endpoint {
            Endpoint::Issue => {
                let settings: IssueRequest = serde_json::from_slice(&input)
                    .map_err(|_| Error::Invalid("invalid Live client secret request".into()))?;
                if settings.model != self.model {
                    return Err(crate::access::Rejection::Forbidden.error());
                }
                let ttl = settings.ttl_secs.unwrap_or(self.max_ttl_secs.min(60));
                if !(1..=self.max_ttl_secs).contains(&ttl) {
                    return Err(Error::Invalid(
                        "Live client secret TTL is outside the configured range".into(),
                    ));
                }
                let (value, expires_at) = grants.issue(self.scope, Duration::from_secs(ttl))?;
                let response = crate::json::to_vec(&json!({
                    "value": &value, "expires_at": expires_at, "model": self.model, "session_path": LIVE_SESSIONS_PATH,
                })).and_then(|body| send_body(gateway, StatusCode::CREATED, "application/json", body, budget));
                if response.is_err() {
                    let _ = grants.authorize(&value, self.scope, true);
                }
                response
            }
            Endpoint::Session => {
                let offer = std::str::from_utf8(&input)
                    .ok()
                    .filter(|sdp| valid_sdp(sdp))
                    .ok_or_else(|| Error::Invalid("invalid Live WebRTC SDP offer".into()))?;
                self.create_session(gateway, bearer, offer, budget).await
            }
        }
    }

    async fn create_session(
        &self,
        gateway: &PreparedGateway,
        bearer: &str,
        offer: &str,
        mut budget: BodyLease,
    ) -> Result<Response<WireBody>> {
        let _permit = gateway
            .resources
            .inflight
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let _route = gateway
            .resources
            .route(LIVE_SESSIONS_PATH)
            .acquire(gateway.route_limit)?;
        let _upstream = self.upstream_admission.acquire(gateway.upstream_limit)?;
        let _activity = gateway
            .resources
            .tasks
            .enter(crate::integrations::tasks::Kind::Request);
        let body = crate::json::to_vec(&json!({
            "session": {
                "model": self.model,
                "delegation": { "type": "client" },
                "client": { "data_channel": { "allowed_client_events": ["session.close"] } },
            },
            "transport": { "type": "webrtc", "sdp": offer },
        }))?;
        budget.resize(offer.len() + body.len())?;
        let (client, _pool) = gateway.http.select(&self.upstream, self.pool.as_ref());
        let request = client
            .post(self.upstream.clone())
            .header(header::AUTHORIZATION, self.supplier_auth.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(body);
        // The provider can charge as soon as creation is dispatched. Claim the
        // grant once, across all workers, and never restore it after this point.
        gateway
            .resources
            .live_webrtc_grants
            .authorize(bearer, self.scope, true)?;
        let response = timeout(
            Duration::from_secs(gateway.config.upstream_header_timeout_secs),
            request.send(),
        )
        .await
        .map_err(|_| Error::Timeout("Live WebRTC upstream headers"))?
        .map_err(|_| bad_provider())?;
        let max = MAX_ANSWER_JSON.min(gateway.config.max_response_bytes);
        if response.status() != StatusCode::CREATED
            || response
                .content_length()
                .is_some_and(|len| len > max as u64)
        {
            return Err(bad_provider());
        }
        let mut response = response.bytes_stream();
        let mut answer = Vec::new();
        timeout(
            Duration::from_secs(gateway.config.stream_idle_timeout_secs),
            async {
                while let Some(chunk) = response.next().await {
                    let chunk = chunk.map_err(|_| bad_provider())?;
                    let len = answer.len().saturating_add(chunk.len());
                    if len > max {
                        return Err(bad_provider());
                    }
                    budget.resize(offer.len() + len)?;
                    answer.extend_from_slice(&chunk);
                }
                Ok::<_, Error>(())
            },
        )
        .await
        .map_err(|_| Error::Timeout("Live WebRTC upstream body"))??;
        let answer: ProviderResponse =
            serde_json::from_slice(&answer).map_err(|_| bad_provider())?;
        let sdp = answer.transport.sdp;
        if answer.transport.kind != "webrtc" || !valid_sdp(&sdp) {
            return Err(bad_provider());
        }
        send_body(
            gateway,
            StatusCode::CREATED,
            "application/sdp",
            sdp.into_bytes(),
            budget,
        )
    }
}

fn unauthorized() -> Error {
    crate::access::Rejection::Unauthorized.error()
}

fn bad_provider() -> Error {
    Error::Protocol("Live WebRTC upstream session creation failed".into())
}

fn unique<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a HeaderValue>> {
    let mut values = headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(Error::Invalid("duplicate Live WebRTC header".into()));
    }
    Ok(first)
}

fn valid_sdp(sdp: &str) -> bool {
    sdp.len() <= MAX_SDP
        && (sdp.starts_with("v=0\r\n") || sdp.starts_with("v=0\n"))
        && !sdp.contains('\0')
}

fn validate_body_headers(headers: &HeaderMap, mime: &str, max: usize) -> Result<()> {
    if unique(headers, "content-type")?
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_none_or(|v| !v.trim().eq_ignore_ascii_case(mime))
        || unique(headers, "content-encoding")?.is_some_and(|v| v != "identity")
    {
        return Err(Error::Policy {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            reason: "invalid_live_content_type",
            retry_after: None,
        });
    }
    if unique(headers, "content-length")?
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|len| len > max as u64)
    {
        return Err(Error::Limit("Live WebRTC request bytes"));
    }
    Ok(())
}

async fn read_body<B>(
    gateway: &PreparedGateway,
    endpoint: Endpoint,
    incoming: B,
    max: usize,
) -> Result<(Vec<u8>, BodyLease)>
where
    B: HttpBody<Data = Bytes> + Send + 'static,
    B::Error: Send,
{
    let _scope = gateway
        .resources
        .reader(endpoint.path())
        .acquire(gateway.reading_limit)?;
    let _reading = gateway
        .resources
        .reading
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error::Busy)?;
    let mut incoming = Box::pin(incoming);
    let mut bytes = Vec::new();
    let mut budget = gateway.resources.bodies.lease();
    timeout(
        Duration::from_secs(gateway.config.body_timeout_secs),
        async {
            while let Some(frame) = incoming.frame().await {
                let frame =
                    frame.map_err(|_| Error::Invalid("incomplete Live WebRTC body".into()))?;
                if let Ok(chunk) = frame.into_data() {
                    let len = bytes.len().saturating_add(chunk.len());
                    if len > max {
                        return Err(Error::Limit("Live WebRTC request bytes"));
                    }
                    budget.resize(len)?;
                    bytes.extend_from_slice(&chunk);
                }
            }
            Ok::<_, Error>(())
        },
    )
    .await
    .map_err(|_| Error::Timeout("Live WebRTC request body"))??;
    Ok((bytes, budget))
}

fn send_body(
    gateway: &PreparedGateway,
    status: StatusCode,
    content_type: &'static str,
    bytes: Vec<u8>,
    mut budget: BodyLease,
) -> Result<Response<WireBody>> {
    if bytes.len() > gateway.config.max_response_bytes {
        return Err(Error::UpstreamLimit("Live WebRTC response bytes"));
    }
    budget.resize(bytes.len())?;
    Ok(Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(body::catalog_body(Bytes::from(bytes), budget))
        .expect("static Live WebRTC response"))
}
