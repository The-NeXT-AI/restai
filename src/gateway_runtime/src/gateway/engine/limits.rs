//! Instance-wide staged admission, shared across handles and reload generations.
use crate::{Error, Result, config::Config};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::Semaphore;

pub struct Resources {
    #[cfg(feature = "otel")]
    pub(crate) otel: crate::telemetry::otel::State,
    pub(crate) next_access_lane: AtomicUsize,
    pub(crate) routing: crate::routing::StateBank,
    pub(crate) tokenizers: crate::token_counting::StateBank,
    pub(crate) server_tools: crate::server_tools::limits::StateBank,
    pub(crate) telemetry: Arc<crate::telemetry::Metrics>,
    pub(crate) logging: crate::logging::StateBank,
    pub(crate) portal: Mutex<Option<Arc<crate::portal::Portal>>>,
    pub(crate) access: Mutex<Option<Arc<crate::access::SharedState>>>,
    pub(crate) inflight: Arc<Semaphore>,
    pub(crate) reading: Arc<Semaphore>,
    pub(crate) json_jobs: Arc<Semaphore>,
    pub(crate) drains: Arc<Semaphore>,
    pub(crate) inference_retry_waiters: Semaphore,
    pub(crate) bodies: Arc<BodyBudget>,
    pub(crate) tasks: Arc<crate::integrations::tasks::Tasks>,
    pub(super) live_webrtc_grants: super::live_webrtc::Grants,
    pub(super) federation: super::federation::Bank,
    pub(super) gemini_history: Arc<super::gemini_history::History>,
    routes: Mutex<HashMap<String, Weak<Scope>>>,
    readers: Mutex<HashMap<String, Weak<Scope>>>,
    upstreams: Mutex<HashMap<String, Weak<Scope>>>,
}
impl Resources {
    /// Upgraded sockets outlive the HTTP connection future. Give their owned
    /// request activities time to settle/drop before a standalone worker exits.
    pub async fn drain_request_tasks(&self) {
        loop {
            let changed = self.tasks.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.tasks.status().requests == 0 {
                return;
            }
            changed.await;
        }
    }
    pub fn stop_accounting(&self) {
        if let Ok(portal) = self.portal.lock()
            && let Some(portal) = portal.as_ref()
        {
            portal.stop();
        }
        if let Ok(access) = self.access.lock()
            && let Some(a) = access.as_ref()
        {
            a.stop_accounting();
        }
    }

    /// Portal instance, when a [portal] section is configured.
    pub fn portal(&self) -> Option<Arc<crate::portal::Portal>> {
        self.portal
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().cloned())
    }
    pub fn accounting_status(&self) -> Option<crate::access::AccountingStatus> {
        if let Some(portal) = self.portal.lock().ok()?.as_ref() {
            return Some(portal.status());
        }
        self.access.lock().ok()?.as_ref()?.accounting_status()
    }

    pub(crate) fn new(
        c: &Config,
        limits: &crate::InstanceLimits,
        tasks: Arc<crate::integrations::tasks::Tasks>,
    ) -> Arc<Self> {
        Arc::new(Self {
            #[cfg(feature = "otel")]
            otel: Default::default(),
            next_access_lane: AtomicUsize::new(0),
            routing: Default::default(),
            tokenizers: Default::default(),
            server_tools: Default::default(),
            telemetry: Default::default(),
            logging: Default::default(),
            portal: Mutex::new(None),
            access: Mutex::new(None),
            inflight: Arc::new(Semaphore::new(c.max_inflight)),
            inference_retry_waiters: Semaphore::new(32.min(c.max_inflight)),
            reading: Arc::new(Semaphore::new(c.max_reading)),
            json_jobs: Arc::new(Semaphore::new(limits.max_json_jobs)),
            drains: Arc::new(Semaphore::new(limits.max_upstream_drains)),
            tasks,
            live_webrtc_grants: Default::default(),
            federation: Default::default(),
            gemini_history: Default::default(),
            bodies: Arc::new(BodyBudget {
                used: AtomicUsize::new(0),
                max: c.max_buffered_body_bytes,
            }),
            routes: Mutex::new(HashMap::new()),
            readers: Mutex::new(HashMap::new()),
            upstreams: Mutex::new(HashMap::new()),
        })
    }
    pub(super) fn route(&self, key: &str) -> Arc<Scope> {
        Self::scope(&self.routes, key)
    }
    pub(super) fn reader(&self, key: &str) -> Arc<Scope> {
        Self::scope(&self.readers, key)
    }
    pub(super) fn upstream(&self, key: &str) -> Arc<Scope> {
        Self::scope(&self.upstreams, key)
    }
    fn scope(map: &Mutex<HashMap<String, Weak<Scope>>>, key: &str) -> Arc<Scope> {
        let mut map = map.lock().expect("admission scopes poisoned");
        if let Some(scope) = map.get(key).and_then(Weak::upgrade) {
            return scope;
        }
        // Repeated route/origin changes must not retain dead map entries forever.
        map.retain(|_, scope| scope.strong_count() != 0);
        let scope = Arc::new(Scope(AtomicUsize::new(0)));
        map.insert(key.into(), Arc::downgrade(&scope));
        scope
    }
}
pub(super) struct Scope(AtomicUsize);
pub(super) struct ScopePermit(Arc<Scope>);
impl Scope {
    pub fn acquire(self: &Arc<Self>, limit: usize) -> Result<ScopePermit> {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < limit).then_some(n + 1)
            })
            .map_err(|_| Error::Busy)?;
        Ok(ScopePermit(self.clone()))
    }
}
impl Drop for ScopePermit {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::AcqRel);
    }
}

// This is an encoded-body payload budget, NOT a total RSS/JSON DOM budget.
// Incremental reservations precede body copies; ownership follows buffered output.
pub(crate) struct BodyBudget {
    used: AtomicUsize,
    max: usize,
}
pub(super) struct BodyLease {
    budget: Arc<BodyBudget>,
    bytes: usize,
}
impl BodyBudget {
    pub(crate) fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }
    pub(super) fn lease(self: &Arc<Self>) -> BodyLease {
        BodyLease {
            budget: self.clone(),
            bytes: 0,
        }
    }
}
impl BodyLease {
    pub fn resize(&mut self, bytes: usize) -> Result<()> {
        if bytes > self.bytes {
            let extra = bytes - self.bytes;
            self.budget
                .used
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                    used.checked_add(extra)
                        .filter(|next| *next <= self.budget.max)
                })
                .map_err(|_| Error::Busy)?;
        } else {
            self.budget
                .used
                .fetch_sub(self.bytes - bytes, Ordering::AcqRel);
        }
        self.bytes = bytes;
        Ok(())
    }
}
impl Drop for BodyLease {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scopes_survive_generations_and_release_on_rejection() {
        let resources = Resources::new(
            &Config::default(),
            &crate::InstanceLimits::default(),
            Arc::new(crate::integrations::tasks::Tasks::default()),
        );
        let a = resources.route("/a");
        let permit = a.acquire(1).unwrap();
        assert!(resources.route("/a").acquire(1).is_err());
        assert!(resources.route("/b").acquire(1).is_ok());
        drop(permit);
        assert!(a.acquire(1).is_ok());
    }
    #[test]
    fn byte_budget_rejects_without_leaking_and_releases_on_drop() {
        let budget = Arc::new(BodyBudget {
            used: AtomicUsize::new(0),
            max: 10,
        });
        let mut a = budget.lease();
        let mut b = budget.lease();
        a.resize(6).unwrap();
        assert!(b.resize(5).is_err());
        assert_eq!(budget.used.load(Ordering::Acquire), 6);
        a.resize(3).unwrap();
        b.resize(7).unwrap();
        drop(a);
        drop(b);
        assert_eq!(budget.used.load(Ordering::Acquire), 0);
    }
}
