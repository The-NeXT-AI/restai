//! Shared bounded JS executors, deliberately separate from network workers.
use crate::{Error, Result};
use futures_util::{FutureExt, future::BoxFuture};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicUsize, Ordering},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};
type Job = BoxFuture<'static, ()>;
struct Cleanup {
    value: Box<dyn Send>,
    done: Option<oneshot::Sender<()>>,
}
impl Cleanup {
    fn run(self) {
        drop(self.value);
        if let Some(done) = self.done {
            let _ = done.send(());
        }
    }
}
// Reserve one control slot BEFORE allocating a VM. Active sessions plus pending
// cleanup are bounded; disposal never competes for normal job queue capacity.
pub(super) struct CleanupPermit(mpsc::OwnedPermit<Cleanup>);
impl CleanupPermit {
    pub(super) fn dispose(self, value: impl Send + 'static, done: Option<oneshot::Sender<()>>) {
        self.0.send(Cleanup {
            value: Box::new(value),
            done,
        });
    }
}
pub(super) struct Executor {
    queues: Vec<mpsc::Sender<Job>>,
    cleanup: Vec<mpsc::Sender<Cleanup>>,
    next: AtomicUsize,
}
impl Executor {
    pub(super) fn shared() -> Result<Arc<Self>> {
        static SHARED: Mutex<Weak<Executor>> = Mutex::new(Weak::new());
        let mut weak = SHARED.lock().map_err(|e| Error::Plugin(e.to_string()))?;
        if let Some(pool) = weak.upgrade() {
            return Ok(pool);
        }
        let n = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(4);
        let pool = Self::new(n, 128, 128, 256)?;
        *weak = Arc::downgrade(&pool);
        Ok(pool)
    }
    fn new(n: usize, queued: usize, active: usize, cleanup_capacity: usize) -> Result<Arc<Self>> {
        let mut queues = Vec::new();
        let mut cleanup = Vec::new();
        for i in 0..n {
            let (tx, mut rx) = mpsc::channel::<Job>(queued);
            let (cleanup_tx, mut cleanup_rx) = mpsc::channel::<Cleanup>(cleanup_capacity);
            queues.push(tx);
            cleanup.push(cleanup_tx);
            std::thread::Builder::new()
                .name(format!("restai-js-{i}"))
                .spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return;
                    };
                    runtime.block_on(async move {
                    let mut jobs = JoinSet::new();
                    loop {
                        tokio::select! {
                            biased;
                            Some(cleanup) = cleanup_rx.recv() => {
                                // Like JoinSet jobs, a panicking destructor must
                                // not unwind the entire executor/control loop.
                                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cleanup.run())).is_err() {
                                    tracing::warn!("JS cleanup panicked");
                                }
                            },
                            Some(_) = jobs.join_next(), if !jobs.is_empty() => {},
                            Some(mut job) = rx.recv(), if jobs.len() < active => {
                                // Most CPU hooks finish in their first poll. Stay
                                // on the isolated JS worker, but don't allocate a
                                // Tokio task just to send a synchronous result.
                                // A Pending future is owned until JoinSet repolls
                                // it with its task waker; no wakeup can be lost.
                                let pending = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                                    if job.as_mut().now_or_never().is_some() { None } else { Some(job) }
                                }));
                                match pending {
                                    Ok(Some(job)) => { jobs.spawn(job); },
                                    Ok(None) => {},
                                    Err(_) => tracing::warn!("JS job panicked"),
                                }
                            },
                            else => break,
                        }
                    }
                    jobs.abort_all();
                    while jobs.join_next().await.is_some() {}
                });
                })?;
        }
        Ok(Arc::new(Self {
            queues,
            cleanup,
            next: AtomicUsize::new(0),
        }))
    }
    pub(super) fn worker(&self) -> usize {
        self.next.fetch_add(1, Ordering::Relaxed) % self.queues.len()
    }
    pub(super) fn reserve_cleanup(&self, worker: usize) -> Result<CleanupPermit> {
        self.cleanup[worker]
            .clone()
            .try_reserve_owned()
            .map(CleanupPermit)
            .map_err(|_| Error::Busy)
    }
    pub(super) fn submit(&self, worker: usize, job: Job) -> Result<()> {
        self.queues[worker].try_send(job).map_err(|_| Error::Busy)
    }
    #[cfg(test)]
    pub(super) fn for_test() -> Arc<Self> {
        Self::new(1, 1, 1, 2).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct PanickingDrop;
    impl Drop for PanickingDrop {
        fn drop(&mut self) {
            panic!("test cleanup failure");
        }
    }
    #[tokio::test]
    async fn panicking_cleanup_does_not_stop_executor() {
        let executor = Executor::for_test();
        let (done, cleaned) = oneshot::channel();
        executor
            .reserve_cleanup(0)
            .unwrap()
            .dispose(PanickingDrop, Some(done));
        assert!(
            tokio::time::timeout(Duration::from_secs(2), cleaned)
                .await
                .unwrap()
                .is_err()
        );
        let (tx, rx) = oneshot::channel();
        executor
            .submit(
                0,
                Box::pin(async move {
                    let _ = tx.send(());
                }),
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .unwrap()
            .unwrap();
    }
}

#[cfg(test)]
mod ready_tests {
    use super::*;
    use std::time::Duration;
    #[tokio::test]
    async fn first_poll_panics_and_pending_wakeups_do_not_stop_the_worker() {
        let executor = Executor::for_test();
        let (started, was_started) = oneshot::channel();
        executor
            .submit(
                0,
                Box::pin(async move {
                    let _ = started.send(());
                    panic!("first poll");
                }),
            )
            .unwrap();
        was_started.await.unwrap();
        let (started, was_started) = oneshot::channel();
        let (resume, resumed) = oneshot::channel();
        let (done, completed) = oneshot::channel();
        executor
            .submit(
                0,
                Box::pin(async move {
                    let _ = started.send(());
                    resumed.await.unwrap();
                    // Register/wake again after the initial borrowed poll.
                    tokio::task::yield_now().await;
                    let _ = done.send(());
                }),
            )
            .unwrap();
        was_started.await.unwrap();
        resume.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), completed)
            .await
            .unwrap()
            .unwrap();
    }
}
