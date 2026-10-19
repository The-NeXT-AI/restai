//! Bounded instance-owned work. This is accounting, not a forwarding queue.
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Kind {
    Request,
    Json,
    Drain,
    Reload,
}
#[derive(Default)]
pub(crate) struct Tasks {
    requests: AtomicUsize,
    json: AtomicUsize,
    drains: AtomicUsize,
    reloads: AtomicUsize,
    pub(crate) changed: Notify,
    pub(crate) stop: CancellationToken,
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TaskStatus {
    pub requests: usize,
    pub json_jobs: usize,
    pub upstream_drains: usize,
    pub reloads: usize,
}
impl TaskStatus {
    pub fn is_idle(&self) -> bool {
        self.requests == 0 && self.json_jobs == 0 && self.upstream_drains == 0 && self.reloads == 0
    }
}
impl Tasks {
    fn counter(&self, kind: Kind) -> &AtomicUsize {
        match kind {
            Kind::Request => &self.requests,
            Kind::Json => &self.json,
            Kind::Drain => &self.drains,
            Kind::Reload => &self.reloads,
        }
    }
    pub(crate) fn enter(self: &Arc<Self>, kind: Kind) -> Activity {
        self.counter(kind).fetch_add(1, Ordering::AcqRel);
        Activity {
            tasks: self.clone(),
            kind,
        }
    }
    pub(crate) fn status(&self) -> TaskStatus {
        TaskStatus {
            requests: self.requests.load(Ordering::Acquire),
            json_jobs: self.json.load(Ordering::Acquire),
            upstream_drains: self.drains.load(Ordering::Acquire),
            reloads: self.reloads.load(Ordering::Acquire),
        }
    }
}
pub(crate) struct Activity {
    tasks: Arc<Tasks>,
    kind: Kind,
}
impl Drop for Activity {
    fn drop(&mut self) {
        self.tasks.counter(self.kind).fetch_sub(1, Ordering::AcqRel);
        self.tasks.changed.notify_waiters();
    }
}
