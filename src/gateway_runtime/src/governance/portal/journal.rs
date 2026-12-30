//! Exclusive, bounded WAL, durable acknowledgments, batching and conservative recovery.
use super::*;
pub(super) struct Journal {
    pub(super) file: File,
    lock: PathBuf,
    pub(super) size: u64,
}
impl Drop for Journal {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.lock);
    }
}
impl Journal {
    pub(super) fn open(config: &PortalConfig) -> Result<(Self, VecDeque<Completion>)> {
        let lock = config.journal.with_extension("portal.lock");
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut guard=options.open(&lock).map_err(|_|Error::Config("portal journal is locked; verify prior process has exited before removing stale .portal.lock".into()))?;
        writeln!(guard, "{}", std::process::id())?;
        guard.sync_all()?;
        let mut options = OpenOptions::new();
        // The exclusive lock and single writer provide append ownership. On
        // Windows append(true), even with write(true), omits FILE_WRITE_DATA,
        // so the handle cannot truncate the WAL during compaction.
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = match options.open(&config.journal) {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&lock);
                return Err(e.into());
            }
        };
        #[cfg(unix)]
        {
            File::open(
                config
                    .journal
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| std::path::Path::new(".")),
            )?
            .sync_all()?;
        }
        let mut journal = Self {
            size: file.metadata()?.len(),
            file,
            lock,
        };
        if journal.size > config.max_journal_bytes {
            return Err(Error::Config("portal WAL exceeds configured bound".into()));
        }
        let mut pending = HashMap::<String, Delivery>::new();
        let mut order = Vec::new();
        // A pending delivery may supersede a pre-dispatch intent exactly once.
        // Never allow a duplicate terminal or a delayed intent to revive an ACK.
        let mut intents = HashSet::new();
        let mut acknowledged = HashMap::<String, [u8; 32]>::new();
        let fingerprint = |d: &Delivery| -> Result<[u8; 32]> {
            Ok(
                ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(d)?)
                    .as_ref()
                    .try_into()
                    .expect("SHA256 length"),
            )
        };
        let mut reader = BufReader::new(journal.file.try_clone()?);
        let mut line = String::new();
        loop {
            line.clear();
            let n = (&mut reader).take(1024 * 1024 + 1).read_line(&mut line)?;
            if n == 0 {
                break;
            }
            if !line.ends_with('\n') || n > 1024 * 1024 {
                return Err(Error::Config(
                    "torn or oversized portal WAL; preserve for recovery".into(),
                ));
            }
            let entry = serde_json::from_str::<WalRecord>(&line)
                .map_err(|_| Error::Config("corrupt portal WAL".into()))?;
            let intent = matches!(&entry, WalRecord::Intent { .. });
            match entry {
                WalRecord::Intent { delivery } | WalRecord::Pending { delivery } => {
                    if !matches!(delivery.path.as_str(), "settle" | "returns" | "tasks/bind")
                        || delivery.body["node_id"].as_str() != Some(config.node_id.as_str())
                    {
                        return Err(Error::Config(
                            "portal WAL producer/endpoint mismatch".into(),
                        ));
                    }
                    if let Some(previous) = acknowledged.get(&delivery.id) {
                        if !intent && *previous != fingerprint(&delivery)? {
                            return Err(Error::Config(
                                "conflicting acknowledged Portal event".into(),
                            ));
                        }
                        continue;
                    }
                    if let Some(old) = pending.get(&delivery.id) {
                        if !intents.contains(&delivery.id) && intent {
                            continue;
                        }
                        let transition = intents.contains(&delivery.id) && !intent;
                        if old.path != delivery.path || (!transition && old.body != delivery.body) {
                            return Err(Error::Config(
                                "conflicting Portal delivery identity".into(),
                            ));
                        }
                    } else {
                        order.push(delivery.id.clone());
                    }
                    if intent {
                        intents.insert(delivery.id.clone());
                    } else {
                        intents.remove(&delivery.id);
                    }
                    pending.insert(delivery.id.clone(), delivery);
                }
                WalRecord::Ack { id } => {
                    intents.remove(&id);
                    if let Some(old) = pending.remove(&id) {
                        acknowledged.insert(id, fingerprint(&old)?);
                    }
                }
            }
        }
        if pending.len() > config.max_pending {
            return Err(Error::Config(
                "recovered portal WAL exceeds max_pending".into(),
            ));
        }
        journal.file.seek(std::io::SeekFrom::End(0))?;
        let queue = order
            .into_iter()
            .filter_map(|id| pending.remove(&id))
            .map(|delivery| Completion {
                delivery,
                refund: None,
                intent: false,
                persisted: None,
            })
            .collect();
        Ok((journal, queue))
    }
    pub(super) fn append(&mut self, record: &WalRecord, limit: u64) -> Result<()> {
        let mut bytes = serde_json::to_vec(record).map_err(|_| unavailable())?;
        bytes.push(b'\n');
        if self.size + bytes.len() as u64 > limit {
            return Err(Error::Config("portal WAL capacity exhausted".into()));
        }
        // set_len does not reset the cursor; also append at EOF after replay
        // or replacement without relying on platform-specific append access.
        self.file.seek(std::io::SeekFrom::End(0))?;
        self.file.write_all(&bytes)?;
        self.size += bytes.len() as u64;
        Ok(())
    }
    pub(super) fn rewrite(
        &mut self,
        config: &PortalConfig,
        pending: &VecDeque<Completion>,
        intents: &HashMap<String, Delivery>,
    ) -> Result<()> {
        let temporary = config
            .journal
            .with_extension(format!("compact-{}", random_hex()?));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        for delivery in intents.values() {
            let mut bytes = serde_json::to_vec(&WalRecord::Intent {
                delivery: delivery.clone(),
            })
            .map_err(|_| unavailable())?;
            bytes.push(b'\n');
            file.write_all(&bytes)?;
        }
        for item in pending {
            let mut bytes = serde_json::to_vec(&WalRecord::Pending {
                delivery: item.delivery.clone(),
            })
            .map_err(|_| unavailable())?;
            bytes.push(b'\n');
            file.write_all(&bytes)?;
        }
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, &config.journal)?;
        #[cfg(unix)]
        {
            File::open(
                config
                    .journal
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| std::path::Path::new(".")),
            )?
            .sync_all()?;
        }
        self.file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&config.journal)?;
        self.size = self.file.metadata()?.len();
        Ok(())
    }
    pub(super) fn compact(&mut self) -> Result<()> {
        self.file.set_len(0)?;
        self.file.sync_all()?;
        self.size = 0;
        Ok(())
    }
}
// Only live metered completions on independent grants may bypass each other.
// Recovered WAL records, task bindings and legacy settlements remain barriers.
fn metered_account(p: &Completion) -> Option<&str> {
    let g = &p.refund.as_ref()?.0;
    (p.delivery.path == "settle" && g.wire.meter_budget.is_some() && g.wire.pool_size.is_none())
        .then_some(g.wire.account_id.as_str())
}
fn pool_id(p: &Completion) -> Option<&str> {
    let g = &p.refund.as_ref()?.0;
    (p.delivery.path == "settle" && g.wire.pool_size.is_some()).then_some(g.wire.grant_id.as_str())
}
fn finalizing_account(p: &Completion) -> Option<&str> {
    let g = &p.refund.as_ref()?.0;
    (pool_id(p).is_some() && g.wire.pool_finalize).then_some(g.wire.account_id.as_str())
}
struct InFlight {
    pools: HashSet<String>,
    parallel: bool,
    path: String,
    ids: HashSet<String>,
    count: usize,
    task: tokio::task::JoinHandle<Result<serde_json::Value>>,
}
fn remote(
    runtime: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    shared: &Arc<Shared>,
    path: String,
    body: Option<serde_json::Value>,
) -> tokio::task::JoinHandle<Result<serde_json::Value>> {
    let client = client.clone();
    let shared = shared.clone();
    let writer = std::thread::current();
    runtime.spawn(async move {
        let result = request(&client, &shared, &path, body.as_ref()).await;
        writer.unpark();
        result
    })
}
pub(super) fn writer(s: Arc<Shared>, ready: std::sync::mpsc::SyncSender<Result<()>>) {
    let (mut journal, mut pending) = match Journal::open(&s.config) {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
    {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e.into()));
            return;
        }
    };
    let client = match client(s.config.timeout_ms) {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    s.pending.store(pending.len(), Release);
    s.healthy.store(true, Release);
    let _ = ready.send(Ok(()));
    let mut failures = 0u32;
    let mut retry_at = Instant::now();
    let mut flights = Vec::<InFlight>::new();
    let mut changes = None::<tokio::task::JoinHandle<Result<serde_json::Value>>>;
    let mut intents = HashMap::<String, Delivery>::new();
    let mut stop_since = None;
    let mut last_retire = Instant::now();
    let mut cursor: Option<String> = None;
    let mut last_changes = Instant::now() - Duration::from_secs(2);
    // Provider catalog sync: pulled once at boot and after every
    // CATALOG_CHANGED event; failures back off and keep the old catalog.
    let mut catalog_dirty = true;
    let mut catalog_retry_at = Instant::now();
    let mut catalog: Option<tokio::task::JoinHandle<Result<serde_json::Value>>> = None;
    let mut last_catalog_poll = Instant::now();
    let mut status_flight = None::<tokio::task::JoinHandle<Result<serde_json::Value>>>;
    let mut last_status = Instant::now() - Duration::from_secs(s.config.status_interval_secs);
    loop {
        if last_catalog_poll.elapsed() >= Duration::from_secs(s.config.catalog_poll_secs) {
            catalog_dirty = true;
            last_catalog_poll = Instant::now();
        }
        if status_flight.as_ref().is_some_and(|f| f.is_finished()) {
            let task = status_flight.take().expect("status flight");
            let _ = runtime.block_on(task);
        }
        if status_flight.is_none()
            && last_status.elapsed() >= Duration::from_secs(s.config.status_interval_secs)
            && !s.stop.load(Acquire)
        {
            // Snapshot only when a report is due; the fast settlement loop must not clone status maps.
            last_status = Instant::now();
            let status = s.control_status.lock().ok().and_then(|mut v| {
                if v.desired_revision == 0 {
                    return None;
                }
                v.sequence = v.sequence.saturating_add(1);
                Some(v.clone())
            });
            if let Some(status) = status {
                status_flight = Some(remote(
                    &runtime,
                    &client,
                    &s,
                    "status".into(),
                    Some(serde_json::to_value(status).expect("status serializable")),
                ));
            }
        }
        // Use one stop snapshot for retirement and termination. If the host
        // signals stop between these phases we must run another pass before
        // observing an empty delivery queue as a completed shutdown.
        let draining = s.stop.load(Acquire);
        let result = (|| -> Result<bool> {
            let mut appended = false;
            let mut confirmations = Vec::new();
            let mut delivered = false;
            for _ in 0..s.config.batch_records {
                let Some(c) = s.queue.pop() else {
                    break;
                };
                let record = if c.intent {
                    WalRecord::Intent {
                        delivery: c.delivery.clone(),
                    }
                } else {
                    WalRecord::Pending {
                        delivery: c.delivery.clone(),
                    }
                };
                journal.append(&record, s.config.max_journal_bytes)?;
                let mut c = c;
                if let Some(tx) = c.persisted.take() {
                    confirmations.push(tx);
                }
                if c.intent {
                    intents.insert(c.delivery.id.clone(), c.delivery);
                } else {
                    intents.remove(&c.delivery.id);
                    pending.push_back(c);
                }
                appended = true;
            }
            if appended {
                journal.file.sync_all()?;
                for tx in confirmations {
                    let _ = tx.send(());
                }
            }
            while let Some(index) = flights.iter().position(|f| f.task.is_finished()) {
                let flight = flights.swap_remove(index);
                let response = runtime.block_on(flight.task).map_err(|_| unavailable())?;
                if matches!(&response,Err(Error::Policy{status,..}) if status.is_client_error()) {
                    return Err(unavailable());
                }
                if response.is_err() {
                    failures = (failures + 1).min(6);
                    retry_at = Instant::now() + Duration::from_millis(25 * (1u64 << failures));
                }
                if let Ok(response) = response {
                    if Instant::now() >= retry_at {
                        failures = 0;
                    }
                    if matches!(flight.path.as_str(), "settle" | "settle-many")
                        && response["accepted"]
                            .as_u64()
                            .unwrap_or(u64::MAX)
                            .saturating_add(response["duplicates"].as_u64().unwrap_or(u64::MAX))
                            != flight.count as u64
                    {
                        return Err(unavailable());
                    }
                    for p in pending
                        .iter()
                        .filter(|p| flight.ids.contains(&p.delivery.id))
                    {
                        journal.append(
                            &WalRecord::Ack {
                                id: p.delivery.id.clone(),
                            },
                            s.config.max_journal_bytes,
                        )?;
                    }
                    journal.file.sync_all()?;
                    delivered = true;
                    for _ in 0..pending.len() {
                        let p = pending.pop_front().ok_or_else(unavailable)?;
                        if !flight.ids.contains(&p.delivery.id) {
                            pending.push_back(p);
                            continue;
                        }
                        if let Some((grant, money, tokens)) = p.refund {
                            if let Ok(mut c) = grant.credit.lock() {
                                c.money += money;
                                c.tokens += tokens;
                            }
                            grant.active.fetch_sub(1, Release);
                            if p.delivery.body["records"][0]["outcome"] == "UNKNOWN" {
                                s.unknown.fetch_add(1, Relaxed);
                            } else {
                                s.settled.fetch_add(1, Relaxed);
                            }
                        }
                        s.pending.fetch_sub(1, Release);
                    }
                }
            }
            while flights.len() < s.config.settlement_concurrency
                && Instant::now() >= retry_at
                && flights.iter().all(|f| f.parallel)
            {
                let mut ready = pending.iter().filter(|p| {
                    !flights.iter().any(|f| {
                        f.ids.contains(&p.delivery.id)
                            || pool_id(p).is_some_and(|id| f.pools.contains(id))
                    })
                });
                let Some(first) = ready.next() else { break };
                let account = metered_account(first);
                let pool = pool_id(first);
                if pool.is_none() && account.is_none() && !flights.is_empty() {
                    break;
                }
                let delivery = &first.delivery;
                let mut ids = HashSet::from([delivery.id.clone()]);
                let mut body = delivery.body.clone();
                let mut path = delivery.path.clone();
                let mut pools = HashSet::new();
                if let Some(id) = pool {
                    pools.insert(id.to_owned());
                }
                if let Some(owner) =
                    finalizing_account(first).filter(|_| s.config.v3_settle_batch > 1)
                {
                    // Only live, negotiated pools can coalesce. WAL replay, task and
                    // return records are barriers. Keep each grant in one flight.
                    let mut batches =
                        vec![serde_json::from_value::<Batch>(body).map_err(|_| unavailable())?];
                    let mut bytes = serde_json::to_vec(&delivery.body)
                        .map_err(|_| unavailable())?
                        .len();
                    for p in ready
                        .take_while(|p| finalizing_account(p).is_some())
                        .filter(|p| {
                            finalizing_account(p) == Some(owner)
                                && p.delivery.body["boot"] == delivery.body["boot"]
                        })
                        .take(s.config.batch_records - 1)
                    {
                        bytes += serde_json::to_vec(&p.delivery.body)
                            .map_err(|_| unavailable())?
                            .len();
                        if bytes > 960 * 1024 {
                            break;
                        }
                        let next: Batch = serde_json::from_value(p.delivery.body.clone())
                            .map_err(|_| unavailable())?;
                        if let Some(batch) =
                            batches.iter_mut().find(|b| b.grant_id == next.grant_id)
                        {
                            batch.records.extend(next.records);
                        } else if batches.len() < s.config.v3_settle_batch {
                            pools.insert(next.grant_id.clone());
                            batches.push(next);
                        } else {
                            break;
                        }
                        ids.insert(p.delivery.id.clone());
                    }
                    body = if batches.len() > 1 {
                        path = "settle-many".into();
                        serde_json::to_value(batches)
                    } else {
                        serde_json::to_value(&batches[0])
                    }
                    .map_err(|_| unavailable())?;
                } else if let Some(account) = account {
                    let mut batches = vec![body];
                    let mut bytes = serde_json::to_vec(&batches[0])
                        .map_err(|_| unavailable())?
                        .len();
                    let limit = s.config.v3_settle_batch.min(s.config.batch_records);
                    for p in ready
                        .take_while(|p| metered_account(p).is_some())
                        .filter(|p| {
                            metered_account(p) == Some(account)
                                && p.delivery.body["boot"] == delivery.body["boot"]
                        })
                        .take(limit - 1)
                    {
                        bytes += serde_json::to_vec(&p.delivery.body)
                            .map_err(|_| unavailable())?
                            .len();
                        // Leave space for envelope and separators under Portal's 1 MiB cap.
                        if bytes > 960 * 1024 {
                            break;
                        }
                        batches.push(p.delivery.body.clone());
                        ids.insert(p.delivery.id.clone());
                    }
                    if batches.len() > 1 {
                        path = "settle-many".into();
                        body = serde_json::Value::Array(batches);
                    } else {
                        body = batches.pop().ok_or_else(unavailable)?;
                    }
                } else if path == "settle" {
                    let mut batch: Batch =
                        serde_json::from_value(body).map_err(|_| unavailable())?;
                    // A shared grant must use the same-grant, ordered path.
                    let mut bytes = serde_json::to_vec(&delivery.body)
                        .map_err(|_| unavailable())?
                        .len();
                    for p in ready
                        .filter(|p| {
                            p.delivery.path == "settle"
                                && p.delivery.body["grant_id"] == delivery.body["grant_id"]
                                && p.delivery.body["boot"] == delivery.body["boot"]
                        })
                        .take(s.config.batch_records - 1)
                    {
                        bytes += serde_json::to_vec(&p.delivery.body)
                            .map_err(|_| unavailable())?
                            .len();
                        if bytes > 960 * 1024 {
                            break;
                        }
                        let more: Batch = serde_json::from_value(p.delivery.body.clone())
                            .map_err(|_| unavailable())?;
                        batch.records.extend(more.records);
                        ids.insert(p.delivery.id.clone());
                    }
                    body = serde_json::to_value(batch).map_err(|_| unavailable())?;
                }
                let task = remote(&runtime, &client, &s, path.clone(), Some(body));
                flights.push(InFlight {
                    parallel: account.is_some() || pool.is_some(),
                    pools,
                    path,
                    count: ids.len(),
                    ids,
                    task,
                });
            }
            if changes.as_ref().is_some_and(|t| t.is_finished()) {
                let task = changes.take().ok_or_else(unavailable)?;
                if let Ok(Ok(v)) = runtime.block_on(task) {
                    if v["events"].as_array().is_some_and(|v| !v.is_empty()) {
                        s.cache_epoch.fetch_add(1, AcqRel);
                        for (i, c) in s.cache.iter().enumerate() {
                            if let Ok(mut c) = c.lock() {
                                c.clear();
                                s.cache_bytes[i].store(0, Relaxed);
                            }
                        }
                        if let Some(events) = v["events"].as_array() {
                            for event in events {
                                if event["kind"] == "CATALOG_CHANGED" {
                                    catalog_dirty = true;
                                }
                                if event["kind"] == "KEY_REVOKED"
                                    && let Some(key) = event["key_id"].as_str()
                                {
                                    if let Ok(grants) = s.grants.lock()
                                        && let Some(list) = grants.get(key)
                                    {
                                        for grant in list {
                                            grant.retire.store(true, Release);
                                        }
                                    }
                                    if let Ok(mut requests) = s.grant_requests.lock() {
                                        requests.remove(key);
                                    }
                                }
                            }
                        }
                    }
                    cursor = v["cursor"].as_str().map(str::to_owned);
                }
                last_changes = Instant::now();
            }
            if changes.is_none()
                && last_changes.elapsed() >= Duration::from_secs(1)
                && !s.stop.load(Acquire)
            {
                let path = cursor
                    .as_ref()
                    .map(|c| format!("changes?after={c}"))
                    .unwrap_or_else(|| "changes".into());
                changes = Some(remote(&runtime, &client, &s, path, None));
            }
            if catalog.as_ref().is_some_and(|t| t.is_finished()) {
                let task = catalog.take().expect("finished catalog flight");
                match runtime.block_on(task) {
                    Ok(Ok(value)) => {
                        match serde_json::from_value::<crate::config::Catalog>(value) {
                            Ok(fetched) => match fetched.validate() {
                                Ok(()) => {
                                    let changed = s.last_catalog.read().ok().is_none_or(|old| {
                                        old.as_ref()
                                            .is_none_or(|old| old.version != fetched.version)
                                    });
                                    if changed && fetched.control.is_some() {
                                        s.cache_epoch.fetch_add(1, AcqRel);
                                        for (i, cache) in s.cache.iter().enumerate() {
                                            if let Ok(mut cache) = cache.lock() {
                                                cache.clear();
                                                s.cache_bytes[i].store(0, Relaxed);
                                            }
                                        }
                                    }
                                    if let Ok(mut status) = s.control_status.lock() {
                                        let revision =
                                            fetched.control.as_ref().map_or(0, |c| c.revision);
                                        if revision < status.desired_revision {
                                            status.state = "rejected".into();
                                            status.error_code = Some("INVALID_CATALOG".into());
                                            catalog_retry_at =
                                                Instant::now() + Duration::from_secs(5);
                                            return Ok(false);
                                        }
                                        if revision > 0
                                            && fetched.control.as_ref().is_some_and(|c| {
                                                c.node_id != s.config.node_id
                                                    || c.environment != s.config.environment
                                                    || c.node_group != s.config.node_group
                                            })
                                        {
                                            return Ok(false);
                                        }
                                        status.desired_version = Some(fetched.version.clone());
                                        status.desired_revision = revision;
                                        status.last_sync_ms = millis();
                                        if status.applied_version.as_deref()
                                            != Some(&fetched.version)
                                        {
                                            status.state = "pending".into();
                                        }
                                    }
                                    let fetched = Arc::new(fetched);
                                    if let Ok(mut guard) = s.last_catalog.write() {
                                        *guard = Some(fetched.clone());
                                    }
                                    catalog_dirty = false;
                                    if let Ok(slot) = s.catalog_applier.lock()
                                        && let Some(apply) = slot.as_ref()
                                    {
                                        apply(&fetched);
                                    }
                                }
                                Err(error) => {
                                    if let Ok(mut status) = s.control_status.lock()
                                        && status.desired_revision > 0
                                    {
                                        status.state = "rejected".into();
                                        status.error_code = Some("INVALID_CATALOG".into());
                                    }
                                    tracing::warn!("portal catalog rejected: {error}");
                                    catalog_retry_at = Instant::now() + Duration::from_secs(5);
                                }
                            },
                            Err(error) => {
                                if let Ok(mut status) = s.control_status.lock()
                                    && status.desired_revision > 0
                                {
                                    status.state = "rejected".into();
                                    status.error_code = Some("INVALID_CATALOG".into());
                                }
                                tracing::warn!("portal catalog unparsable: {error}");
                                catalog_retry_at = Instant::now() + Duration::from_secs(5);
                            }
                        }
                    }
                    _ => {
                        tracing::warn!("portal catalog fetch failed; keeping previous catalog");
                        catalog_retry_at = Instant::now() + Duration::from_secs(5);
                    }
                }
            }
            if catalog.is_none()
                && catalog_dirty
                && catalog_retry_at <= Instant::now()
                && !s.stop.load(Acquire)
            {
                catalog = Some(remote(
                    &runtime,
                    &client,
                    &s,
                    format!(
                        "catalog?node_id={}&environment={}&node_group={}",
                        s.config.node_id, s.config.environment, s.config.node_group
                    ),
                    None,
                ));
            }
            // Retire only proven free credit. Expiry itself NEVER refunds unresolved credit.
            if draining || last_retire.elapsed() >= Duration::from_millis(100) {
                let grants = s
                    .grants
                    .lock()
                    .map_err(|_| unavailable())?
                    .values()
                    .flatten()
                    .cloned()
                    .collect::<Vec<_>>();
                for g in grants {
                    if (draining
                        || g.retire.load(Acquire)
                        || (g.idle_until.is_some_and(|end| end <= Instant::now())
                            && !g.claimed.load(Acquire))
                        || g.wire.expires_at_ms <= millis())
                        && s.pending.load(Acquire) & PENDING_MASK < s.config.max_pending
                    {
                        let c = g.credit.lock().map_err(|_| unavailable())?;
                        if g.active.load(Acquire) > 0 || g.returning.swap(true, AcqRel) {
                            continue;
                        }
                        // Only after all slots are consumed and ACKed. The Portal
                        // keeps unresolved reservations and releases the rest atomically.
                        if g.wire.pool_finalize && g.wire.pool_size == Some(c.uses) {
                            continue;
                        }
                        if c.money == 0 && c.tokens == 0 {
                            continue;
                        }
                        let id = uuid()?;
                        let delivery = Delivery {
                            id: id.clone(),
                            path: "returns".into(),
                            body: serde_json::json!({"node_id":s.config.node_id,"boot":s.boot,"grant_id":g.wire.grant_id,"return_id":id,"money_peta":c.money.to_string(),"tokens":c.tokens.to_string()}),
                        };
                        drop(c);
                        journal.append(
                            &WalRecord::Pending {
                                delivery: delivery.clone(),
                            },
                            s.config.max_journal_bytes,
                        )?;
                        journal.file.sync_all()?;
                        s.pending.fetch_add(1, AcqRel);
                        pending.push_back(Completion {
                            delivery,
                            refund: None,
                            intent: false,
                            persisted: None,
                        });
                    }
                }
                {
                    let mut grants = s.grants.lock().map_err(|_| unavailable())?;
                    for list in grants.values_mut() {
                        list.retain(|g| {
                            let keep = !g.returning.load(Acquire) || g.active.load(Acquire) > 0;
                            if !keep {
                                s.grant_slots.fetch_sub(1, Release);
                                s.grant_bytes.fetch_sub(g.weight, Release);
                            }
                            keep
                        });
                    }
                    grants.retain(|_, list| !list.is_empty());
                }
                last_retire = Instant::now();
            }
            if pending.is_empty() && intents.is_empty() && journal.size > 0 {
                journal.compact()?;
            } else if journal.size > s.config.max_journal_bytes / 2 {
                journal.rewrite(&s.config, &pending, &intents)?;
            }
            Ok(delivered)
        })();
        if let Err(error) = &result {
            tracing::error!(%error, "portal settlement writer failed");
            s.healthy.store(false, Release);
            break;
        }
        if draining {
            let start = stop_since.get_or_insert_with(Instant::now);
            if s.pending.load(Acquire) & PENDING_MASK == 0 && s.grant_slots.load(Acquire) == 0 {
                break;
            }
            if start.elapsed() > Duration::from_secs(30) {
                s.healthy.store(false, Release);
                break;
            }
        }
        if matches!(result, Ok(true)) && !pending.is_empty() {
            continue;
        }
        std::thread::park_timeout(Duration::from_millis(if pending.is_empty() {
            s.config.flush_interval_ms
        } else {
            25
        }));
    }
}
