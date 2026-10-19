use super::engine::{Definition, EngineSession};
use super::executor::{CleanupPermit, Executor};
use crate::{Error, Result};
use futures_util::future::BoxFuture;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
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
    async fn dispatch<R: Send + 'static>(
        &mut self,
        f: impl FnOnce(OwnedSession) -> BoxFuture<'static, (OwnedSession, Result<R>)> + Send + 'static,
    ) -> Result<R> {
        let inner = self
            .inner
            .take()
            .ok_or_else(|| Error::Plugin("JS session unavailable".into()))?;
        let guard = self.cancel.clone().drop_guard();
        if let Some(pool) = &self.pool {
            let (tx, rx) = oneshot::channel();
            pool.submit(
                self.worker,
                Box::pin(async move {
                    let result = f(inner).await;
                    let _ = tx.send(result);
                }),
            )?;
            let (inner, result) = tokio::time::timeout(self.timeout, rx)
                .await
                .map_err(|_| Error::Timeout("JS executor queue/execution"))?
                .map_err(|_| Error::Plugin("JS executor stopped".into()))?;
            self.inner = Some(inner);
            if result.is_ok() {
                guard.disarm();
            }
            result
        } else {
            let (inner, result) = f(inner).await;
            self.inner = Some(inner);
            if result.is_ok() {
                guard.disarm();
            }
            result
        }
    }
    pub(super) async fn exports(
        &mut self,
        config: super::ScriptConfig,
    ) -> Result<([bool; 4], bool, bool)> {
        self.dispatch(move |inner| {
            Box::pin(async move {
                let result = inner.exports(&config).await;
                (inner, result)
            })
        })
        .await
    }
    pub(super) async fn call_owned<
        T: Serialize + Sync + Send + 'static,
        R: DeserializeOwned + Send + 'static,
    >(
        &mut self,
        group: &str,
        method: &str,
        input: T,
        context: Value,
    ) -> Result<(R, T)> {
        let (group, method) = (group.to_owned(), method.to_owned());
        self.dispatch(move |mut inner|Box::pin(async move {
            let cancel=inner.cancel.clone();let mut state=Value::Null;
            let result=tokio::select!{biased;_=cancel.cancelled()=>Err(Error::Plugin("JS execution cancelled".into())),result=inner.call(&group,&method,&input,&mut state,&context)=>result};
            (inner,result.map(|result|(result,input)))
        })).await
    }
    pub(super) async fn call<
        T: Serialize + Sync + Clone + Send + 'static,
        R: DeserializeOwned + Send + 'static,
    >(
        &mut self,
        group: &str,
        method: &str,
        input: &T,
        _state: &mut Value,
        context: &Value,
    ) -> Result<R> {
        if self.pool.is_none() {
            let guard = self.cancel.clone().drop_guard();
            let inner = self
                .inner
                .as_mut()
                .ok_or_else(|| Error::Plugin("JS session unavailable".into()))?;
            let result = inner.call(group, method, input, _state, context).await;
            if result.is_ok() {
                guard.disarm();
            }
            return result;
        }
        let (group, method, input, context) = (
            group.to_owned(),
            method.to_owned(),
            input.clone(),
            context.clone(),
        );
        self.dispatch(move |mut inner|Box::pin(async move {
            let cancel=inner.cancel.clone();
            let mut state=Value::Null;
            let result=tokio::select! {biased;_=cancel.cancelled()=>Err(Error::Plugin("JS execution cancelled".into())),r=inner.call(&group,&method,&input,&mut state,&context)=>r};
            (inner,result)
        })).await
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
