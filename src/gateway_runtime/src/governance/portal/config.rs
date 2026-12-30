//! Bounded external-system configuration and exact grant amount conversion.
use super::*;
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PortalConfig {
    pub url: String,
    pub service_token_env: String,
    pub node_id: String,
    pub environment: String,
    pub node_group: String,
    pub catalog_poll_secs: u64,
    pub status_interval_secs: u64,
    pub control_max_stale_secs: u64,
    pub journal: PathBuf,
    pub cache_capacity: usize,
    pub cache_max_bytes: usize,
    pub cache_ttl_ms: u64,
    pub timeout_ms: u64,
    pub max_resolving: usize,
    pub max_pending: usize,
    pub batch_records: usize,
    pub flush_interval_ms: u64,
    pub max_journal_bytes: u64,
    pub grant_amount: String,
    pub grant_tokens: u64,
    /// Number of separately bound v3 grants to request in one round trip.
    pub v3_grant_batch: usize,
    /// Maximum requests sharing one pinned, unwindowed V3 text authorization.
    pub v3_pool_size: usize,
    /// Negotiate transactional close on exhaustion and allow batching compatible pools.
    pub v3_pool_finalize: bool,
    /// Independent V3 grants per atomic settlement (requires Portal settle-many).
    pub v3_settle_batch: usize,
    /// Bounded concurrent delivery of independent settlements.
    pub settlement_concurrency: usize,
    pub request_output_bound: bool,
    /// Exact upstream URL -> hard pause/credit protocol (opt in only).
    pub stream_windows: HashMap<String, StreamWindow>,
    pub max_grants: usize,
    pub grant_max_bytes: usize,
    /// Wait for local intent and terminal fsync at request boundaries.
    pub durable_request: bool,
    /// Configured upstream URL -> trusted supplier audit source ID (not client input).
    pub supplier_routes: HashMap<String, String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamWindow {
    pub step: u64,
    pub ack_url: String,
}
impl Default for PortalConfig {
    fn default() -> Self {
        Self {
            url: "http://127.0.0.1:3000".into(),
            service_token_env: "RESTAI_PORTAL_TOKEN".into(),
            node_id: "gateway-1".into(),
            environment: "default".into(),
            node_group: "default".into(),
            catalog_poll_secs: 30,
            status_interval_secs: 10,
            control_max_stale_secs: 120,
            journal: "portal-usage.jsonl".into(),
            cache_capacity: 100_000,
            cache_max_bytes: 64 * 1024 * 1024,
            cache_ttl_ms: 5000,
            timeout_ms: 3000,
            max_resolving: 64,
            max_pending: 4096,
            batch_records: 256,
            flush_interval_ms: 2,
            max_journal_bytes: 64 * 1024 * 1024,
            grant_amount: "1".into(),
            grant_tokens: 1_000_000,
            v3_grant_batch: 1,
            v3_pool_size: 1,
            v3_pool_finalize: false,
            v3_settle_batch: 1,
            settlement_concurrency: 1,
            request_output_bound: false,
            stream_windows: HashMap::new(),
            max_grants: 4096,
            grant_max_bytes: 64 * 1024 * 1024,
            durable_request: false,
            supplier_routes: HashMap::new(),
        }
    }
}
impl PortalConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        let url = reqwest::Url::parse(&self.url)
            .map_err(|_| Error::Config("invalid portal URL".into()))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || (url.scheme() == "http"
                && !matches!(
                    url.host_str(),
                    Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
                ))
        {
            return Err(Error::Config(
                "portal URL must be HTTPS, or loopback HTTP, origin only".into(),
            ));
        }
        for (origin, w) in &self.stream_windows {
            let url = reqwest::Url::parse(origin)
                .map_err(|_| Error::Config("invalid stream window origin".into()))?;
            let ack = reqwest::Url::parse(&w.ack_url)
                .map_err(|_| Error::Config("invalid stream window acknowledgement URL".into()))?;
            if !(1..=100_000_000).contains(&w.step)
                || url.origin() != ack.origin()
                || url.as_str() != origin
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
                || url == ack
                || !ack.username().is_empty()
                || ack.password().is_some()
                || ack.query().is_some()
                || ack.fragment().is_some()
                || !(ack.scheme() == "https"
                    || (ack.scheme() == "http"
                        && matches!(ack.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))))
            {
                return Err(Error::Config(
                    "stream credit requires a trusted same-origin endpoint".into(),
                ));
            }
        }
        if !(1..=16).contains(&self.v3_grant_batch)
            || !(1..=64).contains(&self.v3_pool_size)
            || !(1..=16).contains(&self.v3_settle_batch)
            || !(1..=8).contains(&self.settlement_concurrency)
            || !(1..=86400).contains(&self.control_max_stale_secs)
            || self.control_max_stale_secs < self.catalog_poll_secs
            || !(1..=300).contains(&self.catalog_poll_secs)
            || !(1..=300).contains(&self.status_interval_secs)
            || [&self.environment, &self.node_group].iter().any(|s| {
                s.is_empty()
                    || s.len() > 128
                    || !s
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            })
            || self.service_token_env.is_empty()
            || self.node_id.is_empty()
            || self.node_id.len() > 64
            || !self
                .node_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            || self.journal.as_os_str().is_empty()
            || !(16..=1_000_000).contains(&self.cache_capacity)
            || self.cache_max_bytes < 16384
            || self.cache_max_bytes > 1024 * 1024 * 1024
            || !(100..=60000).contains(&self.cache_ttl_ms)
            || !(100..=30000).contains(&self.timeout_ms)
            || !(1..=4096).contains(&self.max_resolving)
            || !(1..=1_000_000).contains(&self.max_pending)
            || !(1..=256).contains(&self.batch_records)
            || self.batch_records > self.max_pending
            || !(1..=1000).contains(&self.flush_interval_ms)
            || self.max_journal_bytes < 65536
            || self.max_journal_bytes
                < (self.max_pending as u64)
                    .saturating_mul(if self.durable_request || !self.stream_windows.is_empty() {
                        4096
                    } else {
                        2048
                    })
                    .saturating_add(65536)
            || !(1..=65536).contains(&self.max_grants)
            || self.grant_max_bytes < 16384
            || self.grant_max_bytes > 1024 * 1024 * 1024
            || self.grant_tokens == 0
            || self.grant_tokens > i64::MAX as u64
        {
            return Err(Error::Config("invalid bounded portal configuration".into()));
        }
        if self.supplier_routes.len() > 1024
            || self.supplier_routes.iter().any(|(url, id)| {
                reqwest::Url::parse(url).is_err()
                    || id.is_empty()
                    || id.len() > 64
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            })
        {
            return Err(Error::Config("invalid supplier route binding".into()));
        }
        parse_money(&self.grant_amount)?;
        Ok(())
    }
}
pub(super) fn parse_money(text: &str) -> Result<u128> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || whole.len() > 12
        || fraction.len() > 15
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(Error::Config("invalid decimal grant amount".into()));
    }
    Ok(whole
        .parse::<u128>()
        .map_err(|_| Error::Config("grant amount overflow".into()))?
        * 1_000_000_000_000_000
        + if fraction.is_empty() {
            0
        } else {
            fraction
                .parse::<u128>()
                .map_err(|_| Error::Config("grant amount overflow".into()))?
                * 10u128.pow(15 - fraction.len() as u32)
        })
}
pub(super) fn decimal(n: u128) -> String {
    let whole = n / 1_000_000_000_000_000;
    let frac = n % 1_000_000_000_000_000;
    if frac == 0 {
        whole.to_string()
    } else {
        format!("{whole}.{frac:015}").trim_end_matches('0').into()
    }
}

#[cfg(test)]
mod settlement_tests {
    use super::*;

    #[test]
    fn settlement_limits_are_opt_in_and_bounded() {
        let mut c = PortalConfig::default();
        assert_eq!((c.v3_settle_batch, c.settlement_concurrency), (1, 1));
        assert_eq!(c.v3_pool_size, 1);
        assert!(!c.v3_pool_finalize);
        for size in [0, 1, 16, 64, 65] {
            c.v3_pool_size = size;
            assert_eq!(c.validate().is_ok(), (1..=64).contains(&size));
        }
        c.v3_pool_size = 1;
        for (batch, concurrency, valid) in [
            (1, 1, true),
            (16, 8, true),
            (0, 1, false),
            (17, 1, false),
            (1, 0, false),
            (1, 9, false),
        ] {
            c.v3_settle_batch = batch;
            c.settlement_concurrency = concurrency;
            assert_eq!(c.validate().is_ok(), valid);
        }
    }
}
