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
            match serde_json::from_str::<WalRecord>(&line)
                .map_err(|_| Error::Config("corrupt portal WAL".into()))?
            {
                WalRecord::Intent { delivery } | WalRecord::Pending { delivery } => {
                    if !matches!(delivery.path.as_str(), "settle" | "returns")
                        || delivery.body["node_id"].as_str() != Some(config.node_id.as_str())
                    {
                        return Err(Error::Config(
                            "portal WAL producer/endpoint mismatch".into(),
                        ));
                    }
                    if pending
                        .insert(delivery.id.clone(), delivery.clone())
                        .is_none()
                    {
                        order.push(delivery.id);
                    }
                }
                WalRecord::Ack { id } => {
                    pending.remove(&id);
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
struct InFlight {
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
    let mut settlement: Option<InFlight> = None;
    let mut changes = None::<tokio::task::JoinHandle<Result<serde_json::Value>>>;
    let mut intents = HashMap::<String, Delivery>::new();
    let mut stop_since = None;
    let mut last_retire = Instant::now();
    let mut cursor: Option<String> = None;
    let mut last_changes = Instant::now() - Duration::from_secs(2);
    loop {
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
            if settlement.as_ref().is_some_and(|f| f.task.is_finished()) {
                let flight = settlement.take().ok_or_else(unavailable)?;
                let response = runtime.block_on(flight.task).map_err(|_| unavailable())?;
                if matches!(&response,Err(Error::Policy{status,..}) if status.is_client_error()) {
                    return Err(unavailable());
                }
                if response.is_err() {
                    failures = (failures + 1).min(6);
                    retry_at = Instant::now() + Duration::from_millis(25 * (1u64 << failures));
                }
                if let Ok(response) = response {
                    failures = 0;
                    retry_at = Instant::now();
                    if flight.path == "settle"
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
            if settlement.is_none()
                && Instant::now() >= retry_at
                && let Some(first) = pending.front()
            {
                let first_delivery = first.delivery.clone();
                let mut count = 1;
                let mut body = first_delivery.body.clone();
                if first_delivery.path == "settle" {
                    let mut batch: Batch =
                        serde_json::from_value(body).map_err(|_| unavailable())?;
                    for p in pending
                        .iter()
                        .skip(1)
                        .filter(|p| {
                            p.delivery.path == "settle"
                                && p.delivery.body["grant_id"] == first_delivery.body["grant_id"]
                                && p.delivery.body["boot"] == first_delivery.body["boot"]
                        })
                        .take(s.config.batch_records - 1)
                    {
                        let more: Batch = serde_json::from_value(p.delivery.body.clone())
                            .map_err(|_| unavailable())?;
                        batch.records.extend(more.records);
                        count += 1;
                    }
                    body = serde_json::to_value(batch).map_err(|_| unavailable())?;
                }
                let ids: HashSet<String> = if first_delivery.path == "settle" {
                    pending
                        .iter()
                        .filter(|p| {
                            p.delivery.path == "settle"
                                && p.delivery.body["grant_id"] == first_delivery.body["grant_id"]
                                && p.delivery.body["boot"] == first_delivery.body["boot"]
                        })
                        .take(count)
                        .map(|p| p.delivery.id.clone())
                        .collect()
                } else {
                    [first_delivery.id.clone()].into_iter().collect()
                };
                let task = remote(
                    &runtime,
                    &client,
                    &s,
                    first_delivery.path.clone(),
                    Some(body),
                );
                settlement = Some(InFlight {
                    path: first_delivery.path,
                    ids,
                    count,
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
            // Retire only proven free credit. Expiry itself NEVER refunds unresolved credit.
            if s.stop.load(Acquire) || last_retire.elapsed() >= Duration::from_millis(100) {
                let grants = s
                    .grants
                    .lock()
                    .map_err(|_| unavailable())?
                    .values()
                    .flatten()
                    .cloned()
                    .collect::<Vec<_>>();
                for g in grants {
                    if (s.stop.load(Acquire)
                        || g.retire.load(Acquire)
                        || g.wire.expires_at_ms <= millis())
                        && s.pending.load(Acquire) & PENDING_MASK < s.config.max_pending
                    {
                        let c = g.credit.lock().map_err(|_| unavailable())?;
                        if g.active.load(Acquire) > 0 || g.returning.swap(true, AcqRel) {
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
        if s.stop.load(Acquire) {
            let start = stop_since.get_or_insert_with(Instant::now);
            if s.pending.load(Acquire) & PENDING_MASK == 0 {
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
