//! The same validated ledger state machine drives a local WAL or a PostgreSQL
//! event log. Portal is a separate remote funding authority selected at admission.
use super::*;

pub(super) enum Backend {
    Local,
    #[cfg(feature = "postgres-ledger")]
    Postgres(Box<postgres::Store>),
}
impl Backend {
    pub(super) fn open(db: Database) -> Result<Self> {
        match db {
            None => Ok(Self::Local),
            #[cfg(feature = "postgres-ledger")]
            Some((cfg, url)) => postgres::Store::connect(cfg, &url)
                .map(Box::new)
                .map(Self::Postgres),
            #[cfg(not(feature = "postgres-ledger"))]
            Some(_) => Err(Error::Config("PostgreSQL billing is disabled".into())),
        }
    }
    pub(super) fn shared(&self) -> bool {
        !matches!(self, Self::Local)
    }
    pub(super) fn config(&self) -> Option<&super::super::PostgresLedger> {
        match self {
            Self::Local => None,
            #[cfg(feature = "postgres-ledger")]
            Self::Postgres(db) => Some(&db.config),
        }
    }
}

impl Ledger {
    // Acquire the database writer fence and apply the committed tail BEFORE
    // calculating any grant, resolving a receipt or deciding video ownership.
    pub(super) fn begin(&mut self) -> Result<()> {
        #[cfg(feature = "postgres-ledger")]
        if let Backend::Postgres(db) = &mut self.backend {
            let head = db.begin()?;
            self.follow(head)?;
        }
        Ok(())
    }
    #[cfg(feature = "postgres-ledger")]
    fn follow(&mut self, head: i64) -> Result<()> {
        while let Backend::Postgres(db) = &mut self.backend {
            if db.cursor == head {
                break;
            }
            for event in db.read_page(head)? {
                self.apply(&event)?;
            }
        }
        self.dirty.clear();
        Ok(())
    }
    pub(super) fn finish_read(&mut self) -> Result<()> {
        #[cfg(feature = "postgres-ledger")]
        if let Backend::Postgres(db) = &mut self.backend {
            db.unlock()?;
        }
        Ok(())
    }
    pub(super) fn publish(&mut self, _event: &Event) -> Result<()> {
        #[cfg(feature = "postgres-ledger")]
        if let Backend::Postgres(db) = &mut self.backend {
            let mut balances = Vec::new();
            for id in self.dirty.drain() {
                let a = &self.accounts[&id];
                let total = self.totals.get(&id).copied().unwrap_or_default();
                balances.push(serde_json::json!({
                    "id":id.to_string(),"currency":a.currency,
                    "funded":(a.initial_quanta+self.credits.get(&id).copied().unwrap_or_default()).to_string(),
                    "spent":total.spent.to_string(),"held":(total.frozen-total.spent).to_string()
                }));
            }
            db.commit(_event, &self.buffer, &balances)?;
        }
        Ok(())
    }
    // A database node keeps one bounded, fsynced outbox batch until COMMIT.
    // A legacy journal never gets truncated or repurposed as an outbox.
    pub(super) fn stage_batch(&mut self, _records: &[CompletionRecord]) -> Result<()> {
        #[cfg(feature = "postgres-ledger")]
        if let Backend::Postgres(db) = &self.backend {
            db.stage(&mut self.file, _records)?;
        }
        Ok(())
    }
    pub(super) fn ack_batch(&mut self) -> Result<()> {
        #[cfg(feature = "postgres-ledger")]
        if let Backend::Postgres(db) = &self.backend {
            self.file.set_len(db.header_len())?;
        }
        self.file.sync_all()?;
        Ok(())
    }
    pub(super) fn recover_database(&mut self) -> Result<()> {
        #[cfg(feature = "postgres-ledger")]
        {
            let Backend::Postgres(db) = &mut self.backend else {
                unreachable!()
            };
            // Committed positions are immutable. Replay the historical prefix
            // without a writer lock, then fence and consume the tail.
            let prefix = db.startup_head;
            let records = db.pending(&mut self.file)?;
            self.follow(prefix)?;
            if !records.is_empty() {
                self.begin()?;
                let Backend::Postgres(db) = &mut self.backend else {
                    unreachable!()
                };
                if !db.receipted(&records)? {
                    self.append(&Event::Batch {
                        id: self
                            .last_batch
                            .checked_add(1)
                            .ok_or(Error::Limit("ledger sequence"))?,
                        records,
                    })?;
                }
                self.ack_batch()?;
            }
            self.finish_read()?;
        }
        Ok(())
    }
}
