//! Serialized, fsynced video journal transitions and replay invariants.
use super::*;

impl Ledger {
    fn video_owner(&self, tenant: u64, account: u64, scope: &str, id: &str) -> Result<VideoJob> {
        let key = self
            .video_index
            .get(&(scope.into(), id.into()))
            .ok_or_else(denied)?;
        let job = self.video_jobs.get(key).ok_or_else(denied)?;
        if job.tenant_id != tenant || job.account_id != account || job.deleted {
            return Err(denied());
        }
        Ok(job.clone())
    }
    #[allow(clippy::too_many_arguments)] // One journal transition; related values are validated together.
    fn video_update(
        &mut self,
        job: &VideoJob,
        provider_id: Option<String>,
        state: VideoState,
        charge: Option<u128>,
        evidence: Option<String>,
        proof: Option<VideoResult>,
        grants: &HashMap<u64, Arc<Grant>>,
    ) -> Result<VideoJob> {
        if let Some(id) = &provider_id
            && (job.provider_id.as_ref().is_some_and(|old| old != id)
                || self
                    .video_index
                    .get(&(job.scope.clone(), id.clone()))
                    .is_some_and(|key| key != &job.reservation_id))
        {
            return Err(conflict());
        }
        if let Some(old) = &job.charge_peta {
            if evidence.is_some() {
                if charge.map(|n| n.to_string()).as_ref() != Some(old) {
                    return Err(conflict());
                }
            } else if state != VideoState::Pending
                && (state != job.state || charge.map(|n| n.to_string()).as_ref() != Some(old))
            {
                return Err(conflict());
            }
            return Ok(job.clone());
        }
        if evidence.is_none() && job.state == VideoState::Failed && state != VideoState::Failed {
            return Err(conflict());
        }
        if charge
            .is_some_and(|n| quanta(n).is_err() || quanta(n).is_ok_and(|n| n > job.reserved_quanta))
        {
            return Err(conflict());
        }
        if provider_id == job.provider_id
            && state == job.state
            && charge.is_none()
            && evidence.is_none()
        {
            return Ok(job.clone());
        }
        let return_to_root = grants
            .get(&job.grant_id)
            .is_none_or(|g| g.retired.load(Acquire));
        self.append(&Event::Video {
            change: Box::new(VideoEvent::Observe {
                reservation: job.reservation_id.clone(),
                provider_id,
                state,
                charge_peta: charge.map(|n| n.to_string()),
                return_to_root,
                evidence,
                result: proof,
            }),
        })?;
        self.file.sync_all()?;
        if let Some(cost) = charge {
            let refund = job.reserved_quanta - quanta(cost).map_err(Rejection::error)?;
            if !return_to_root && let Some(g) = grants.get(&job.grant_id) {
                g.money.fetch_add(refund, Release);
            }
        }
        Ok(self.video_jobs[&job.reservation_id].clone())
    }
    pub(crate) fn apply_video(&mut self, event: &VideoEvent) -> Result<()> {
        match event {
            VideoEvent::Reserve { job, record } => {
                let g = self.grants.get(&job.grant_id).ok_or_else(invalid)?;
                if self.video_jobs.contains_key(&job.reservation_id)
                    || job.provider_id.is_some()
                    || job.charge_peta.is_some()
                    || job.state != VideoState::Pending
                    || job.account_id != g.account
                    || record.grant_id != job.grant_id
                    || record.boot != g.boot
                    || record.account_id != g.account
                    || record.tenant_id != job.tenant_id
                    || record.credential_id != job.credential_id
                    || record.price_version != job.quote.price_version
                    || job.request_key.is_some() != job.request_hash.is_some()
                    || job.result.is_some()
                    || record.reserved_tokens != 0
                    || record.reserved_quanta != job.reserved_quanta
                    || quanta(job.quote.reserved_peta()?).map_err(Rejection::error)?
                        != job.reserved_quanta
                    || self
                        .accounts
                        .get(&job.account_id)
                        .is_none_or(|a| a.currency != job.quote.currency)
                    || g.returned
                        .checked_add(g.spent)
                        .and_then(|n| n.checked_add(g.unknown))
                        .and_then(|n| n.checked_add(job.reserved_quanta))
                        .is_none_or(|n| n > g.money)
                {
                    return Err(invalid());
                }
                if let Some(key) = &job.request_key
                    && self.video_requests.contains_key(&(
                        job.scope.clone(),
                        job.tenant_id,
                        job.account_id,
                        key.clone(),
                    ))
                {
                    return Err(invalid());
                }
                self.grants
                    .get_mut(&job.grant_id)
                    .expect("validated")
                    .unknown += job.reserved_quanta;
                if let Some(key) = &job.request_key {
                    self.video_requests.insert(
                        (
                            job.scope.clone(),
                            job.tenant_id,
                            job.account_id,
                            key.clone(),
                        ),
                        job.reservation_id.clone(),
                    );
                }
                self.video_jobs
                    .insert(job.reservation_id.clone(), job.as_ref().clone());
            }
            VideoEvent::Observe {
                reservation,
                provider_id,
                state,
                charge_peta,
                return_to_root,
                evidence,
                result,
            } => {
                let job = self.video_jobs.get(reservation).ok_or_else(invalid)?;
                if job.charge_peta.is_some() {
                    return Err(invalid());
                }
                if let Some(id) = provider_id
                    && (job.provider_id.as_ref().is_some_and(|old| old != id)
                        || self
                            .video_index
                            .get(&(job.scope.clone(), id.clone()))
                            .is_some_and(|key| key != reservation))
                {
                    return Err(invalid());
                }
                if let Some(proof) = result {
                    if proof.state != *state || provider_id.as_deref() != Some(proof.id()) {
                        return Err(invalid());
                    }
                    if evidence.is_none()
                        && job.quote.charge(proof)?.map(|n| n.to_string()) != *charge_peta
                    {
                        return Err(invalid());
                    }
                } else if evidence.is_none()
                    && charge_peta.is_some()
                    && (!job.quote.refund_rejected || charge_peta.as_deref() != Some("0"))
                {
                    return Err(invalid());
                }
                let settled = charge_peta
                    .as_ref()
                    .map(|n| {
                        n.parse::<u128>()
                            .map_err(|_| invalid())
                            .and_then(|n| quanta(n).map_err(|_| invalid()))
                    })
                    .transpose()?;
                if let Some(cost) = settled {
                    let g = self.grants.get(&job.grant_id).ok_or_else(invalid)?;
                    if cost > job.reserved_quanta || g.unknown < job.reserved_quanta {
                        return Err(invalid());
                    }
                    let mut g = *g;
                    g.unknown -= job.reserved_quanta;
                    g.spent = g.spent.checked_add(cost).ok_or_else(invalid)?;
                    if *return_to_root {
                        g.returned = g
                            .returned
                            .checked_add(job.reserved_quanta - cost)
                            .ok_or_else(invalid)?;
                    }
                    if !g.valid_balance() {
                        return Err(invalid());
                    }
                    self.replace_grant(job.grant_id, g);
                }
                let job = self.video_jobs.get_mut(reservation).expect("validated");
                if let Some(id) = provider_id {
                    self.video_index
                        .insert((job.scope.clone(), id.clone()), reservation.clone());
                    job.provider_id = Some(id.clone());
                }
                job.state = *state;
                job.charge_peta = charge_peta.clone();
                job.reconciliation = evidence.clone();
                if result.is_some() {
                    job.result = result.clone();
                }
            }
            VideoEvent::Deleted { reservation } => {
                let job = self.video_jobs.get_mut(reservation).ok_or_else(invalid)?;
                if job.charge_peta.is_none() {
                    return Err(invalid());
                }
                job.deleted = true;
            }
        }
        Ok(())
    }
    pub(crate) fn process_video(
        &mut self,
        command: VideoCommand,
        s: &Shared,
        grants: &HashMap<u64, Arc<Grant>>,
    ) -> Result<()> {
        let VideoCommand {
            action,
            reply,
            new_slot,
        } = command;
        let mut reserved = None;
        let was_unsettled = match &action {
            VideoAction::Observe { reservation, .. }
            | VideoAction::Reject { reservation }
            | VideoAction::Reconcile { reservation, .. } => self
                .video_jobs
                .get(reservation)
                .is_some_and(|j| j.charge_peta.is_none()),
            _ => false,
        };
        let result = (|| -> Result<Vec<VideoJob>> {
            match action {
                VideoAction::Reserve { reservation, job } => {
                    let job = *job;
                    reserved = Some(reservation);
                    if let Some(key) = &job.request_key
                        && let Some(id) = self.video_requests.get(&(
                            job.scope.clone(),
                            job.tenant_id,
                            job.account_id,
                            key.clone(),
                        ))
                    {
                        let old = &self.video_jobs[id];
                        if old.request_hash != job.request_hash {
                            return Err(conflict());
                        }
                        return Ok(vec![old.clone()]);
                    }
                    if self.video_jobs.len() >= s.config.max_video_tasks {
                        return Err(Error::Busy);
                    }
                    let mut record = reserved.as_mut().expect("reservation").record_mut().clone();
                    record.grant_id = job.grant_id;
                    self.append(&Event::Video {
                        change: Box::new(VideoEvent::Reserve {
                            job: Box::new(job.clone()),
                            record,
                        }),
                    })?;
                    self.file.sync_all()?;
                    let r = reserved.as_mut().expect("reservation");
                    r.record.take();
                    r.grant.active.fetch_sub(1, Release);
                    s.pending.fetch_sub(1, Release);
                    s.video_tasks.fetch_add(1, Relaxed);
                    s.video_unsettled.fetch_add(1, Relaxed);
                    Ok(vec![job])
                }
                VideoAction::Lookup {
                    tenant,
                    account,
                    scope,
                    id,
                } => Ok(vec![self.video_owner(tenant, account, &scope, &id)?]),
                VideoAction::FindRequest {
                    tenant,
                    account,
                    scope,
                    key,
                    hash,
                } => match self.video_requests.get(&(scope, tenant, account, key)) {
                    None => Ok(vec![]),
                    Some(id) => {
                        let job = &self.video_jobs[id];
                        if job.request_hash.as_deref() != Some(&hash) {
                            return Err(conflict());
                        }
                        Ok(vec![job.clone()])
                    }
                },
                VideoAction::List {
                    tenant,
                    account,
                    scope,
                    after,
                    ascending,
                    limit,
                } => {
                    let mut jobs: Vec<_> = self
                        .video_jobs
                        .values()
                        .filter(|j| {
                            j.tenant_id == tenant
                                && j.account_id == account
                                && j.scope == scope
                                && !j.deleted
                                && j.provider_id.is_some()
                        })
                        .collect();
                    jobs.sort_by(|a, b| {
                        (a.created_at, &a.reservation_id).cmp(&(b.created_at, &b.reservation_id))
                    });
                    if !ascending {
                        jobs.reverse();
                    }
                    let offset = if let Some(id) = after {
                        jobs.iter()
                            .position(|j| j.provider_id.as_deref() == Some(&id))
                            .ok_or_else(denied)?
                            + 1
                    } else {
                        0
                    };
                    Ok(jobs
                        .into_iter()
                        .skip(offset)
                        .take(limit.min(100) + 1)
                        .cloned()
                        .collect())
                }
                VideoAction::Inspect { reservation } => Ok(vec![
                    self.video_jobs
                        .get(&reservation)
                        .ok_or_else(denied)?
                        .clone(),
                ]),
                VideoAction::Observe {
                    reservation,
                    result,
                } => {
                    let job = self
                        .video_jobs
                        .get(&reservation)
                        .ok_or_else(denied)?
                        .clone();
                    let charge = job.quote.charge(&result)?;
                    Ok(vec![self.video_update(
                        &job,
                        Some(result.id().into()),
                        result.state,
                        charge,
                        None,
                        Some(result),
                        grants,
                    )?])
                }
                VideoAction::Reject { reservation } => {
                    let job = self
                        .video_jobs
                        .get(&reservation)
                        .ok_or_else(denied)?
                        .clone();
                    let charge = job.quote.refund_rejected.then_some(0);
                    Ok(vec![self.video_update(
                        &job,
                        None,
                        VideoState::Failed,
                        charge,
                        None,
                        None,
                        grants,
                    )?])
                }
                VideoAction::Deleted { reservation } => {
                    let job = self
                        .video_jobs
                        .get(&reservation)
                        .ok_or_else(denied)?
                        .clone();
                    if job.charge_peta.is_none() {
                        return Err(conflict());
                    }
                    if !job.deleted {
                        self.append(&Event::Video {
                            change: Box::new(VideoEvent::Deleted {
                                reservation: reservation.clone(),
                            }),
                        })?;
                        self.file.sync_all()?;
                    }
                    Ok(vec![self.video_jobs[&reservation].clone()])
                }
                VideoAction::Reconcile {
                    reservation,
                    charge,
                    evidence,
                } => {
                    let job = self
                        .video_jobs
                        .get(&reservation)
                        .ok_or_else(denied)?
                        .clone();
                    let amount = charge.parse::<u128>().map_err(|_| conflict())?;
                    Ok(vec![self.video_update(
                        &job,
                        job.provider_id.clone(),
                        job.state,
                        Some(amount),
                        Some(evidence),
                        None,
                        grants,
                    )?])
                }
            }
        })();
        if new_slot {
            s.pending.fetch_sub(1, Release);
        }
        let fatal = matches!(
            &result,
            Err(Error::Io(_) | Error::Config(_) | Error::CompatJson(_))
        );
        if was_unsettled
            && result
                .as_ref()
                .is_ok_and(|jobs| jobs.iter().any(|j| j.charge_peta.is_some()))
        {
            s.video_unsettled.fetch_sub(1, Relaxed);
            s.video_settled.fetch_add(1, Relaxed);
        }
        let _ = reply.send(result);
        if fatal {
            s.healthy.store(false, Release);
            return Err(Error::Busy);
        }
        Ok(())
    }
}
