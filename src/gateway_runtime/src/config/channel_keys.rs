//! An immutable, per-catalog-generation credential set. Every worker and
//! model sharing a provider also shares its smooth weighted rotation state.
//! No credential bytes in Debug, telemetry, errors, or client metadata.
use serde::{Deserialize, Deserializer};
use std::{
    collections::HashSet,
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    api_key: String,
    weight: i32,
}

#[derive(Default)]
struct Slot {
    score: i32,
    blocked_until: Option<Instant>,
}
impl Slot {
    fn active(&self, now: Instant) -> bool {
        self.blocked_until.is_none_or(|deadline| deadline <= now)
    }
}
struct Credentials {
    entries: Vec<Entry>,
    slots: Mutex<Vec<Slot>>,
}
#[derive(Clone)]
pub struct ChannelKeys(Arc<Credentials>);

impl fmt::Debug for ChannelKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelKeys")
            .field("count", &self.0.entries.len())
            .finish()
    }
}
impl<'de> Deserialize<'de> for ChannelKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries = Vec::<Entry>::deserialize(deserializer)?;
        let mut seen = HashSet::new();
        if !(1..=32).contains(&entries.len())
            || entries.iter().any(|e| {
                !(1..=1000).contains(&e.weight)
                    || !(1..=4096).contains(&e.api_key.len())
                    || !e.api_key.bytes().all(|c| c.is_ascii_graphic() && c != b',')
                    || !seen.insert(&e.api_key)
            })
        {
            return Err(serde::de::Error::custom("invalid catalog credential pool"));
        }
        let slots = Mutex::new((0..entries.len()).map(|_| Slot::default()).collect());
        Ok(Self(Arc::new(Credentials { entries, slots })))
    }
}
impl ChannelKeys {
    pub(crate) fn values(&self) -> impl Iterator<Item = &str> {
        self.0.entries.iter().map(|e| e.api_key.as_str())
    }
    pub(crate) fn available(&self) -> bool {
        let now = Instant::now();
        self.0
            .slots
            .lock()
            .is_ok_and(|s| s.iter().any(|slot| slot.active(now)))
    }
    pub(crate) fn pick(&self) -> Option<(usize, &str)> {
        let mut slots = self.0.slots.lock().ok()?;
        let mut best = None;
        let mut max = i32::MIN;
        let mut total = 0;
        let now = Instant::now();
        for (i, (slot, e)) in slots.iter_mut().zip(&self.0.entries).enumerate() {
            if slot.active(now) {
                total += e.weight;
                slot.score += e.weight;
                if slot.score > max {
                    best = Some(i);
                    max = slot.score;
                }
            }
        }
        let index = best?;
        slots[index].score -= total;
        Some((index, &self.0.entries[index].api_key))
    }
    /// Do not replay a request or grant here. Quarantine only the offending
    /// credential. Permanent removals/recovery are owned by Portal probes.
    pub(crate) fn observe(
        &self,
        index: usize,
        status: http::StatusCode,
        retry_after: Option<&http::HeaderValue>,
    ) {
        let delay = match status.as_u16() {
            401 | 403 => Duration::from_secs(60),
            429 => super::inference_retry::retry_after(retry_after)
                .unwrap_or(Duration::from_secs(2))
                .clamp(Duration::from_secs(1), Duration::from_secs(3600)),
            _ => return,
        };
        if let Ok(mut slots) = self.0.slots.lock() {
            let deadline = Instant::now() + delay;
            let slot = &mut slots[index];
            slot.score = 0;
            slot.blocked_until = slot.blocked_until.max(Some(deadline));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotation_is_shared_weighted_redacted_and_fail_closed() {
        let keys: ChannelKeys =
            serde_json::from_str(r#"[{"api_key":"one","weight":1},{"api_key":"two","weight":3}]"#)
                .unwrap();
        assert_eq!(
            (0..40)
                .filter(|_| keys.clone().pick().unwrap().0 == 1)
                .count(),
            30
        );
        assert!(!format!("{keys:?}").contains("two"));
        keys.observe(1, http::StatusCode::FORBIDDEN, None);
        assert_eq!(keys.pick(), Some((0, "one")));
        keys.observe(0, http::StatusCode::TOO_MANY_REQUESTS, None);
        assert!(!keys.available());
        assert_eq!(keys.pick(), None);
        keys.0.slots.lock().unwrap()[1].blocked_until = Some(Instant::now());
        assert_eq!(keys.pick(), Some((1, "two")));
        for bad in [
            r#"[]"#,
            r#"[{"api_key":"one","weight":0}]"#,
            r#"[{"api_key":"one","weight":1},{"api_key":"one","weight":1}]"#,
        ] {
            assert!(serde_json::from_str::<ChannelKeys>(bad).is_err());
        }
    }
}
