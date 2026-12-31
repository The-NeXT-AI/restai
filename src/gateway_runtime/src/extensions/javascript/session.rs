use super::engine::{Definition, EngineSession};
use super::executor::{CleanupPermit, Executor};
use crate::{Error, Result};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::future::Future;
use std::{
    ops::{Deref, DerefMut},
    sync::Arc,
    time::Duration,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

// Travel with the VM even through one-shot results. If a result is ready when
// its receiver is cancelled, dropping it on the caller still defers VM teardown.
pub(super) struct OwnedSession {
    inner: Option<EngineSession>,
    cleanup: Option<CleanupPermit>,
}
impl Deref for OwnedSession {
    type Target = EngineSession;
    fn deref(&self) -> &EngineSession {
        self.inner.as_ref().expect("live JS session")
    }
}
impl DerefMut for OwnedSession {
    fn deref_mut(&mut self) -> &mut EngineSession {
        self.inner.as_mut().expect("live JS session")
    }
}
impl OwnedSession {
    async fn call_cancellable<
        T: Serialize + Sync + Send + 'static,
        R: DeserializeOwned + Send + 'static,
    >(
        &mut self,
        group: &'static str,
        method: &'static str,
        input: &T,
        context: &(impl Serialize + Sync),
    ) -> Result<R> {
        let cancel = self.cancel.clone();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Plugin("JS execution cancelled".into())),
            result = self.call(group, method, input, context) => result,
        }
    }
    async fn close(mut self, timeout: Duration) -> Result<()> {
        if let Some(inner) = self.inner.take() {
            if let Some(cleanup) = self.cleanup.take() {
                let (tx, rx) = oneshot::channel();
                cleanup.dispose(inner, Some(tx));
                tokio::time::timeout(timeout, rx)
                    .await
                    .map_err(|_| Error::Timeout("JS executor cleanup"))?
                    .map_err(|_| Error::Plugin("JS executor stopped".into()))?;
            } else {
                drop(inner);
            }
        }
        Ok(())
    }
}
impl Drop for OwnedSession {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            inner.cancel.cancel();
            if let Some(cleanup) = self.cleanup.take() {
                cleanup.dispose(inner, None);
            }
        }
    }
}

pub(super) struct Session {
    pub(super) inner: Option<OwnedSession>,
    pool: Option<Arc<Executor>>,
    worker: usize,
    pub(super) cancel: CancellationToken,
    timeout: Duration,
}
impl Session {
    pub(super) async fn new(def: Definition) -> Result<Self> {
        let timeout = Duration::from_millis(def.config.timeout_ms);
        if def.config.execution == "inline" {
            let inner = EngineSession::new(def).await?;
            return Ok(Self {
                cancel: inner.cancel.clone(),
                inner: Some(OwnedSession {
                    inner: Some(inner),
                    cleanup: None,
                }),
                pool: None,
                worker: 0,
                timeout,
            });
        }
        let pool = def.executor.clone();
        let worker = pool.worker();
        let cleanup = pool.reserve_cleanup(worker)?;
        let (tx, rx) = oneshot::channel();
        pool.submit(
            worker,
            Box::pin(async move {
                if tx.is_closed() {
                    return;
                }
                let result = EngineSession::new(def).await.map(|inner| OwnedSession {
                    inner: Some(inner),
                    cleanup: Some(cleanup),
                });
                let _ = tx.send(result);
            }),
        )?;
        let inner = tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| Error::Timeout("JS executor initialization queue"))?
            .map_err(|_| Error::Plugin("JS executor stopped".into()))??;
        Ok(Self {
            cancel: inner.cancel.clone(),
            inner: Some(inner),
            pool: Some(pool),
            worker,
            timeout,
        })
    }
    /// Explicit completion waits for VM destruction; ordinary Drop remains
    /// cancellation-safe and never waits on a reactor thread.
    pub(super) async fn close(mut self) -> Result<()> {
        self.cancel.cancel();
        if let Some(inner) = self.inner.take() {
            inner.close(self.timeout).await?;
        }
        Ok(())
    }
    async fn dispatch<R, F, Fut>(&mut self, f: F) -> Result<R>
    where
        R: Send + 'static,
        F: FnOnce(OwnedSession) -> Fut + Send + 'static,
        Fut: Future<Output = (OwnedSession, Result<R>)> + Send + 'static,
    {
        let inner = self
            .inner
            .take()
            .ok_or_else(|| Error::Plugin("JS session unavailable".into()))?;
        let guard = self.cancel.clone().drop_guard();
        let (inner, result) = if let Some(pool) = &self.pool {
            let (tx, rx) = oneshot::channel();
            pool.submit(
                self.worker,
                Box::pin(async move {
                    let result = f(inner).await;
                    let _ = tx.send(result);
                }),
            )?;
            tokio::time::timeout(self.timeout, rx)
                .await
                .map_err(|_| Error::Timeout("JS executor queue/execution"))?
                .map_err(|_| Error::Plugin("JS executor stopped".into()))?
        } else {
            f(inner).await
        };
        self.inner = Some(inner);
        if result.is_ok() {
            guard.disarm();
        }
        result
    }
    pub(super) async fn exports(
        &mut self,
        config: super::ScriptConfig,
    ) -> Result<([bool; 8], bool, bool)> {
        self.dispatch(move |inner| async move {
            let result = inner.exports(&config).await;
            (inner, result)
        })
        .await
    }
    pub(super) async fn call_inline<
        T: Serialize + Sync + Send + 'static,
        R: DeserializeOwned + Send + 'static,
    >(
        &mut self,
        group: &'static str,
        method: &'static str,
        input: &T,
        context: &(impl Serialize + Sync),
    ) -> Result<R> {
        debug_assert!(self.pool.is_none());
        let guard = self.cancel.clone().drop_guard();
        let inner = self
            .inner
            .as_mut()
            .ok_or_else(|| Error::Plugin("JS session unavailable".into()))?;
        let result = inner.call(group, method, input, context).await;
        if result.is_ok() {
            guard.disarm();
        }
        result
    }
    pub(super) async fn call_owned<
        T: Serialize + Sync + Send + 'static,
        R: DeserializeOwned + Send + 'static,
    >(
        &mut self,
        group: &'static str,
        method: &'static str,
        input: T,
        context: impl Serialize + Sync + Send + 'static,
    ) -> Result<(R, T)> {
        if self.pool.is_none() {
            let result = self.call_inline(group, method, &input, &context).await?;
            return Ok((result, input));
        }
        self.dispatch(move |mut inner| async move {
            let result = inner
                .call_cancellable(group, method, &input, &context)
                .await;
            (inner, result.map(|result| (result, input)))
        })
        .await
    }
    // New DOM transfer/canonicalization/copy work stays on the JS worker.
    // For ordinary replacement outputs preserve the existing call_owned
    // behavior: return the pure-Rust original for caller-side disposal. Do not
    // accidentally charge that pre-existing cleanup to the four JS workers.
    // The benchmark still includes disposal before the next hook invocation.
    pub(super) async fn call_json_owned(
        &mut self,
        method: &'static str,
        input: super::shared::Input,
        context: impl Serialize + Sync + Send + 'static,
    ) -> Result<(Value, Option<super::shared::Input>)> {
        if self.pool.is_none() {
            let output: super::shared::Output =
                self.call_inline("hooks", method, &input, &context).await?;
            return Ok(match output {
                super::shared::Output::Decoded(Some(value)) => (value, Some(input)),
                output => (output.resolve(input), None),
            });
        }
        self.dispatch(move |mut inner| async move {
            let result = inner
                .call_cancellable::<_, super::shared::Output>("hooks", method, &input, &context)
                .await;
            let result = result.map(|output| match output {
                super::shared::Output::Decoded(Some(value)) => (value, Some(input)),
                output => (output.resolve(input), None),
            });
            (inner, result)
        })
        .await
    }
    pub(super) async fn call<
        T: Serialize + Sync + Clone + Send + 'static,
        R: DeserializeOwned + Send + 'static,
    >(
        &mut self,
        group: &'static str,
        method: &'static str,
        input: &T,
        context: &Value,
    ) -> Result<R> {
        if self.pool.is_none() {
            return self.call_inline(group, method, input, context).await;
        }
        let (input, context) = (input.clone(), context.clone());
        self.dispatch(move |mut inner| async move {
            let result = inner
                .call_cancellable(group, method, &input, &context)
                .await;
            (inner, result)
        })
        .await
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
