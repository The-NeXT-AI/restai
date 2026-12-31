//! Trusted, bounded input for a priority group. Only the host can supply
//! these extensions. Admission and circuit state belong to the deployment.
use crate::{Error, Result};
use std::sync::{Arc, Mutex};

/// Only used to rank the already authorized set. Utilization is a ratio,
/// distinct from the engine's final rate and concurrency admission checks.
#[derive(Clone, Debug)]
pub struct CredentialRank {
    pub deployment: String,
    pub priority: i64,
    pub utilization: f64,
    pub weight: u32,
}

impl super::CredentialOrder {
    /// Stable priority ordering. Switch to utilization-first when every
    /// credential in the primary tier reaches the supplied threshold.
    pub fn ranked(
        mut candidates: Vec<CredentialRank>,
        spillover: f64,
        rotate: bool,
    ) -> Result<Self> {
        if candidates.is_empty()
            || candidates.len() > 64
            || !spillover.is_finite()
            || spillover < 0.0
            || candidates.iter().enumerate().any(|(i, c)| {
                c.deployment.is_empty()
                    || c.weight == 0
                    || !c.utilization.is_finite()
                    || c.utilization < 0.0
                    || candidates[..i]
                        .iter()
                        .any(|other| other.deployment == c.deployment)
            })
        {
            return Err(Error::Invalid("invalid credential ranking".into()));
        }
        let primary = candidates.iter().map(|c| c.priority).min().unwrap();
        let spill = candidates
            .iter()
            .filter(|c| c.priority == primary)
            .all(|c| c.utilization >= spillover);
        candidates.sort_by(|a, b| {
            let priority = a.priority.cmp(&b.priority);
            let load = a.utilization.total_cmp(&b.utilization);
            (if spill {
                load.then(priority)
            } else {
                priority.then(load)
            })
            .then(b.weight.cmp(&a.weight))
        });
        Ok(Self {
            deployments: candidates.into_iter().map(|c| c.deployment).collect(),
            rotate,
        })
    }
}

/// One record per physical dispatch. No credential values, user data or
/// skipped deployments are included. A missing status is a transport failure.
#[derive(Clone, Debug)]
pub struct CredentialAttempt {
    pub deployment: Arc<str>,
    pub status: Option<http::StatusCode>,
}
#[derive(Clone, Default)]
pub struct CredentialAttempts(Arc<Mutex<Vec<CredentialAttempt>>>);
impl CredentialAttempts {
    pub(crate) fn push(&self, deployment: Arc<str>, status: Option<http::StatusCode>) {
        let mut rows = self.0.lock().expect("credential observations");
        if rows.len() < 64 {
            rows.push(CredentialAttempt { deployment, status });
        }
    }
    /// Pass a fresh clone in request extensions. Retrieve after handle() returns.
    pub fn take(&self) -> Vec<CredentialAttempt> {
        std::mem::take(&mut *self.0.lock().expect("credential observations"))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_ranking_and_spillover() {
        let rank = |name: &str, priority, utilization, weight| CredentialRank {
            deployment: name.into(),
            priority,
            utilization,
            weight,
        };
        let mut rows = vec![
            rank("b", 0, 0.8, 1),
            rank("a", 0, 0.8, 2),
            rank("c", 1, 0.2, 1),
        ];
        let order = |r| {
            super::super::CredentialOrder::ranked(r, 0.8, true)
                .unwrap()
                .deployments
        };
        assert_eq!(order(rows.clone()), ["c", "a", "b"]);
        rows[0].utilization = 0.7;
        assert_eq!(order(rows.clone()), ["b", "a", "c"]);
        rows[0].utilization = f64::NAN;
        assert!(super::super::CredentialOrder::ranked(rows, 0.8, false).is_err());
    }
}
