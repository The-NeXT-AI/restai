//! Bounded, host-owned snapshots. No network persistence or automatic debit.
use crate::{BillingSnapshot, Error, Result};
use std::collections::BTreeMap;
pub struct BillingLedger {
    capacity: usize,
    records: BTreeMap<String, BillingSnapshot>,
}
impl BillingLedger {
    pub fn new(capacity: usize) -> Result<Self> {
        if capacity == 0 {
            return Err(Error::Config("ledger capacity must be positive".into()));
        }
        Ok(Self {
            capacity,
            records: BTreeMap::new(),
        })
    }
    /// Upsert a cumulative revision, not an incremental debit. Returns false
    /// for duplicate/stale revisions or attempts to change a final outcome.
    pub fn record(&mut self, snapshot: BillingSnapshot) -> Result<bool> {
        if snapshot.authoritative
            || snapshot.request_id.is_empty()
            || snapshot.request_id.len() > 128
        {
            return Err(Error::Invalid("invalid client billing snapshot".into()));
        }
        let revision = snapshot
            .revision
            .parse::<u64>()
            .map_err(|_| Error::Invalid("invalid billing revision".into()))?;
        if let Some(previous) = self.records.get(&snapshot.request_id) {
            if revision
                <= previous
                    .revision
                    .parse::<u64>()
                    .expect("validated revision")
                || previous.state.is_terminal() && snapshot.state != previous.state
            {
                return Ok(false);
            }
        } else if self.records.len() >= self.capacity {
            return Err(Error::Limit("billing ledger capacity"));
        }
        self.records.insert(snapshot.request_id.clone(), snapshot);
        Ok(true)
    }
    pub fn get(&self, id: &str) -> Option<&BillingSnapshot> {
        self.records.get(id)
    }
    pub fn snapshots(&self) -> impl Iterator<Item = &BillingSnapshot> {
        self.records.values()
    }
    pub fn remove(&mut self, id: &str) -> Option<BillingSnapshot> {
        self.records.remove(id)
    }
    pub fn clear(&mut self) {
        self.records.clear();
    }
}
