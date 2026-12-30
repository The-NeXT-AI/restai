//! Local reconciliation runs on the exclusive accounting writer. A trusted
//! operator publishes an atomic snapshot, never a client-supplied price.
use super::super::ModelConfig;
use super::*;
use crate::billing::{BillingRecord, ProviderDetails, rating::Statement};
use std::{collections::HashSet, path::Path};

impl Accounting {
    pub(crate) fn reconciliation_enabled(&self) -> bool {
        self.shared.config.reconciliation_file.is_some()
    }
}
impl Reservation {
    pub(crate) fn correlation(&self) -> Option<String> {
        let record = self.record.as_ref()?;
        record.reconcile_output_cap?;
        Some(event_id(record))
    }
}
fn event_id(r: &CompletionRecord) -> String {
    format!("{:032x}:{}", u128::from_be_bytes(r.boot), r.sequence)
}
fn invalid() -> Error {
    Error::Config("invalid local reconciliation evidence".into())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Receipt {
    event_id: String,
    receipt_id: String,
    grant_id: u64,
    account_id: u64,
    model: String,
    currency: String,
    price_version: u64,
    result: Terminal,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "outcome",
    rename_all = "SCREAMING_SNAKE_CASE",
    deny_unknown_fields
)]
enum Terminal {
    Final {
        input: u64,
        output: u64,
        cached: u64,
        created: u64,
        total: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Box<ProviderDetails>>,
    },
    NoCharge {},
    Unsent {},
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Resolution {
    proof: Receipt,
    #[serde(with = "optional_decimal")]
    charge_peta: Option<u128>,
    statement: Option<Box<Statement>>,
}

struct Pending {
    original: CompletionRecord,
    legacy: Option<Arc<ModelConfig>>,
}
#[derive(Default)]
pub(super) struct Index {
    // Only the current boot and still-open legacy records retain a price snapshot.
    books: HashMap<[u8; 16], Vec<Arc<ModelConfig>>>,
    pending: HashMap<String, Pending>,
    // These holds have no automated receipt path. Count them without retaining
    // an extra copy of every historical record.
    unbound: u64,
    consumed: HashSet<String>,
}
impl Index {
    pub(super) fn price_book(&mut self, boot: [u8; 16], models: &[ModelConfig], shared: bool) {
        if !shared {
            self.books.clear();
        }
        self.books
            .insert(boot, models.iter().cloned().map(Arc::new).collect());
    }
    pub(super) fn unknown_count(&self) -> u64 {
        self.unbound + self.pending_count()
    }
    pub(super) fn pending_count(&self) -> u64 {
        self.pending.len() as u64
    }
    pub(super) fn track(&mut self, r: &CompletionRecord) -> Result<()> {
        if r.reconcile_output_cap.is_none() {
            self.unbound = self.unbound.checked_add(1).ok_or_else(invalid)?;
            return Ok(());
        }
        if r.speech.is_some() || r.realtime.is_some() {
            return Err(invalid());
        }
        let legacy = if r.rating.is_some() {
            None
        } else {
            let models = self.books.get(&r.boot).ok_or_else(invalid)?;
            Some(
                models
                    .get(r.model_index as usize)
                    .ok_or_else(invalid)?
                    .clone(),
            )
        };
        if self
            .pending
            .insert(
                event_id(r),
                Pending {
                    original: r.clone(),
                    legacy,
                },
            )
            .is_some()
        {
            return Err(invalid());
        }
        Ok(())
    }
}

impl Ledger {
    // Pure preflight before appending. Replay verifies the same transition and
    // the persisted charge/statement using the original boot, price and cap.
    fn preview_resolution(&self, proof: &Receipt) -> Result<(Resolution, RootGrant)> {
        let pending = self
            .reconciliation
            .pending
            .get(&proof.event_id)
            .ok_or_else(invalid)?;
        let r = &pending.original;
        let cap = r.reconcile_output_cap.ok_or_else(invalid)?;
        let mut g = *self.grants.get(&r.grant_id).ok_or_else(invalid)?;
        let account = self.accounts.get(&r.account_id).ok_or_else(invalid)?;
        if proof.grant_id != r.grant_id
            || proof.account_id != r.account_id
            || proof.price_version != r.price_version
            || proof.currency != account.currency
            || proof.receipt_id.is_empty()
            || proof.receipt_id.len() > 160
            || !proof.receipt_id.bytes().all(|c| c.is_ascii_graphic())
            || self.reconciliation.consumed.contains(&proof.receipt_id)
        {
            return Err(invalid());
        }
        let legacy;
        let (model, version, currency, max_in, max_out, price) = if let Some(m) = &pending.legacy {
            legacy = m.pricing.compile()?;
            (
                &m.model,
                m.price_version,
                &m.pricing.currency,
                m.max_input_tokens,
                m.max_output_tokens,
                &legacy,
            )
        } else {
            let (m, price) = self
                .tariff_books
                .get(&(r.boot, r.model_index))
                .ok_or_else(invalid)?;
            if r.rating.as_deref().is_none_or(|e| e.output_cap != cap) {
                return Err(invalid());
            }
            (
                &m.model,
                m.price.version,
                &m.price.currency,
                m.max_input_tokens,
                m.max_output_tokens,
                price,
            )
        };
        let input_bound = r.funded_input.map_or(max_in, |n| n.get());
        if input_bound > max_in {
            return Err(invalid());
        }
        let ceiling = if r.funded_input.is_some() {
            price.text_upper_bound(input_bound, cap)?
        } else {
            price.upper_bound(max_in, cap)?
        };
        if model != &proof.model
            || version != proof.price_version
            || currency != &proof.currency
            || cap > max_out
            || quanta(ceiling).map_err(|_| invalid())? != r.reserved_quanta
        {
            return Err(invalid());
        }
        let floor = r.usage;
        let (cost, tokens, statement) = match &proof.result {
            Terminal::Final {
                input,
                output,
                cached,
                created,
                total,
                details,
            } => {
                if *input > input_bound
                    || *output > cap
                    || input.checked_add(*output) != Some(*total)
                    || cached.checked_add(*created).is_none_or(|n| n > *input)
                    || floor.input.unwrap_or(0) > *input
                    || floor.output.unwrap_or(0) > *output
                    || floor.cached.unwrap_or(0) > *cached
                    || floor.created.unwrap_or(0) > *created
                    || details.as_ref().is_some_and(|d| {
                        d.invalid
                            || d.served_model
                                .as_ref()
                                .is_some_and(|m| m.is_empty() || m.len() > 256)
                    })
                    || (pending.legacy.is_some() && details.is_some())
                {
                    return Err(invalid());
                }
                let usage = BillingRecord {
                    input_tokens: Some(*input),
                    output_tokens: Some(*output),
                    cached_input_tokens: Some(*cached),
                    cache_creation_input_tokens: Some(*created),
                    provider_details: details.clone(),
                    ..Default::default()
                };
                let rated = price.settle(&usage, None, ceiling)?.ok_or_else(invalid)?;
                (
                    rated.peta,
                    if r.reserved_tokens > 0 { *total } else { 0 },
                    rated.statement,
                )
            }
            Terminal::NoCharge {} | Terminal::Unsent {} => {
                if [floor.input, floor.output, floor.cached, floor.created]
                    .into_iter()
                    .flatten()
                    .any(|n| n > 0)
                {
                    return Err(invalid());
                }
                (0, 0, None)
            }
        };
        let money = quanta(cost).map_err(|_| invalid())?;
        let refund = r.reserved_quanta.checked_sub(money).ok_or_else(invalid)?;
        let refund_tokens = r.reserved_tokens.checked_sub(tokens).ok_or_else(invalid)?;
        g.unknown = g
            .unknown
            .checked_sub(r.reserved_quanta)
            .ok_or_else(invalid)?;
        g.unknown_tokens = g
            .unknown_tokens
            .checked_sub(r.reserved_tokens)
            .ok_or_else(invalid)?;
        g.spent = g.spent.checked_add(money).ok_or_else(invalid)?;
        g.spent_tokens = g.spent_tokens.checked_add(tokens).ok_or_else(invalid)?;
        // Release at the root only. TLS slices have already consumed the full
        // reservation and must never receive the same unused credit again.
        g.returned = g.returned.checked_add(refund).ok_or_else(invalid)?;
        g.returned_tokens = g
            .returned_tokens
            .checked_add(refund_tokens)
            .ok_or_else(invalid)?;
        if !g.valid_balance() {
            return Err(invalid());
        }
        Ok((
            Resolution {
                proof: proof.clone(),
                charge_peta: Some(cost),
                statement,
            },
            g,
        ))
    }
    pub(super) fn apply_resolution(&mut self, resolution: &Resolution) -> Result<()> {
        let proof = &resolution.proof;
        let (expected, g) = self.preview_resolution(proof)?;
        if &expected != resolution {
            return Err(invalid());
        }
        self.replace_grant(proof.grant_id, g);
        self.reconciliation.pending.remove(&proof.event_id);
        self.reconciliation
            .consumed
            .insert(proof.receipt_id.clone());
        Ok(())
    }

    pub(super) fn reconcile(&mut self, path: &Path) -> Result<(u64, u64)> {
        // No partial page on malformed JSON or conflicting identities. An
        // unavailable feed must not block paid admission or release a hold.
        let Some(page) = read_page(path) else {
            return Ok((0, 0));
        };
        let mut resolved = 0;
        let mut paid = 0;
        for proof in page {
            self.begin()?;
            if !self.reconciliation.pending.contains_key(&proof.event_id) {
                self.finish_read()?;
                continue;
            }
            let Ok((resolution, _)) = self.preview_resolution(&proof) else {
                self.finish_read()?;
                continue;
            };
            self.append(&Event::Resolution {
                resolution: Box::new(resolution),
            })?;
            resolved += 1;
            paid += u64::from(matches!(proof.result, Terminal::Final { .. }));
        }
        if resolved > 0 {
            self.file.sync_all()?
        }
        Ok((resolved, paid))
    }
}

fn read_page(path: &Path) -> Option<Vec<Receipt>> {
    const MAX: u64 = 1024 * 1024;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX {
        return None;
    }
    let mut data = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() as u64 > MAX {
        return None;
    }
    let page: Vec<Receipt> = serde_json::from_slice(&data).ok()?;
    if page.len() > 128 {
        return None;
    }
    let mut events = HashSet::new();
    let mut ids = HashSet::new();
    if page
        .iter()
        .any(|p| !events.insert(&p.event_id) || !ids.insert(&p.receipt_id))
    {
        return None;
    }
    Some(page)
}
