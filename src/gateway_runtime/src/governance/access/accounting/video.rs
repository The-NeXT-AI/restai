//! Durable asynchronous video reservations in the SAME root ledger as tokens.
//! All journal transitions execute on the existing exclusive writer thread.
use super::*;
use crate::billing::rating::Statement;
use crate::billing::video::{VideoPricing, VideoProvider, VideoQuote, VideoResult, VideoState};
use tokio::sync::oneshot;

pub(super) const ITEMIZED: u32 = 0x4000_0000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoModelConfig {
    /// Stable deployment identity, not a client-selected provider name.
    pub backend: String,
    pub create_route: String,
    pub resource_routes: Vec<String>,
    pub pricing: VideoPricing,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoJob {
    pub reservation_id: String,
    pub tenant_id: u64,
    pub credential_id: u64,
    pub account_id: u64,
    pub grant_id: u64,
    pub scope: String,
    pub quote: VideoQuote,
    pub provider_id: Option<String>,
    pub state: VideoState,
    pub charge_peta: Option<String>,
    pub reserved_quanta: u64,
    #[serde(default)]
    pub reserved_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement: Option<Box<Statement>>,
    pub created_at: u64,
    pub deleted: bool,
    pub reconciliation: Option<String>,
    #[serde(default)]
    pub request_key: Option<String>,
    #[serde(default)]
    pub request_hash: Option<String>,
    #[serde(default)]
    pub result: Option<VideoResult>,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub(super) enum VideoEvent {
    Reserve {
        job: Box<VideoJob>,
        record: CompletionRecord,
    },
    Observe {
        reservation: String,
        provider_id: Option<String>,
        state: VideoState,
        charge_peta: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        statement: Option<Box<Statement>>,
        return_to_root: bool,
        evidence: Option<String>,
        #[serde(default)]
        result: Option<VideoResult>,
    },
    Deleted {
        reservation: String,
    },
}
pub(super) enum VideoAction {
    Reserve {
        reservation: Box<Reservation>,
        job: Box<VideoJob>,
    },
    Lookup {
        tenant: u64,
        account: u64,
        scope: String,
        id: String,
    },
    List {
        tenant: u64,
        account: u64,
        scope: String,
        after: Option<String>,
        ascending: bool,
        limit: usize,
    },
    FindRequest {
        tenant: u64,
        account: u64,
        scope: String,
        key: String,
        hash: String,
    },
    Observe {
        reservation: String,
        result: VideoResult,
    },
    Reject {
        reservation: String,
    },
    Deleted {
        reservation: String,
    },
    Inspect {
        reservation: String,
    },
    Reconcile {
        reservation: String,
        charge: String,
        evidence: String,
    },
}
pub(super) struct VideoCommand {
    action: VideoAction,
    reply: oneshot::Sender<Result<Vec<VideoJob>>>,
    /// Reserve already owns one admission slot via its Reservation.
    new_slot: bool,
}
fn policy(status: http::StatusCode, reason: &'static str) -> Error {
    Error::Policy {
        status,
        reason,
        retry_after: None,
    }
}
fn denied() -> Error {
    policy(http::StatusCode::NOT_FOUND, "video_task_not_found")
}
fn conflict() -> Error {
    policy(http::StatusCode::CONFLICT, "video_settlement_conflict")
}
fn invalid() -> Error {
    Error::Config("invalid durable video ledger transition".into())
}

pub(crate) fn validate_models(a: &AccountingConfig) -> Result<()> {
    let mut backends = std::collections::HashSet::new();
    let mut paths = std::collections::HashSet::new();
    for m in &a.video_models {
        m.pricing.validate()?;
        if m.backend.is_empty()
            || m.backend.len() > 128
            || !backends.insert(&m.backend)
            || !m.create_route.starts_with('/')
            || !paths.insert(&m.create_route)
            || m.resource_routes.is_empty()
            || m.resource_routes.len() > 8
        {
            return Err(Error::Config("invalid video backend/routes".into()));
        }
        for path in &m.resource_routes {
            if !path.starts_with('/') || !paths.insert(path) {
                return Err(Error::Config("duplicate video backend route".into()));
            }
        }
        for account in &a.accounts {
            if account.currency != m.pricing.currency {
                continue;
            }
            for rate in &m.pricing.rates {
                if quanta(m.pricing.maximum_reservation(rate)?).map_err(Rejection::error)?
                    > account.grant_quanta
                {
                    return Err(Error::Config(
                        "account grant cannot cover maximum video reservation".into(),
                    ));
                }
            }
        }
        if !a.accounts.iter().any(|c| c.currency == m.pricing.currency) {
            return Err(Error::Config("video currency has no funded account".into()));
        }
    }
    Ok(())
}
pub(crate) fn validate_routes(
    config: &crate::config::Config,
    registry: &crate::plugin::Registry,
) -> Result<()> {
    use crate::protocol::operations::{Format, Operation};
    let Some(a) = config.access.as_ref().and_then(|a| a.accounting.as_ref()) else {
        return Ok(());
    };
    for m in &a.video_models {
        let create = config
            .routes
            .iter()
            .find(|r| r.path == m.create_route)
            .ok_or_else(|| Error::Config("video create route is missing".into()))?;
        let expected = match m.pricing.provider {
            VideoProvider::Openai => Format::Openai,
            VideoProvider::Veo => Format::Veo,
        };
        let source = registry
            .adapter(&create.client_protocol)?
            .operation()
            .ok_or_else(|| Error::Config("video create route is not an operation".into()))?;
        if source.operation != Operation::VideoCreate || source.format != expected {
            return Err(Error::Config("video create protocol mismatch".into()));
        }
        let base = reqwest::Url::parse(&create.upstream_url)
            .map_err(|_| Error::Config("invalid video URL".into()))?;
        let mut has_get = false;
        for path in std::iter::once(&m.create_route).chain(m.resource_routes.iter()) {
            let route = config
                .routes
                .iter()
                .find(|r| &r.path == path)
                .ok_or_else(|| Error::Config("video resource route is missing".into()))?;
            let c = registry
                .adapter(&route.client_protocol)?
                .operation()
                .ok_or_else(|| Error::Config("video route is not an operation".into()))?;
            let u = registry
                .adapter(&route.upstream_protocol)?
                .operation()
                .ok_or_else(|| Error::Config("video upstream is not an operation".into()))?;
            let url = reqwest::Url::parse(&route.upstream_url)
                .map_err(|_| Error::Config("invalid video resource URL".into()))?;
            if c.format != expected
                || u.format != expected
                || c.operation != u.operation
                || route.upstream_model.as_deref() != Some(&m.pricing.model)
                || url.origin() != base.origin()
                || route.api_key_env != create.api_key_env
                || url.query().is_some()
            {
                return Err(Error::Config(
                    "video routes must bind one native provider/model/credential/origin".into(),
                ));
            }
            if path == &m.create_route {
                continue;
            }
            if !matches!(
                c.operation,
                Operation::VideoGet
                    | Operation::VideoContent
                    | Operation::VideoDelete
                    | Operation::VideoRemix
            ) {
                return Err(Error::Config(
                    "invalid managed video resource operation".into(),
                ));
            }
            if c.operation == Operation::VideoGet {
                has_get = true;
            }
            if expected == Format::Veo {
                let stem = base
                    .path()
                    .strip_suffix(":predictLongRunning")
                    .ok_or_else(|| {
                        Error::Config("paid Veo requires a predictLongRunning endpoint".into())
                    })?;
                let model_suffix = format!("/models/{}", m.pricing.model);
                let root = stem.strip_suffix(&model_suffix).ok_or_else(|| {
                    Error::Config("Veo endpoint model does not match video price model".into())
                })?;
                let actual = url.path().replace("%7Bid%7D", "{id}");
                if actual != format!("{stem}/operations/{{id}}")
                    && actual != format!("{root}/operations/{{id}}")
                {
                    return Err(Error::Config("Veo polling endpoint does not belong to configured model operation namespace".into()));
                }
            }
            if expected == Format::Openai {
                let suffix = match c.operation {
                    Operation::VideoContent => "/{id}/content",
                    Operation::VideoRemix => "/{id}/remix",
                    _ => "/{id}",
                };
                if route.upstream_url
                    != format!("{}{suffix}", create.upstream_url.trim_end_matches('/'))
                {
                    return Err(Error::Config(
                        "video resource URL does not belong to configured create endpoint".into(),
                    ));
                }
            }
        }
        if !has_get {
            return Err(Error::Config(
                "paid video backend requires an explicit polling route".into(),
            ));
        }
    }
    Ok(())
}
impl VideoModelConfig {
    pub(crate) fn scope(&self, config: &crate::config::Config) -> String {
        let route = config
            .routes
            .iter()
            .find(|r| r.path == self.create_route)
            .expect("validated video create route");
        let text = format!(
            "{}\0{}\0{}\0{}",
            self.backend,
            route.upstream_url,
            route.api_key_env.as_deref().unwrap_or(""),
            self.pricing.model
        );
        let hash = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
        hash.as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }
}
impl Accounting {
    async fn video_call(&self, action: VideoAction, new_slot: bool) -> Result<Vec<VideoJob>> {
        if !self.shared.healthy.load(Acquire) || self.shared.stop.load(Acquire) {
            return Err(Error::Busy);
        }
        if new_slot {
            reserve_completion_slot(&self.shared).map_err(Rejection::error)?;
        }
        let (tx, rx) = oneshot::channel();
        if self
            .shared
            .video_queue
            .push(VideoCommand {
                action,
                reply: tx,
                new_slot,
            })
            .is_err()
        {
            if new_slot {
                self.shared.pending.fetch_sub(1, Release);
            }
            return Err(Error::Busy);
        }
        self.writer.unpark();
        rx.await.map_err(|_| Error::Busy)?
    }
    #[allow(clippy::too_many_arguments)] // Account identity + immutable deployment quote, never caller-controlled money.
    pub(crate) async fn reserve_video(
        self: &Arc<Self>,
        account_index: usize,
        tenant: u64,
        credential: u64,
        scope: String,
        quote: VideoQuote,
        request: Option<(String, String)>,
        backend: &str,
        hold_tokens: impl FnOnce(u64) -> Result<()>,
    ) -> Result<(VideoJob, bool)> {
        if let Some((key, hash)) = &request
            && let Some(job) = self
                .video_call(
                    VideoAction::FindRequest {
                        tenant,
                        account: self
                            .shared
                            .accounts
                            .get(account_index)
                            .ok_or_else(denied)?
                            .config
                            .id,
                        scope: scope.clone(),
                        key: key.clone(),
                        hash: hash.clone(),
                    },
                    true,
                )
                .await?
                .pop()
        {
            return Ok((job, true));
        }
        let account = self.shared.accounts.get(account_index).ok_or_else(denied)?;
        if account.config.currency != quote.currency {
            return Err(policy(
                http::StatusCode::FORBIDDEN,
                "video_currency_mismatch",
            ));
        }
        let model_index = if quote.sale.is_some() {
            let index = self
                .shared
                .config
                .video_models
                .iter()
                .filter(|m| m.pricing.tariff.is_some())
                .position(|m| m.backend == backend)
                .ok_or_else(denied)?;
            ITEMIZED | index as u32
        } else {
            0x7fff_ffff
        };
        // Idempotent replay above is a read, even when the tenant has used all TPM.
        let tokens = quote.token_bound()?;
        hold_tokens(tokens)?;
        let mut reservation = self
            .reserve(account_index, quote.reserved_peta()?, tokens)
            .map_err(Rejection::error)?;
        let record = reservation.record_mut();
        // A rejected or deduplicated create drops the unspent reservation
        // through the normal queue. Never identify it as text price slot 0.
        record.model_index = model_index;
        record.tenant_id = tenant;
        record.credential_id = credential;
        record.price_version = quote.price_version;
        let mut bytes = [0u8; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| Error::Busy)?;
        let reservation_id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let job = VideoJob {
            reservation_id,
            tenant_id: tenant,
            credential_id: credential,
            account_id: account.config.id,
            grant_id: reservation.grant.id,
            scope,
            quote,
            provider_id: None,
            state: VideoState::Pending,
            charge_peta: None,
            reserved_quanta: reservation.record_mut().reserved_quanta,
            reserved_tokens: reservation.record_mut().reserved_tokens,
            statement: None,
            created_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            deleted: false,
            reconciliation: None,
            request_key: request.as_ref().map(|r| r.0.clone()),
            request_hash: request.map(|r| r.1),
            result: None,
        };
        let id = job.reservation_id.clone();
        let result = self
            .video_call(
                VideoAction::Reserve {
                    reservation: Box::new(reservation),
                    job: Box::new(job),
                },
                false,
            )
            .await?
            .pop()
            .ok_or_else(denied)?;
        let replay = result.reservation_id != id;
        Ok((result, replay))
    }
    pub(crate) async fn video_lookup(
        &self,
        tenant: u64,
        account: u64,
        scope: &str,
        id: &str,
    ) -> Result<VideoJob> {
        self.video_call(
            VideoAction::Lookup {
                tenant,
                account,
                scope: scope.into(),
                id: id.into(),
            },
            true,
        )
        .await?
        .pop()
        .ok_or_else(denied)
    }
    pub(crate) async fn video_list(
        &self,
        tenant: u64,
        account: u64,
        scope: &str,
        after: Option<String>,
        ascending: bool,
        limit: usize,
    ) -> Result<Vec<VideoJob>> {
        self.video_call(
            VideoAction::List {
                tenant,
                account,
                scope: scope.into(),
                after,
                ascending,
                limit,
            },
            true,
        )
        .await
    }
    pub(crate) async fn video_observe(
        &self,
        reservation: &str,
        result: VideoResult,
    ) -> Result<VideoJob> {
        self.video_call(
            VideoAction::Observe {
                reservation: reservation.into(),
                result,
            },
            true,
        )
        .await?
        .pop()
        .ok_or_else(denied)
    }
    pub(crate) async fn video_reject(&self, reservation: &str) -> Result<()> {
        self.video_call(
            VideoAction::Reject {
                reservation: reservation.into(),
            },
            true,
        )
        .await
        .map(|_| ())
    }
    pub(crate) async fn video_deleted(&self, reservation: &str) -> Result<()> {
        self.video_call(
            VideoAction::Deleted {
                reservation: reservation.into(),
            },
            true,
        )
        .await
        .map(|_| ())
    }
    pub(crate) async fn inspect_video(&self, reservation: &str) -> Result<VideoJob> {
        self.video_call(
            VideoAction::Inspect {
                reservation: reservation.into(),
            },
            true,
        )
        .await?
        .pop()
        .ok_or_else(denied)
    }
    pub(crate) async fn reconcile_video(
        &self,
        reservation: &str,
        charge: &str,
        evidence: &str,
    ) -> Result<VideoJob> {
        if evidence.trim().is_empty()
            || evidence.len() > 4096
            || charge.len() > 40
            || charge.is_empty()
            || !charge.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(Error::Invalid(
                "video reconciliation needs bounded integer peta charge and evidence".into(),
            ));
        }
        self.video_call(
            VideoAction::Reconcile {
                reservation: reservation.into(),
                charge: charge.into(),
                evidence: evidence.into(),
            },
            true,
        )
        .await?
        .pop()
        .ok_or_else(denied)
    }
}
mod ledger;
