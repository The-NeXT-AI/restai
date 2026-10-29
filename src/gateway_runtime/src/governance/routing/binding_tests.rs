use super::binding_cache::*;
use super::*;
use crate::{config::Config, plugin::Registry};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
static NEXT: AtomicU64 = AtomicU64::new(1);
fn key(n: u64) -> BindingKey {
    BindingKey {
        tenant: 1,
        credential: n,
        scope: 1,
    }
}
fn handle(n: u64) -> BindingHandle {
    BindingHandle {
        target: n,
        version: 1,
    }
}
pub(super) fn config() -> Config {
    let mut c: Config = toml::from_str(
        r#"
gateway_api_key_env="MOCK_KEY"
[[routes]]
path="/chat"
client_protocol="openai"
upstream_protocol="openai"
upstream_url="http://127.0.0.1:1"
[[routing.deployments]]
id="a"
protocol="openai"
url="http://127.0.0.1:2"
model="upstream"
max_inflight=1024
failure_threshold=1
cooldown_ms=60000
[[routing.deployments]]
id="b"
protocol="openai"
url="http://127.0.0.1:3"
model="upstream"
max_inflight=1024
failure_threshold=1
cooldown_ms=60000
[[routing.models]]
path="/chat"
model="alias"
deployments=["a","b"]
strategy="sticky"
[[routing.policies]]
name="sticky"
selector="weighted"
binding="api_key_model"
migrate_on=["circuit_open","deployment_invalid"]
"#,
    )
    .unwrap();
    let dir = std::env::temp_dir().join(format!(
        "restai-routing-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    c.routing.binding = Some(BindingConfig {
        path: dir.join("bindings.sqlite3"),
        capacity: 2,
        ..Default::default()
    });
    c
}
pub(super) fn prepare(c: &Config, bank: &super::StateBank) -> super::PreparedRouting {
    c.validate(&Registry::builtins()).unwrap();
    let r = super::PreparedRouting::prepare(c, &Registry::builtins(), bank)
        .unwrap()
        .0;
    bank.commit(&r);
    r
}
pub(super) async fn select(
    r: &super::PreparedRouting,
    n: u64,
) -> crate::Result<super::execution::Selection> {
    r.resolve(
        0,
        "alias",
        Some(8),
        Some((1, n)),
        None,
        |_| true,
        |_| Ok(Some(())),
    )
    .await
    .map(|s| s.0)
}
#[test]
fn exact_lru_matches_reference_and_updates_time_on_every_hit() {
    let cache = BindingCache::new(8).unwrap();
    let mut reference = lru::LruCache::new(std::num::NonZeroUsize::new(8).unwrap());
    let mut state = 19u64;
    for _ in 0..10000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let k = key(state % 17);
        let actual = cache.lookup_and_touch(k).unwrap();
        let expected = reference.get(&k).copied();
        assert_eq!(actual, expected);
        if actual.is_none() {
            cache.publish(k, handle(k.credential)).unwrap();
            reference.put(k, handle(k.credential));
            cache.lookup_and_touch(k).unwrap();
        }
        assert_eq!(
            cache.snapshot().iter().map(|v| v.0).collect::<Vec<_>>(),
            reference.iter().map(|(k, _)| *k).collect::<Vec<_>>()
        );
    }
    let k = cache.snapshot()[0].0;
    let before = cache.snapshot()[0].1;
    std::thread::sleep(Duration::from_millis(1));
    cache.lookup_and_touch(k).unwrap();
    assert!(cache.snapshot()[0].1 > before);
    assert_eq!(cache.status().unwrap().node_bytes, 64);
}
#[test]
fn warmed_cache_hit_and_timestamp_update_allocate_nothing() {
    let c = BindingCache::new(10).unwrap();
    c.publish(key(1), handle(2)).unwrap();
    c.lookup_and_touch(key(1)).unwrap();
    let a = allocation_counter::measure(|| {
        for _ in 0..10000 {
            std::hint::black_box(c.lookup_and_touch(key(1)).unwrap());
        }
    });
    assert_eq!(a.count_total, 0);
}
#[tokio::test]
async fn binding_survives_lru_eviction_and_distinguishes_keys_and_models() {
    let mut c = config();
    let mut model = c.routing.models[0].clone();
    model.model = "other".into();
    c.routing.models.push(model);
    let bank = super::StateBank::default();
    let r = prepare(&c, &bank);
    let first = select(&r, 1).await.unwrap().lease.id();
    for id in 2..10 {
        drop(select(&r, id).await.unwrap());
    }
    assert_eq!(select(&r, 1).await.unwrap().lease.id(), first);
    assert!(r.binding_status().unwrap().unwrap().evictions > 0);
    let other = r
        .resolve(
            0,
            "other",
            Some(8),
            Some((1, 1)),
            None,
            |_| true,
            |_| Ok(Some(())),
        )
        .await
        .unwrap();
    drop(other);
    let b = r.bindings.as_ref().unwrap();
    let scope1 = r.groups[&0]["alias"].scope.unwrap();
    let scope2 = r.groups[&0]["other"].scope.unwrap();
    assert_ne!(scope1, scope2);
    assert!(
        b.read(BindingKey {
            tenant: 1,
            credential: 1,
            scope: scope1
        })
        .await
        .unwrap()
        .is_some()
    );
    assert!(
        b.read(BindingKey {
            tenant: 1,
            credential: 1,
            scope: scope2
        })
        .await
        .unwrap()
        .is_some()
    );
}
#[tokio::test]
async fn manual_channel_touches_but_does_not_replace_default_binding() {
    let c = config();
    let bank = super::StateBank::default();
    let r = prepare(&c, &bank);
    let original = select(&r, 1).await.unwrap().lease.id();
    let other = if original.as_ref() == "a" { "b" } else { "a" };
    let selected = r
        .resolve(
            0,
            "alias",
            Some(8),
            Some((1, 1)),
            Some(other),
            |_| true,
            |_| Ok(Some(())),
        )
        .await
        .unwrap();
    assert_eq!(selected.0.lease.id().as_ref(), other);
    drop(selected);
    assert_eq!(select(&r, 1).await.unwrap().lease.id(), original);
    assert!(
        r.resolve(
            0,
            "alias",
            Some(8),
            Some((1, 1)),
            Some("missing"),
            |_| true,
            |_| Ok(Some(()))
        )
        .await
        .is_err()
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_requests_share_one_persisted_binding() {
    let c = config();
    let bank = super::StateBank::default();
    let r = Arc::new(prepare(&c, &bank));
    let mut jobs = Vec::new();
    for _ in 0..32 {
        let r = r.clone();
        jobs.push(tokio::spawn(async move {
            select(&r, 1).await.unwrap().lease.id()
        }));
    }
    let first = jobs.remove(0).await.unwrap();
    for job in jobs {
        assert_eq!(job.await.unwrap(), first);
    }
    assert_eq!(
        r.bindings.as_ref().unwrap().cache.status().unwrap().entries,
        1
    );
}
#[tokio::test]
async fn circuit_migration_is_persisted_but_capacity_failure_does_not_rebind() {
    let mut c = config();
    c.routing.deployments[0].max_inflight = 1;
    c.routing.policies[0].selector = "priority".into();
    let bank = super::StateBank::default();
    let r = prepare(&c, &bank);
    let mut first = select(&r, 1).await.unwrap();
    assert_eq!(first.lease.id().as_ref(), "a");
    assert!(select(&r, 1).await.is_err());
    first.lease.dispatched();
    first.lease.finish(crate::state::Phase::Failed);
    drop(first);
    assert_eq!(select(&r, 1).await.unwrap().lease.id().as_ref(), "b");
    assert_eq!(select(&r, 1).await.unwrap().lease.id().as_ref(), "b");
}
#[tokio::test]
async fn origin_rejection_rolls_back_capacity_and_falls_back_before_dispatch() {
    let mut c = config();
    c.routing.models[0].strategy = "priority".into();
    let r = prepare(&c, &super::StateBank::default());
    let chosen = r
        .resolve(
            0,
            "alias",
            Some(8),
            Some((1, 1)),
            None,
            |_| true,
            |route| Ok(if route == 1 { None } else { Some(()) }),
        )
        .await
        .unwrap();
    assert_eq!(chosen.0.lease.id().as_ref(), "b");
    assert_eq!(r.status().iter().find(|s| s.id == "a").unwrap().inflight, 0);
}
#[tokio::test]
async fn changed_target_identity_migrates_and_old_generation_cannot_overwrite() {
    let mut c = config();
    let bank = super::StateBank::default();
    let r = prepare(&c, &bank);
    drop(select(&r, 1).await.unwrap());
    c.routing.deployments[0].url = "http://127.0.0.1:4".into();
    c.routing.deployments[1].url = "http://127.0.0.1:5".into();
    let next = prepare(&c, &bank);
    drop(select(&next, 1).await.unwrap());
    assert!(select(&r, 1).await.is_err());
    assert!(select(&next, 1).await.is_ok());
}
#[tokio::test]
async fn denying_authorization_never_mints_a_binding() {
    let c = config();
    let bank = super::StateBank::default();
    let r = prepare(&c, &bank);
    assert!(
        r.resolve(
            0,
            "alias",
            Some(8),
            Some((1, 1)),
            None,
            |_| false,
            |_| Ok(Some(()))
        )
        .await
        .is_err()
    );
    assert_eq!(r.binding_status().unwrap().unwrap().entries, 0);
}
#[test]
fn failed_preparation_does_not_pin_cache_configuration() {
    let c = config();
    let bank = super::StateBank::default();
    let candidate = super::PreparedRouting::prepare(&c, &Registry::builtins(), &bank).unwrap();
    drop(candidate);
    let mut c = c;
    c.routing.binding.as_mut().unwrap().capacity = 17;
    assert!(super::PreparedRouting::prepare(&c, &Registry::builtins(), &bank).is_ok());
}

#[tokio::test]
async fn persisted_binding_survives_complete_instance_restart() {
    let c = config();
    let first;
    {
        let bank = super::StateBank::default();
        let r = prepare(&c, &bank);
        first = select(&r, 4).await.unwrap().lease.id();
    }
    {
        let bank = super::StateBank::default();
        let r = prepare(&c, &bank);
        assert_eq!(select(&r, 4).await.unwrap().lease.id(), first);
    }
}
#[tokio::test]
async fn fixed_policy_never_uses_a_backup() {
    let mut c = config();
    c.routing.policies[0].selector = "fixed".into();
    c.routing.policies[0].binding = None;
    c.routing.policies[0].migrate_on.clear();
    c.routing.policies[0].options = serde_json::json!({"deployment":"a"});
    c.routing.deployments[0].max_inflight = 1;
    let bank = super::StateBank::default();
    let r = prepare(&c, &bank);
    let hold = select(&r, 1).await.unwrap();
    assert_eq!(hold.lease.id().as_ref(), "a");
    assert!(select(&r, 1).await.is_err());
    assert!(
        r.resolve(
            0,
            "alias",
            Some(8),
            Some((1, 1)),
            Some("b"),
            |_| true,
            |_| Ok(Some(()))
        )
        .await
        .is_err()
    );
}
struct LastFactory;
struct LastStrategy;
impl RoutingStrategyFactory for LastFactory {
    fn name(&self) -> &str {
        "last-v2"
    }
    fn prepare(&self, _: &serde_json::Value) -> crate::Result<Arc<dyn RoutingStrategy>> {
        Ok(Arc::new(LastStrategy))
    }
}
impl RoutingStrategy for LastStrategy {
    fn rank(
        &self,
        _: &RoutingContext<'_>,
        c: &[RoutingCandidate<'_>],
        o: &mut CandidateOrder,
    ) -> crate::Result<()> {
        o.push(c.len() - 1)
    }
}
#[tokio::test]
async fn new_plugin_is_prepared_and_used_only_for_a_new_binding() {
    let mut c = config();
    c.routing.policies[0].selector = "last-v2".into();
    let mut registry = Registry::builtins();
    registry.register_strategy(Arc::new(LastFactory)).unwrap();
    c.validate(&registry).unwrap();
    let bank = super::StateBank::default();
    let r = super::PreparedRouting::prepare(&c, &registry, &bank)
        .unwrap()
        .0;
    bank.commit(&r);
    assert_eq!(select(&r, 1).await.unwrap().lease.id().as_ref(), "b");
    assert_eq!(select(&r, 1).await.unwrap().lease.id().as_ref(), "b");
}
#[tokio::test]
async fn warmed_resolution_is_zero_allocation_including_target_admission() {
    let c = config();
    let bank = super::StateBank::default();
    let r = prepare(&c, &bank);
    drop(select(&r, 1).await.unwrap());
    let a = allocation_counter::measure(|| {
        for _ in 0..1000 {
            let mut future = std::pin::pin!(select(&r, 1));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            match std::future::Future::poll(future.as_mut(), &mut cx) {
                std::task::Poll::Ready(Ok(v)) => drop(v),
                _ => panic!("warm hit must not await storage"),
            }
        }
    });
    assert_eq!(a.count_total, 0);
}
