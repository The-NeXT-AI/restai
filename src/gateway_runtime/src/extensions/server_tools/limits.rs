//! Shared across workers and generations; never reset quotas by reloading a profile.
use super::ServerToolsConfig;
use crate::{Error, Result};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
#[derive(Default)]
pub(crate) struct StateBank(Mutex<Option<Arc<Shared>>>);
pub(crate) struct Shared {
    limits: (usize, usize, usize),
    runs: Arc<Semaphore>,
    calls: Arc<Semaphore>,
    servers: Mutex<HashMap<String, (usize, Arc<Semaphore>)>>,
    bytes: AtomicUsize,
    catalogues: Mutex<HashMap<String, Weak<tokio::sync::OnceCell<Directory>>>>,
}
impl StateBank {
    pub(crate) fn prepare(&self, c: &ServerToolsConfig) -> Result<Arc<Shared>> {
        let mut slot = self
            .0
            .lock()
            .map_err(|_| Error::Config("MCP state poisoned".into()))?;
        let limits = (
            c.max_inflight_runs,
            c.max_inflight_calls,
            c.max_buffered_bytes,
        );
        if let Some(s) = &*slot {
            if s.limits != limits {
                return Err(Error::Config(
                    "server_tools instance limits require restart".into(),
                ));
            }
            return Ok(s.clone());
        }
        let state = Arc::new(Shared {
            limits,
            runs: Arc::new(Semaphore::new(limits.0)),
            calls: Arc::new(Semaphore::new(limits.1)),
            servers: Mutex::new(HashMap::new()),
            bytes: AtomicUsize::new(0),
            catalogues: Mutex::new(HashMap::new()),
        });
        *slot = Some(state.clone());
        Ok(state)
    }
}
impl Shared {
    pub(super) fn directory(&self, key: String) -> Result<Arc<tokio::sync::OnceCell<Directory>>> {
        let mut cache = self
            .catalogues
            .lock()
            .map_err(|_| Error::Config("MCP catalogue cache poisoned".into()))?;
        if let Some(c) = cache.get(&key).and_then(Weak::upgrade) {
            return Ok(c);
        }
        cache.retain(|_, c| c.strong_count() > 0);
        if cache.len() >= 1024 {
            return Err(Error::Config(
                "MCP catalogue generation capacity exhausted".into(),
            ));
        }
        let cell = Arc::new(tokio::sync::OnceCell::new());
        cache.insert(key, Arc::downgrade(&cell));
        Ok(cell)
    }
    pub(crate) fn metrics(&self) -> String {
        format!(
            "restai_mcp_inflight_runs {}\nrestai_mcp_inflight_exchanges {}\nrestai_mcp_reserved_bytes {}\n",
            self.limits.0 - self.runs.available_permits(),
            self.limits.1 - self.calls.available_permits(),
            self.bytes.load(Ordering::Acquire)
        )
    }
    pub(crate) fn run(&self) -> Result<OwnedSemaphorePermit> {
        self.runs
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)
    }
    pub(super) fn call(&self) -> Result<OwnedSemaphorePermit> {
        self.calls
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)
    }
    pub(super) fn server(&self, id: &str, n: usize) -> Result<Arc<Semaphore>> {
        let mut map = self
            .servers
            .lock()
            .map_err(|_| Error::Config("MCP server state poisoned".into()))?;
        if let Some((old, s)) = map.get(id) {
            if *old != n {
                return Err(Error::Config(
                    "MCP server concurrency changes require restart".into(),
                ));
            }
            return Ok(s.clone());
        }
        if map.len() >= 1024 {
            return Err(Error::Config("MCP server state capacity exhausted".into()));
        }
        let s = Arc::new(Semaphore::new(n));
        map.insert(id.into(), (n, s.clone()));
        Ok(s)
    }
    pub(crate) fn lease(self: &Arc<Self>) -> ByteLease {
        ByteLease {
            state: self.clone(),
            bytes: 0,
        }
    }
}
pub(crate) struct ByteLease {
    state: Arc<Shared>,
    bytes: usize,
}
impl ByteLease {
    pub(crate) fn resize(&mut self, n: usize) -> Result<()> {
        if n > self.bytes {
            let extra = n - self.bytes;
            self.state
                .bytes
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                    v.checked_add(extra).filter(|v| *v <= self.state.limits.2)
                })
                .map_err(|_| Error::Busy)?;
        } else {
            self.state.bytes.fetch_sub(self.bytes - n, Ordering::AcqRel);
        }
        self.bytes = n;
        Ok(())
    }
}
impl Drop for ByteLease {
    fn drop(&mut self) {
        self.state.bytes.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}
pub(super) struct Directory {
    pub version: String,
    pub entries: Vec<serde_json::Value>,
    pub _budget: ByteLease,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reload_keeps_capacity_and_does_not_mint_permits() {
        let bank = StateBank::default();
        let c = ServerToolsConfig {
            max_inflight_runs: 1,
            max_buffered_bytes: 1024,
            ..Default::default()
        };
        let a = bank.prepare(&c).unwrap();
        let b = bank.prepare(&c).unwrap();
        let p = a.run().unwrap();
        assert!(b.run().is_err());
        drop(p);
        assert!(b.run().is_ok());
        let mut l = a.lease();
        l.resize(1024).unwrap();
        assert!(b.lease().resize(1).is_err());
        drop(l);
        assert!(b.lease().resize(1024).is_ok());
    }
}
