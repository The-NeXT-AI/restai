//! Routing scripts run on the isolated executor in a fresh VM with no host APIs.
use super::{ScriptConfig, bridge, executor::Executor};
use crate::{
    Error, Result,
    plugin::Registry,
    routing::{
        Capability, Decision, PlanBuilder, PlanInput, PolicyScope, RejectKind, TrafficPolicy,
        TrafficPolicyFactory,
    },
};
use futures_util::future::BoxFuture;
use rquickjs::{Context, Function, Module, Object, Runtime};
use serde::Deserialize;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, oneshot};

#[derive(Clone)]
struct Script {
    config: Arc<ScriptConfig>,
    source: Arc<str>,
    executor: Arc<Executor>,
    slots: Arc<Semaphore>,
}
struct Policy {
    script: Script,
    options: Arc<str>,
}

#[derive(Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    UseDefault {
        max_attempts: Option<u16>,
    },
    Apply {
        order: Vec<usize>,
        max_attempts: Option<u16>,
    },
    Reject {
        reason: RejectKind,
    },
}
fn failure() -> Error {
    Error::Plugin("routing script failed".into())
}

pub(super) async fn install(
    registry: &mut Registry,
    c: &ScriptConfig,
    source: Arc<str>,
) -> Result<()> {
    let script = Script {
        config: Arc::new(c.clone()),
        source,
        executor: Executor::shared()?,
        slots: Arc::new(Semaphore::new(c.max_instances)),
    };
    script.submit(None).await.map_err(|_| {
        Error::Config(format!(
            "invalid or unavailable JS routing export: {}",
            c.name
        ))
    })?;
    registry.register_traffic_policy(Arc::new(script))
}

impl TrafficPolicyFactory for Script {
    fn name(&self) -> &str {
        &self.config.name
    }
    fn capabilities(&self) -> &[Capability] {
        self.config.routing.as_deref().unwrap_or_default()
    }
    fn prepare(
        &self,
        _: &PolicyScope<'_>,
        options: &serde_json::Value,
    ) -> Result<Arc<dyn TrafficPolicy>> {
        let options = serde_json::to_string(options)?;
        if options.len() > self.config.max_value_bytes {
            return Err(Error::Config("routing options too large".into()));
        }
        Ok(Arc::new(Policy {
            script: self.clone(),
            options: options.into(),
        }))
    }
}
impl TrafficPolicy for Policy {
    fn plan(&self, _: &PlanInput<'_>, _: &mut PlanBuilder) -> Result<Decision> {
        Err(failure())
    }
    fn deferred(
        &self,
        input: &PlanInput<'_>,
    ) -> Option<BoxFuture<'static, Result<(Decision, PlanBuilder)>>> {
        let data = serde_json::to_string(input);
        let options = self.options.clone();
        let script = self.script.clone();
        Some(Box::pin(async move {
            let data = data?;
            if data.len() + options.len() > script.config.max_value_bytes {
                return Err(failure());
            }
            script.submit(Some((data, options))).await
        }))
    }
}
impl Script {
    async fn submit(&self, data: Option<(String, Arc<str>)>) -> Result<(Decision, PlanBuilder)> {
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let (tx, rx) = oneshot::channel();
        let timeout = Duration::from_millis(self.config.timeout_ms);
        let deadline = Instant::now() + timeout;
        let script = self.clone();
        self.executor.submit(
            self.executor.worker(),
            Box::pin(async move {
                let _permit = permit;
                if !tx.is_closed() && Instant::now() < deadline {
                    let _ = tx.send(script.invoke(data, deadline));
                }
            }),
        )?;
        tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| failure())?
            .map_err(|_| failure())?
    }
    fn invoke(
        &self,
        data: Option<(String, Arc<str>)>,
        deadline: Instant,
    ) -> Result<(Decision, PlanBuilder)> {
        let runtime = Runtime::new().map_err(|_| failure())?;
        runtime.set_memory_limit(self.config.memory_limit);
        runtime.set_max_stack_size(self.config.stack_limit);
        let mut fuel = self.config.max_interrupts;
        runtime.set_interrupt_handler(Some(Box::new(move || {
            if fuel == 0 || Instant::now() >= deadline {
                return true;
            }
            fuel -= 1;
            false
        })));
        let context = Context::full(&runtime).map_err(|_| failure())?;
        let reply = context
            .with(|ctx| -> rquickjs::Result<Option<Reply>> {
                let (module, ready) =
                    Module::declare(ctx.clone(), "traffic", self.source.as_bytes())?.eval()?;
                ready.result::<()>().ok_or(rquickjs::Error::WouldBlock)??;
                let api: Object = module.get("routing")?;
                let plan: Function = api.get("plan")?;
                if let Some((input, options)) = data {
                    let result: rquickjs::Value =
                        plan.call((ctx.json_parse(input)?, ctx.json_parse(options.as_bytes())?))?;
                    if result.is_promise() {
                        return Ok(None);
                    }
                    return Ok(bridge::from_js(result, self.config.max_value_bytes).ok());
                }
                Ok(Some(Reply::UseDefault { max_attempts: None }))
            })
            .map_err(|_| failure())?;
        let mut out = PlanBuilder::default();
        let (decision, cap) = match reply {
            Some(Reply::UseDefault { max_attempts }) => (Decision::UseDefault, max_attempts),
            Some(Reply::Reject { reason }) => (Decision::Reject(reason), None),
            Some(Reply::Apply {
                order,
                max_attempts,
            }) => {
                for i in order {
                    if out.push(i).is_err() {
                        break;
                    }
                }
                (Decision::Apply, max_attempts)
            }
            None => {
                out.invalid = true;
                (Decision::Apply, None)
            }
        };
        if let Some(n) = cap {
            let _ = out.max_attempts(n);
        }
        Ok((decision, out))
    }
}
