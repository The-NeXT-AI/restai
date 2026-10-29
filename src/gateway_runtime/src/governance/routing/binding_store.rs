//! One bounded SQLite actor. Natural batches share FULL-durability commits.
use super::{
    BindingConfig,
    binding_cache::{BindingHandle, BindingKey},
};
use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
struct Ownership(PathBuf);
struct Stop(Arc<AtomicBool>);
impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Drop for Ownership {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Copy)]
pub(super) struct Record {
    pub handle: BindingHandle,
    pub deployment: [u8; 32],
    pub revision: [u8; 32],
}
pub(super) enum Op {
    Get(BindingKey),
    Put {
        key: BindingKey,
        expected: Option<u64>,
        epoch: u64,
        record: Record,
    },
    Scope {
        name: String,
        definition: [u8; 32],
    },
    Identity {
        fingerprint: [u8; 32],
    },
    Target {
        deployment: [u8; 32],
        revision: [u8; 32],
    },
}
pub(super) enum Reply {
    Record(Option<Record>),
    Id(u64),
}
enum Responder {
    Async(oneshot::Sender<Result<Reply>>),
    Sync(std::sync::mpsc::SyncSender<Result<Reply>>),
}
impl Responder {
    fn send(self, result: Result<Reply>) -> bool {
        match self {
            Self::Async(s) => s.send(result).is_ok(),
            Self::Sync(s) => s.send(result).is_ok(),
        }
    }
}
struct Command {
    op: Op,
    reply: Responder,
}
pub(super) struct Store {
    tx: Option<mpsc::Sender<Command>>,
    thread: Option<std::thread::JoinHandle<()>>,
    timeout: Duration,
    secret_hash_key: ring::hmac::Key,
    pub generation: Arc<std::sync::Mutex<u64>>,
}
fn unavailable(reason: &'static str) -> Error {
    Error::Policy {
        status: http::StatusCode::SERVICE_UNAVAILABLE,
        reason,
        retry_after: Some(1),
    }
}
fn db_error(_: rusqlite::Error) -> Error {
    unavailable("binding_store_error")
}
impl Store {
    pub fn open(c: &BindingConfig) -> Result<Arc<Self>> {
        if let Some(parent) = c.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let lock_path = c.path.with_extension("binding-lock");
        let mut lock_options = std::fs::OpenOptions::new();
        lock_options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            lock_options.mode(0o600);
        }
        let lock=lock_options.open(&lock_path).map_err(|_|Error::Config("binding database is already owned or has a stale .binding-lock; verify the previous instance exited before removing it".into()))?;
        let ownership = Ownership(lock_path);
        // Create with restrictive permissions before SQLite opens it.
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&c.path) {
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        let conn = Self::connection(&c.path)?;
        let salt: Option<Vec<u8>> = conn
            .query_row(
                "SELECT v FROM routing_meta WHERE k='secret-hash-key'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_error)?;
        let salt = if let Some(s) = salt {
            s
        } else {
            let mut salt = [0u8; 32];
            ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut salt)
                .map_err(|_| unavailable("binding_random_error"))?;
            conn.execute(
                "INSERT OR IGNORE INTO routing_meta(k,v) VALUES('secret-hash-key',?1)",
                [salt.as_slice()],
            )
            .map_err(db_error)?;
            conn.query_row(
                "SELECT v FROM routing_meta WHERE k='secret-hash-key'",
                [],
                |r| r.get(0),
            )
            .map_err(db_error)?
        };
        let secret_hash_key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &salt);
        let (tx, mut rx) = mpsc::channel::<Command>(c.queue_capacity);
        let batch_size = c.batch_size;
        let stop = Arc::new(AtomicBool::new(false));
        let checkpoint_stop = stop.clone();
        let checkpoint_path = c.path.clone();
        let maintenance = std::thread::Builder::new()
            .name("restai-binding-checkpoint".into())
            .spawn(move || {
                let Ok(connection) = Connection::open(checkpoint_path) else {
                    return;
                };
                let _ = connection.busy_timeout(Duration::from_millis(20));
                while !checkpoint_stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    if !checkpoint_stop.load(Ordering::Relaxed) {
                        let _ = connection.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
                    }
                }
            })?;

        let stop_guard = Stop(stop.clone());
        let generation = Arc::new(std::sync::Mutex::new(0));
        let actor_generation = generation.clone();
        let thread = std::thread::Builder::new()
            .name("restai-bindings".into())
            .spawn(move || {
                let _stop_guard = stop_guard;
                let _ownership = ownership;
                let _lock = lock;
                let mut conn = conn;
                let mut batch = Vec::with_capacity(batch_size);
                let mut results = Vec::with_capacity(batch_size);
                while let Some(first) = rx.blocking_recv() {
                    batch.push(first);
                    while batch.len() < batch_size {
                        match rx.try_recv() {
                            Ok(c) => batch.push(c),
                            Err(_) => break,
                        }
                    }
                    let generation = match actor_generation.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    results.clear();
                    let tx = match conn.transaction() {
                        Ok(t) => t,
                        Err(_) => {
                            for c in batch.drain(..) {
                                let _ = c.reply.send(Err(unavailable("binding_store_error")));
                            }
                            continue;
                        }
                    };
                    let mut failed = false;
                    for c in &batch {
                        let result = execute(&tx, &c.op, *generation);
                        failed |= result.is_err();
                        results.push(result);
                    }
                    let committed = !failed && tx.commit().is_ok();
                    drop(generation);
                    for (c, result) in batch.drain(..).zip(results.drain(..)) {
                        let _ = c.reply.send(if committed {
                            result
                        } else {
                            Err(unavailable("binding_store_error"))
                        });
                    }
                    // Maintenance is outside the acknowledged transaction. A separate
                    // connection performs PASSIVE checkpoints; it cannot block the actor.
                }
                stop.store(true, Ordering::Relaxed);
                let _ = maintenance.join();
            })?;
        Ok(Arc::new(Self {
            tx: Some(tx),
            thread: Some(thread),
            timeout: Duration::from_millis(c.store_timeout_ms),
            secret_hash_key,
            generation,
        }))
    }
    fn connection(path: &Path) -> Result<Connection> {
        let c = Connection::open(path).map_err(db_error)?;
        c.busy_timeout(Duration::from_millis(1000))
            .map_err(db_error)?;
        c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA wal_autocheckpoint=0;
          CREATE TABLE IF NOT EXISTS routing_meta(k TEXT PRIMARY KEY,v TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS routing_scopes(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, definition BLOB NOT NULL);
          CREATE TABLE IF NOT EXISTS routing_identities(id INTEGER PRIMARY KEY, fingerprint BLOB NOT NULL UNIQUE);
          CREATE TABLE IF NOT EXISTS routing_targets(id INTEGER PRIMARY KEY, deployment BLOB NOT NULL, revision BLOB NOT NULL, UNIQUE(deployment,revision));
          CREATE TABLE IF NOT EXISTS routing_bindings(tenant BLOB NOT NULL, credential BLOB NOT NULL, scope INTEGER NOT NULL, target INTEGER NOT NULL, version INTEGER NOT NULL, changed_at INTEGER NOT NULL DEFAULT(unixepoch()), PRIMARY KEY(tenant,credential,scope)) WITHOUT ROWID;") .map_err(db_error)?;
        Ok(c)
    }
    pub(super) fn fingerprint_secret(&self, value: &str) -> [u8; 32] {
        ring::hmac::sign(&self.secret_hash_key, value.as_bytes())
            .as_ref()
            .try_into()
            .expect("HMAC")
    }
    pub(super) fn byok_identity(&self, principal: (u64, u64), key: &str) -> (u64, u64) {
        let mut h = ring::hmac::Context::with_key(&self.secret_hash_key);
        h.update(b"restai-byok-binding-v1");
        h.update(&principal.0.to_le_bytes());
        h.update(&principal.1.to_le_bytes());
        h.update(key.as_bytes());
        let digest = h.sign();
        let bytes = digest.as_ref();
        (
            u64::from_le_bytes(bytes[..8].try_into().expect("digest")),
            u64::from_le_bytes(bytes[8..16].try_into().expect("digest")),
        )
    }
    pub(super) async fn call(&self, op: Op) -> Result<Reply> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .as_ref()
            .expect("live store")
            .try_send(Command {
                op,
                reply: Responder::Async(reply),
            })
            .map_err(|_| unavailable("binding_store_queue_full"))?;
        tokio::time::timeout(self.timeout, rx)
            .await
            .map_err(|_| unavailable("binding_store_timeout"))?
            .map_err(|_| unavailable("binding_store_closed"))?
    }
    /// Prepare-time commands run outside network workers, but never hold an LRU lock.
    pub(super) fn prepare_call(&self, op: Op) -> Result<u64> {
        let (reply, rx) = std::sync::mpsc::sync_channel(1);
        self.tx
            .as_ref()
            .expect("live store")
            .try_send(Command {
                op,
                reply: Responder::Sync(reply),
            })
            .map_err(|_| unavailable("binding_store_queue_full"))?;
        let received = rx
            .recv_timeout(self.timeout)
            .map_err(|_| unavailable("binding_store_timeout"))??;
        match received {
            Reply::Id(id) => Ok(id),
            _ => Err(unavailable("binding_store_reply")),
        }
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
fn get(c: &Connection, key: BindingKey) -> Result<Option<Record>> {
    c.prepare_cached("SELECT b.target,b.version,t.deployment,t.revision FROM routing_bindings b JOIN routing_targets t ON t.id=b.target WHERE b.tenant=?1 AND b.credential=?2 AND b.scope=?3")
        .map_err(db_error)?.query_row(params![key.tenant.to_le_bytes().as_slice(), key.credential.to_le_bytes().as_slice(), key.scope as i64], |row| {
            let deployment: Vec<u8> = row.get(2)?; let revision: Vec<u8> = row.get(3)?;
            let deployment: [u8;32] = deployment.try_into().map_err(|_| rusqlite::Error::InvalidQuery)?;
            let revision: [u8;32] = revision.try_into().map_err(|_| rusqlite::Error::InvalidQuery)?;
            Ok(Record { handle: BindingHandle { target: positive(row.get::<_,i64>(0)?)?, version: positive(row.get::<_,i64>(1)?)? }, deployment, revision })
        }).optional().map_err(db_error)
}
fn execute(c: &Connection, op: &Op, current_epoch: u64) -> Result<Reply> {
    match op {
        Op::Get(key) => Ok(Reply::Record(get(c, *key)?)),
        Op::Scope { name, definition } => {
            c.execute(
                "INSERT OR IGNORE INTO routing_scopes(name,definition) VALUES(?1,?2)",
                params![name, definition.as_slice()],
            )
            .map_err(db_error)?;
            let (id, old): (i64, Vec<u8>) = c
                .query_row(
                    "SELECT id,definition FROM routing_scopes WHERE name=?1",
                    [name],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_error)?;
            if old.as_slice() != definition {
                return Err(Error::Config("same binding namespace/model has incompatible endpoint groups; use a distinct namespace".into()));
            }
            Ok(Reply::Id(id as u64))
        }
        Op::Identity { fingerprint } => {
            c.execute(
                "INSERT OR IGNORE INTO routing_identities(fingerprint) VALUES(?1)",
                [fingerprint.as_slice()],
            )
            .map_err(db_error)?;
            let id: i64 = c
                .query_row(
                    "SELECT id FROM routing_identities WHERE fingerprint=?1",
                    [fingerprint.as_slice()],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            Ok(Reply::Id(id as u64))
        }
        Op::Target {
            deployment,
            revision,
        } => {
            c.execute(
                "INSERT OR IGNORE INTO routing_targets(deployment,revision) VALUES(?1,?2)",
                params![deployment.as_slice(), revision.as_slice()],
            )
            .map_err(db_error)?;
            let id: i64 = c
                .query_row(
                    "SELECT id FROM routing_targets WHERE deployment=?1 AND revision=?2",
                    params![deployment.as_slice(), revision.as_slice()],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            Ok(Reply::Id(id as u64))
        }
        Op::Put {
            key,
            expected,
            epoch,
            record,
        } => {
            if *epoch != current_epoch {
                return Err(unavailable("stale_binding_generation"));
            }
            let tenant = key.tenant.to_le_bytes();
            let credential = key.credential.to_le_bytes();
            if let Some(version) = expected {
                c.execute("UPDATE routing_bindings SET target=?1,version=version+1,changed_at=unixepoch() WHERE tenant=?2 AND credential=?3 AND scope=?4 AND version=?5", params![record.handle.target as i64,tenant.as_slice(),credential.as_slice(),key.scope as i64,*version as i64]).map_err(db_error)?;
            } else {
                c.execute("INSERT OR IGNORE INTO routing_bindings(tenant,credential,scope,target,version) VALUES(?1,?2,?3,?4,1)", params![tenant.as_slice(),credential.as_slice(),key.scope as i64,record.handle.target as i64]).map_err(db_error)?;
            }
            Ok(Reply::Record(get(c, *key)?))
        }
    }
}

fn positive(value: i64) -> rusqlite::Result<u64> {
    if value > 0 {
        Ok(value as u64)
    } else {
        Err(rusqlite::Error::InvalidQuery)
    }
}
