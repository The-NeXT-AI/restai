//! Explicit, bounded policy. Credentials refer to secrets, never plaintext config.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::PathBuf};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AccessConfig {
    #[serde(default)]
    pub edge_rate: Option<RateConfig>,
    #[serde(default = "default_edge_buckets")]
    pub edge_buckets: usize,
    pub pepper_secret: String,
    pub tenants: Vec<TenantConfig>,
    pub keys: Vec<KeyConfig>,
    #[serde(default)]
    pub token_models: Vec<TokenModelConfig>,
    pub accounting: Option<AccountingConfig>,
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RateConfig {
    /// 0/1 = exact shared cell; >=2 = conservative per-worker envelope slices.
    #[serde(default)]
    pub worker_slices: u16,
    pub requests: u64,
    pub period_ms: u64,
    #[serde(default)]
    pub burst_extra: u32,
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TenantConfig {
    pub id: u64,
    pub account_id: Option<u64>,
    pub rate: Option<RateConfig>,
    pub max_reading: usize,
    pub max_inflight: usize,
    pub tokens_per_minute: Option<u32>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct KeyConfig {
    pub id: u64,
    pub tenant_id: u64,
    pub secret_ref: String,
    pub rate: Option<RateConfig>,
    /// Explicit allowlists; empty does NOT mean unrestricted.
    pub routes: Vec<String>,
    pub models: Vec<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TokenModelConfig {
    pub model: String,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
}
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AccountingConfig {
    /// Only these active accounts are funded at startup; cold accounts request background grants.
    #[serde(default)]
    pub prewarm_accounts: Vec<u64>,
    /// Node-private local WAL or a PostgreSQL pending settlement outbox.
    pub journal: PathBuf,
    /// Optional operator-controlled, atomically published local supplier receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciliation_file: Option<PathBuf>,
    pub accounts: Vec<AccountConfig>,
    #[serde(default)]
    pub models: Vec<ModelConfig>,
    /// Only entries here authorize local itemized debits. Observation bindings cannot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tariffs: Vec<super::FundedTariff>,
    #[serde(default)]
    pub video_models: Vec<super::VideoModelConfig>,
    #[serde(default)]
    pub speech_models: Vec<super::SpeechModelConfig>,
    #[serde(default = "default_video_tasks")]
    pub max_video_tasks: usize,
    #[serde(default = "default_pending")]
    pub max_pending: usize,
    #[serde(default = "default_batch")]
    pub batch_records: usize,
    #[serde(default = "default_flush")]
    pub flush_interval_ms: u64,
    #[serde(default = "default_block")]
    pub credit_block_requests: u32,
}
fn default_video_tasks() -> usize {
    100_000
}
fn default_edge_buckets() -> usize {
    4096
}
fn default_pending() -> usize {
    4096
}
fn default_batch() -> usize {
    256
}
fn default_flush() -> u64 {
    2
}
fn default_block() -> u32 {
    8
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    pub id: u64,
    pub currency: String,
    /// 10^-9 currency units. Applied only when creating a new ledger account.
    pub initial_quanta: u64,
    /// Maximum concurrently frozen grant exposure (includes unknown requests).
    pub grant_quanta: u64,
    pub daily_spend_quanta: Option<u64>,
    pub monthly_spend_quanta: Option<u64>,
    pub daily_tokens: Option<u64>,
    pub monthly_tokens: Option<u64>,
}
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    pub model: String,
    pub price_version: u64,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub pricing: crate::kernel::Pricing,
}
impl AccessConfig {
    pub(crate) fn secret_refs(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.pepper_secret.as_str())
            .chain(self.keys.iter().map(|k| k.secret_ref.as_str()))
    }
    pub fn validate(&self) -> Result<()> {
        let fail = |s: &str| Error::Config(s.into());
        if self.pepper_secret.is_empty()
            || self.tenants.is_empty()
            || self.tenants.len() > 100_000
            || self.keys.is_empty()
            || self.keys.len() > 1_000_000
        {
            return Err(fail("invalid access table capacity"));
        }
        if !(16..=65536).contains(&self.edge_buckets) || !self.edge_buckets.is_power_of_two() {
            return Err(fail("edge_buckets must be power of two in 16..=65536"));
        }
        if let Some(rate) = &self.edge_rate {
            super::limits::Rate::new(rate)?;
        }
        let mut tenants = HashSet::new();
        for t in &self.tenants {
            if !tenants.insert(t.id)
                || t.max_reading == 0
                || t.max_inflight == 0
                || t.tokens_per_minute == Some(0)
            {
                return Err(fail("invalid/duplicate tenant policy"));
            }
            if let Some(rate) = &t.rate {
                super::limits::Rate::new(rate)?;
            }
        }
        let rate_cells = self
            .tenants
            .iter()
            .filter_map(|t| t.rate.as_ref())
            .map(|r| usize::from(r.worker_slices.max(1)))
            .sum::<usize>()
            + self
                .keys
                .iter()
                .filter_map(|k| k.rate.as_ref())
                .map(|r| usize::from(r.worker_slices.max(1)))
                .sum::<usize>();
        if rate_cells > 2_000_000 {
            return Err(fail("compiled rate-state capacity exhausted"));
        }
        if self.edge_rate.as_ref().is_some_and(|r| r.worker_slices > 1) {
            return Err(fail("edge buckets do not support worker_slices"));
        }
        let mut keys = HashSet::new();
        for k in &self.keys {
            if !keys.insert(k.id)
                || !tenants.contains(&k.tenant_id)
                || k.secret_ref.is_empty()
                || k.routes.is_empty()
                || k.models.is_empty()
                || k.routes.len() > 256
                || k.models.len() > 256
                || k.routes.iter().any(|s| !s.starts_with('/'))
                || k.models.iter().any(|s| s.is_empty() || s.len() > 256)
            {
                return Err(fail("invalid access key/allowlist"));
            }
            if let Some(rate) = &k.rate {
                super::limits::Rate::new(rate)?;
            }
        }
        if self.token_models.len() > 4096 {
            return Err(fail("too many token models"));
        }
        let mut token_names = HashSet::new();
        for m in &self.token_models {
            if m.model.is_empty()
                || m.model.len() > 256
                || m.max_input_tokens == 0
                || m.max_output_tokens == 0
                || m.max_input_tokens
                    .checked_add(m.max_output_tokens)
                    .is_none()
                || !token_names.insert(&m.model)
            {
                return Err(fail("invalid/duplicate token model bounds"));
            }
        }
        if let Some(a) = &self.accounting {
            if a.journal.as_os_str().is_empty()
                || a.reconciliation_file
                    .as_ref()
                    .is_some_and(|p| !p.is_absolute() || p == &a.journal)
                || a.accounts.is_empty()
                || a.accounts.len() > 100_000
                || (a.tariffs.is_empty()
                    && a.models.is_empty()
                    && a.video_models.is_empty()
                    && a.speech_models.is_empty())
                || a.video_models.len() > 4096
                || !(1..=1_000_000).contains(&a.max_video_tasks)
                || a.models.len() + a.tariffs.len() > 4096
                || !(1..=1_000_000).contains(&a.max_pending)
                || !(1..=4096).contains(&a.batch_records)
                || a.batch_records > a.max_pending
                || !(1..=1000).contains(&a.flush_interval_ms)
                || !(1..=64).contains(&a.credit_block_requests)
            {
                return Err(fail("invalid accounting capacity/configuration"));
            }
            let mut accounts = HashSet::new();
            for account in &a.accounts {
                if !accounts.insert(account.id)
                    || account.initial_quanta == 0
                    || account.grant_quanta == 0
                    || account.grant_quanta > account.initial_quanta
                    || account.currency.is_empty()
                    || account.currency.len() > 16
                    || !account.currency.bytes().all(|c| c.is_ascii_alphanumeric())
                {
                    return Err(fail("invalid accounting account"));
                }
            }
            if a.prewarm_accounts.len() > 1024
                || a.prewarm_accounts.iter().any(|id| !accounts.contains(id))
            {
                return Err(fail("invalid prewarm account list"));
            }
            if self
                .tenants
                .iter()
                .any(|t| t.account_id.is_none_or(|id| !accounts.contains(&id)))
            {
                return Err(fail("funded access requires registered account bindings"));
            }
            super::accounting::video::validate_models(a)?;
            super::speech::validate_models(a)?;
            let mut models = HashSet::new();
            let video_prices: Vec<_> = a
                .video_models
                .iter()
                .filter(|m| m.pricing.tariff.is_some())
                .collect();
            if (!a.tariffs.is_empty()
                || !video_prices.is_empty()
                || a.speech_models.iter().any(|m| m.tariff.is_some()))
                && serde_json::to_vec(&(&a.models, &a.tariffs, &a.speech_models, &video_prices))?
                    .len()
                    > 3 * 1024 * 1024
            {
                return Err(fail("local price book exceeds WAL bound"));
            }
            for t in &a.tariffs {
                let contract = t.compile()?;
                let reserve = contract.upper_bound(t.max_input_tokens, t.max_output_tokens)?;
                if !models.insert(&t.model)
                    || !a.accounts.iter().any(|x| {
                        x.currency == t.price.currency
                            && u128::from(x.grant_quanta) * super::accounting::QUANTUM >= reserve
                    })
                {
                    return Err(fail("duplicate or unfundable sale tariff"));
                }
            }
            for m in &a.models {
                if !models.insert(&m.model)
                    || m.model.is_empty()
                    || m.price_version == 0
                    || m.max_input_tokens == 0
                    || m.max_output_tokens == 0
                    || m.max_input_tokens
                        .checked_add(m.max_output_tokens)
                        .is_none()
                {
                    return Err(fail("invalid funded model capabilities"));
                }
                let p = m.pricing.compile()?;
                let reserve = p.upper_bound(m.max_input_tokens, m.max_output_tokens)?;
                if a.accounts
                    .iter()
                    .filter(|x| x.currency == m.pricing.currency)
                    .all(|x| u128::from(x.grant_quanta) * super::accounting::QUANTUM < reserve)
                {
                    return Err(fail("no account grant can cover model reservation"));
                }
            }
        } else if self.tenants.iter().any(|t| {
            t.account_id.is_some()
                || (t.tokens_per_minute.is_some() && self.token_models.is_empty())
        }) {
            return Err(fail("account binding requires accounting configuration"));
        }
        Ok(())
    }
}

/// An omitted selector keeps the existing access/Portal configuration authoritative.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BillingBackend {
    Local,
    Portal,
    Postgres(PostgresLedger),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PostgresLedger {
    /// A reference resolved by the host, never a connection string.
    pub url_secret: String,
    pub ledger_id: String,
    /// Target slice for each node. Account exposure remains a global ceiling.
    pub lease_quanta: u64,
    pub lease_tokens: u64,
}

impl BillingBackend {
    pub(crate) fn secret(&self) -> Option<&String> {
        match self {
            Self::Postgres(db) => Some(&db.url_secret),
            _ => None,
        }
    }
    pub(crate) fn validate(&self, c: &crate::config::Config) -> Result<()> {
        let funded = c.access.as_ref().is_some_and(|a| a.accounting.is_some());
        match self {
            Self::Local if funded && c.portal.is_none() => Ok(()),
            Self::Portal if c.portal.is_some() && c.access.is_none() => Ok(()),
            Self::Postgres(db) if funded && c.portal.is_none() => {
                if !cfg!(feature = "postgres-ledger") {
                    return Err(Error::Config(
                        "PostgreSQL billing requires the postgres-ledger feature".into(),
                    ));
                }
                let ident = |s: &str| {
                    !s.is_empty()
                        && s.len() <= 128
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                };
                if !ident(&db.ledger_id)
                    || !ident(&db.url_secret)
                    || db.lease_quanta == 0
                    || db.lease_tokens == 0
                    || c.access
                        .iter()
                        .any(|a| a.secret_refs().any(|k| k == db.url_secret))
                    || c.routes
                        .iter()
                        .any(|r| r.api_key_env.as_ref() == Some(&db.url_secret))
                    || c.routing
                        .deployments
                        .iter()
                        .any(|r| r.api_key_env.as_ref() == Some(&db.url_secret))
                    || c.upstream_key_env.values().any(|k| k == &db.url_secret)
                    || c.observability
                        .otel
                        .headers
                        .values()
                        .any(|k| k == &db.url_secret)
                    || c.live_webrtc
                        .iter()
                        .flat_map(|l| l.secret_refs())
                        .any(|k| k == &db.url_secret)
                    || c.federation
                        .iter()
                        .flat_map(|f| f.secret_refs())
                        .any(|k| k == &db.url_secret)
                    || c.media_storage
                        .iter()
                        .flat_map(|s| s.secret_refs())
                        .any(|k| k == db.url_secret)
                {
                    return Err(Error::Config(
                        "invalid database ledger, grant size or secret binding".into(),
                    ));
                }
                Ok(())
            }
            _ => Err(Error::Config(
                "billing_backend must select exactly one configured funding authority".into(),
            )),
        }
    }
}

#[cfg(test)]
mod backend_tests {
    use super::*;
    #[test]
    fn funding_authorities_must_be_explicit_and_exclusive() {
        let mut config: crate::config::Config =
            toml::from_str(include_str!("../../../../core/examples/access.toml")).unwrap();
        let selector: BillingBackend = toml::from_str(
            r#"type="postgres"
url_secret="LEDGER_URL"
ledger_id="billing"
lease_quanta=10000000
lease_tokens=100000"#,
        )
        .unwrap();
        assert_eq!(
            selector.validate(&config).is_ok(),
            cfg!(feature = "postgres-ledger")
        );
        assert!(BillingBackend::Local.validate(&config).is_ok());
        assert!(BillingBackend::Portal.validate(&config).is_err());
        config.portal = Some(Default::default());
        assert!(selector.validate(&config).is_err());
        assert!(BillingBackend::Local.validate(&config).is_err());
        config.access = None;
        assert!(selector.validate(&config).is_err());
        assert!(BillingBackend::Portal.validate(&config).is_ok());
    }
}
