//! Shared binding resolver. Only cold requests touch its bounded per-key coordination.
use super::{
    BindingConfig,
    binding_cache::{BindingCache, BindingHandle, BindingKey},
    binding_store::{Op, Record, Reply, Store},
};
use crate::{Error, Result};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

pub(super) struct Flight {
    pub gate: Arc<AsyncMutex<()>>,
    waiters: std::sync::atomic::AtomicUsize,
}
pub(super) struct FlightPermit {
    flight: Arc<Flight>,
    pub _gate: tokio::sync::OwnedMutexGuard<()>,
}
impl Drop for FlightPermit {
    fn drop(&mut self) {
        self.flight
            .waiters
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}
pub(super) struct Bindings {
    pub cache: BindingCache,
    pub store: Arc<Store>,
    pub config: BindingConfig,
    flights: Vec<Mutex<HashMap<BindingKey, Weak<Flight>>>>,
    loads: Arc<Semaphore>,
    pub active_epoch: std::sync::atomic::AtomicU64,
}
type BindingBankEntry = (Weak<Bindings>, Option<Arc<Bindings>>);
#[derive(Default)]
pub(super) struct BindingBank {
    state: Mutex<Option<BindingBankEntry>>,
}
impl BindingBank {
    pub fn commit(&self, state: &Arc<Bindings>, epoch: u64) {
        let mut generation = state
            .store
            .generation
            .lock()
            .expect("binding generation poisoned");
        *generation = epoch;
        state
            .active_epoch
            .store(epoch, std::sync::atomic::Ordering::Release);
        if let Ok(mut bank) = self.state.lock()
            && let Some((_, published)) = &mut *bank
        {
            *published = Some(state.clone());
        }
    }
    pub fn prepare(&self, c: &BindingConfig) -> Result<Arc<Bindings>> {
        let mut bank = self
            .state
            .lock()
            .map_err(|_| Error::Config("binding state poisoned".into()))?;
        if let Some(existing) = bank.as_ref().and_then(|b| b.0.upgrade()) {
            if existing.config != *c {
                return Err(Error::Config(
                    "binding cache/store limit changes require a new instance".into(),
                ));
            }
            return Ok(existing.clone());
        }
        let state = Arc::new(Bindings {
            cache: BindingCache::new(c.capacity)?,
            store: Store::open(c)?,
            config: c.clone(),
            flights: (0..64).map(|_| Mutex::new(HashMap::new())).collect(),
            loads: Arc::new(Semaphore::new(c.max_inflight_loads)),
            active_epoch: std::sync::atomic::AtomicU64::new(0),
        });
        *bank = Some((Arc::downgrade(&state), None));
        Ok(state)
    }
}
fn busy(reason: &'static str) -> Error {
    Error::Policy {
        status: http::StatusCode::SERVICE_UNAVAILABLE,
        reason,
        retry_after: Some(1),
    }
}
impl Bindings {
    pub fn touch(&self, key: BindingKey) -> Result<Option<BindingHandle>> {
        self.cache.lookup_and_touch(key)
    }
    pub fn publish(&self, key: BindingKey, h: BindingHandle) -> Result<()> {
        self.cache.publish_and_touch(key, h)
    }
    pub async fn flight(
        &self,
        key: BindingKey,
    ) -> Result<(FlightPermit, tokio::sync::OwnedSemaphorePermit)> {
        let load = self
            .loads
            .clone()
            .try_acquire_owned()
            .map_err(|_| busy("binding_load_capacity"))?;
        let index = (key.credential ^ key.scope ^ key.tenant) as usize % self.flights.len();
        let f = {
            let mut map = self.flights[index]
                .lock()
                .map_err(|_| busy("binding_flight_poisoned"))?;
            map.retain(|_, f| f.strong_count() > 0);
            let f = map.get(&key).and_then(Weak::upgrade).unwrap_or_else(|| {
                let f = Arc::new(Flight {
                    gate: Arc::new(AsyncMutex::new(())),
                    waiters: std::sync::atomic::AtomicUsize::new(0),
                });
                map.insert(key, Arc::downgrade(&f));
                f
            });
            if f.waiters.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                >= self.config.max_waiters_per_key
            {
                f.waiters.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                return Err(busy("binding_waiter_capacity"));
            }
            f
        };
        // Waiter registration is cancellation-safe even while waiting for its gate.
        struct Registration(Option<Arc<Flight>>);
        impl Drop for Registration {
            fn drop(&mut self) {
                if let Some(f) = &self.0 {
                    f.waiters.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        let mut registration = Registration(Some(f.clone()));
        let gate = tokio::time::timeout(
            Duration::from_millis(self.config.store_timeout_ms),
            f.gate.clone().lock_owned(),
        )
        .await
        .map_err(|_| busy("binding_flight_timeout"))?;
        registration.0.take();
        Ok((
            FlightPermit {
                flight: f,
                _gate: gate,
            },
            load,
        ))
    }
    pub async fn read(&self, key: BindingKey) -> Result<Option<Record>> {
        match self.store.call(Op::Get(key)).await? {
            Reply::Record(r) => Ok(r),
            _ => Err(busy("binding_store_reply")),
        }
    }
    pub async fn write(
        &self,
        key: BindingKey,
        expected: Option<u64>,
        epoch: u64,
        record: Record,
    ) -> Result<Record> {
        match self
            .store
            .call(Op::Put {
                key,
                expected,
                epoch,
                record,
            })
            .await?
        {
            Reply::Record(Some(r)) => Ok(r),
            _ => Err(busy("binding_store_reply")),
        }
    }
}
