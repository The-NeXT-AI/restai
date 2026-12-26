//! Host-owned task authorization and durable media settlement, never chat metering.
use super::operations::RequestHead;
use super::*;
use crate::{
    access::{VideoJob, accounting::Accounting},
    billing::video::{VideoProvider, VideoState},
    protocol::operations::{self as api, Operation},
};

pub(super) struct ManagedVideo {
    pub ledger: Arc<Accounting>,
    pub job: Option<VideoJob>,
    pub list: Option<Bytes>,
    pub local_status: StatusCode,
    pub creates: bool,
    pub deletes: bool,
    pub observe: bool,
    poll_paths: Vec<String>,
}
fn denied() -> Error {
    Error::Policy {
        status: StatusCode::NOT_FOUND,
        reason: "video_task_not_found",
        retry_after: None,
    }
}
fn conflict() -> Error {
    Error::Policy {
        status: StatusCode::CONFLICT,
        reason: "video_task_requires_settlement",
        retry_after: None,
    }
}
fn quote_json(input: &[u8], content_type: &str, multipart: bool) -> Result<Value> {
    if !multipart {
        return crate::json::with_slice(input, |v| {
            crate::json::validate_unique(v)?;
            Ok(v.to_owned())
        });
    }
    let boundary = api::multipart::boundary(content_type)?;
    let mut map = serde_json::Map::new();
    for part in api::multipart::parse(input, boundary)? {
        if map.contains_key(part.name) {
            return Err(Error::Invalid(
                "duplicate paid video multipart field".into(),
            ));
        }
        let value = if part.name == "input_reference" {
            Value::Bool(true)
        } else {
            let text = std::str::from_utf8(&input[part.data])
                .map_err(|_| Error::Invalid("video scalar field must be UTF-8".into()))?;
            Value::String(text.into())
        };
        map.insert(part.name.into(), value);
    }
    Ok(Value::Object(map))
}
impl PreparedGateway {
    pub(super) async fn prepare_video(
        &self,
        index: usize,
        head: &RequestHead,
        input: &[u8],
        multipart: bool,
        life: &mut Lifecycle,
    ) -> Result<Option<ManagedVideo>> {
        let route = &self.routes[index];
        let Some(config) = self.config.video_model(&route.config.path) else {
            return Ok(None);
        };
        let ticket = match life.access.as_mut() {
            Some(RequestTicket::Local(t)) => t,
            _ => {
                return Err(Error::Unsupported(
                    "paid video needs native funded access".into(),
                ));
            }
        };
        let (ledger, account_index, account_id) = ticket.admit_video(&config.pricing.model)?;
        let (tenant, credential) = ticket.identity();
        let scope = config.scope(&self.config);
        let operation = route.client.operation().expect("video operation").operation;
        let creates = matches!(operation, Operation::VideoCreate | Operation::VideoRemix)
            && head.method == http::Method::POST;
        let deletes = operation == Operation::VideoDelete || head.method == http::Method::DELETE;
        let id = api::resource_id(&route.config.path, &head.path).ok_or_else(denied)?;
        let parent = if let Some(id) = id {
            Some(ledger.video_lookup(tenant, account_id, &scope, id).await?)
        } else {
            None
        };
        let mut managed = ManagedVideo {
            ledger: ledger.clone(),
            job: parent.clone(),
            list: None,
            local_status: StatusCode::OK,
            creates,
            deletes,
            observe: creates || (!deletes && operation == Operation::VideoGet),
            poll_paths: Vec::new(),
        };
        for path in &config.resource_routes {
            let r = self
                .config
                .routes
                .iter()
                .find(|r| &r.path == path)
                .expect("validated video route");
            if self
                .registry
                .adapter(&r.client_protocol)?
                .operation()
                .is_some_and(|s| s.operation == Operation::VideoGet)
            {
                managed.poll_paths.push(
                    reqwest::Url::parse(&r.upstream_url)
                        .expect("validated URL")
                        .path()
                        .replace("%7Bid%7D", "{id}"),
                );
            }
        }
        if operation == Operation::VideoCreate && head.method == http::Method::GET {
            let query = reqwest::Url::parse(&format!(
                "http://localhost/?{}",
                head.query.as_deref().unwrap_or("")
            ))
            .map_err(|_| Error::Invalid("video list query".into()))?;
            let mut limit = 20usize;
            let mut after = None;
            let mut ascending = false;
            let mut seen = std::collections::HashSet::new();
            for (k, v) in query.query_pairs() {
                if !seen.insert(k.to_string()) {
                    return Err(Error::Invalid("duplicate video list query".into()));
                }
                match k.as_ref() {
                    "limit" => {
                        limit = v
                            .parse::<usize>()
                            .ok()
                            .filter(|n| (1..=100).contains(n))
                            .ok_or_else(|| {
                                Error::Invalid("video list limit must be 1..=100".into())
                            })?
                    }
                    "after" => after = Some(v.into_owned()),
                    "order" => {
                        ascending = match v.as_ref() {
                            "asc" => true,
                            "desc" => false,
                            _ => return Err(Error::Invalid("video list order".into())),
                        }
                    }
                    _ => return Err(Error::Invalid("unsupported video list query".into())),
                }
            }
            let jobs = ledger
                .video_list(tenant, account_id, &scope, after, ascending, limit)
                .await?;
            let has_more = jobs.len() > limit;
            let data:Vec<_>=jobs.iter().take(limit).map(|j|json!({"id":j.provider_id,"object":"video","created_at":j.created_at,"model":j.quote.model,"seconds":j.quote.seconds.to_string(),"size":j.quote.rate.resolution,"status":match j.state{VideoState::Pending=>"queued",VideoState::Completed=>"completed",VideoState::Failed=>"failed"}})).collect();
            managed.list = Some(Bytes::from(crate::json::to_vec(
                &json!({"object":"list","data":data,"has_more":has_more,"first_id":data.first().map(|v|&v["id"]),"last_id":data.last().map(|v|&v["id"])}),
            )?));
        } else if creates {
            let request_fingerprint = ring::digest::digest(&ring::digest::SHA256, input)
                .as_ref()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            let input = quote_json(
                input,
                head.content_type
                    .as_ref()
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or(""),
                multipart,
            )?;
            let quote = if operation == Operation::VideoRemix {
                let p = parent.ok_or_else(denied)?;
                if !input.is_object()
                    || input
                        .as_object()
                        .expect("object")
                        .keys()
                        .any(|k| k != "prompt")
                    || !input["prompt"].is_string()
                {
                    return Err(Error::Invalid(
                        "paid remix accepts prompt only; dimensions are inherited".into(),
                    ));
                }
                config.pricing.quote_dimensions(
                    p.result
                        .as_ref()
                        .and_then(|r| r.seconds)
                        .unwrap_or(p.quote.seconds),
                    p.result.as_ref().map_or(p.quote.count, |r| r.count.max(1)),
                    &p.quote.rate.resolution,
                    p.quote.rate.audio,
                )?
            } else {
                config.pricing.quote_request(&input)?
            };
            let idempotency = match head.idempotency.as_slice() {
                [] => None,
                [key] => {
                    let key = key
                        .to_str()
                        .ok()
                        .filter(|s| {
                            !s.is_empty()
                                && s.len() <= 128
                                && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
                        })
                        .ok_or_else(|| Error::Invalid("invalid video Idempotency-Key".into()))?;
                    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
                    hash.update(head.path.as_bytes());
                    hash.update(b"\0");
                    hash.update(request_fingerprint.as_bytes());
                    let fingerprint: String = hash
                        .finish()
                        .as_ref()
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect();
                    let key_hash = ring::digest::digest(&ring::digest::SHA256, key.as_bytes())
                        .as_ref()
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect();
                    Some((key_hash, fingerprint))
                }
                _ => return Err(Error::Invalid("duplicate Idempotency-Key".into())),
            };
            let (job, replay) = ledger
                .reserve_video(
                    account_index,
                    tenant,
                    credential,
                    scope,
                    quote,
                    idempotency,
                    &config.backend,
                    |tokens| ticket.hold_media_tokens(tokens),
                )
                .await?;
            if replay {
                managed.local_status = if job.provider_id.is_some() && !job.deleted {
                    StatusCode::OK
                } else {
                    StatusCode::CONFLICT
                };
                let data = if job.deleted {
                    json!({"error":{"type":"video_task_deleted","message":"The original task was deleted; this idempotency key cannot create another job."},"reservation_id":job.reservation_id})
                } else if let Some(id) = &job.provider_id {
                    if job.quote.provider == VideoProvider::Veo {
                        json!({"name":job.result.as_ref().map(|r|&r.resource),"done":false,"restai":{"idempotent_replay":true,"reservation_id":job.reservation_id,"requires_poll":true}})
                    } else {
                        json!({"id":id,"object":"video","model":job.quote.model,"seconds":job.result.as_ref().and_then(|r|r.seconds).unwrap_or(job.quote.seconds).to_string(),"size":job.quote.rate.resolution,"status":match job.state{VideoState::Pending=>"queued",VideoState::Completed=>"completed",VideoState::Failed=>"failed"}})
                    }
                } else {
                    json!({"error":{"type":"video_creation_in_doubt","message":"The original request is durably reserved; do not submit another generation."},"reservation_id":job.reservation_id})
                };
                managed.list = Some(Bytes::from(crate::json::to_vec(&data)?));
            }
            managed.job = Some(job);
        } else if deletes && managed.job.as_ref().is_none_or(|j| j.charge_peta.is_none()) {
            return Err(conflict());
        }
        Ok(Some(managed))
    }
    pub(super) async fn video_response(
        &self,
        response: transport::UpstreamResponse,
        mut video: ManagedVideo,
        slot: &mut Option<Lifecycle>,
    ) -> Result<Response<WireBody>> {
        let status = response.status();
        let mut source = response.bytes_stream();
        let life = slot.as_mut().expect("video lifecycle");
        let mut bytes = self.pool.checkout();
        let max = self.config.max_response_bytes.min(64 * 1024);
        timeout(Duration::from_secs(self.config.body_timeout_secs), async {
            while let Some(chunk) = source.next().await {
                let chunk = chunk.map_err(|e| Error::http(e.without_url()))?;
                let length = bytes
                    .data_mut()
                    .len()
                    .checked_add(chunk.len())
                    .ok_or(Error::UpstreamLimit("video metadata"))?;
                if length > max {
                    return Err(Error::UpstreamLimit("video metadata"));
                }
                life._body_budget.resize(length)?;
                if let Some(o) = &mut life.observation {
                    o.chunk(chunk.len(), false);
                }
                bytes.data_mut().extend_from_slice(&chunk);
            }
            Ok::<_, Error>(())
        })
        .await
        .map_err(|_| Error::Timeout("video metadata"))??;
        let input: Value = if video.deletes && bytes.data_mut().is_empty() {
            json!({})
        } else {
            crate::json::with_slice(bytes.data_mut(), |v| {
                crate::json::validate_unique(v)?;
                Ok(v.to_owned())
            })
            .map_err(|_| Error::Protocol("invalid native video response JSON".into()))?
        };
        let job = video.job.as_ref().expect("managed task");
        if video.deletes {
            if input
                .get("id")
                .is_some_and(|id| id.as_str() != job.provider_id.as_deref())
            {
                return Err(Error::Protocol("video deletion ID mismatch".into()));
            }
            video.ledger.video_deleted(&job.reservation_id).await?;
        } else {
            let result = job.quote.decode_result(&input)?;
            if !video.creates && job.provider_id.as_deref() != Some(result.id()) {
                return Err(Error::Protocol(
                    "video polling returned another task".into(),
                ));
            }
            if job.quote.provider == VideoProvider::Veo
                && !video.poll_paths.iter().any(|path| {
                    let path = path.replace("{id}", result.id());
                    let path = path.trim_start_matches('/');
                    let native = path.split_once('/').map_or(path, |(version, rest)| {
                        if matches!(version, "v1" | "v1beta" | "v1alpha" | "v1beta1") {
                            rest
                        } else {
                            path
                        }
                    });
                    native == result.resource
                })
            {
                return Err(Error::Protocol(
                    "Veo operation name does not match configured poll route".into(),
                ));
            }
            let preview = life
                .observation
                .as_ref()
                .filter(|o| {
                    o.report.billing_preview.is_some()
                        && o.report.upstream_model.as_deref() == Some(job.quote.model.as_str())
                })
                .and_then(|_| {
                    crate::billing::rating::VideoFacts::completed(&job.quote, &result).ok()
                });
            video.job = Some(
                video
                    .ledger
                    .video_observe(&job.reservation_id, result)
                    .await?,
            );
            if let (Some(facts), Some(o)) = (preview, &mut life.observation) {
                o.preview(crate::billing::rating::UsageFacts::Video(&facts));
            }
        }
        let job = video.job.as_ref().expect("managed task");
        life.upstream_complete = true;
        life.ctx.state.advance(Phase::Streaming)?;
        let owner = bytes.freeze();
        let length = owner.bytes().len();
        let mut reply = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, length)
            .header(header::CACHE_CONTROL, "private, no-store")
            .header("x-request-id", life.ctx.id.to_string())
            .header("x-restai-video-reservation", &job.reservation_id);
        if let Some(charge) = &job.charge_peta {
            reply = reply.header("x-restai-video-charge-peta", charge);
        }
        Ok(reply
            .body(json_body(
                owner.bytes().clone(),
                Some(owner),
                slot.take().expect("video lifecycle"),
            ))
            .expect("video response"))
    }
}
