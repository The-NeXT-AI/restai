use super::*;
use crate::buffer::BufferChain;
use http::Response;
use ring::rand::{SecureRandom, SystemRandom};

const RETRY_WINDOW: Duration = Duration::from_secs(8);

fn share_request(body: &BufferChain) -> BufferChain {
    let mut shared = BufferChain::default();
    for segment in body.shared_segments() {
        shared.push(segment);
    }
    shared
}

fn retry_delay(retries: u8, minimum: Duration) -> Duration {
    let backoff = Duration::from_secs(1 << retries.min(2));
    let mut random = [0; 2];
    let _ = SystemRandom::new().fill(&mut random);
    let jitter = Duration::from_millis(u64::from(u16::from_le_bytes(random) % 251));
    backoff.max(minimum).saturating_add(jitter)
}

struct RateLimitedReply {
    response: Response<WireBody>,
    retry_after: Duration,
    received: Instant,
}

impl RateLimitedReply {
    fn new(response: Response<WireBody>, retry_after: Duration) -> Self {
        Self {
            response,
            retry_after,
            received: Instant::now(),
        }
    }

    fn into_response(mut self) -> Response<WireBody> {
        let remaining = self.retry_after.saturating_sub(self.received.elapsed());
        let seconds = remaining
            .as_secs()
            .saturating_add(u64::from(remaining.subsec_nanos() != 0));
        self.response
            .headers_mut()
            .insert(header::RETRY_AFTER, seconds.into());
        self.response
    }
}

pub(super) struct Dispatch<'a> {
    pub peer_permit: Option<Box<federation::Permit>>,
    pub route: &'a PreparedRoute,
    pub exchange: Option<&'a http_policy::Exchange<'a>>,
    pub client_headers: Option<&'a http::HeaderMap>,
    pub model: &'a str,
    pub stream: bool,
    pub chain: BufferChain,
    pub request_owner: Option<PooledBytes>,
    pub request_budget: BodyLease,
    pub http: http_policy::RequestChanges,
    pub max_retries: u8,
    pub routing: Option<SelectedRoute>,
}

#[derive(Clone, Copy)]
pub(super) struct SelectedRoute {
    pub entry: usize,
    pub target: usize,
    pub output_cap: Option<u64>,
}

pub(super) enum Outcome {
    Accepted(transport::UpstreamResponse, Option<usize>),
    Rejected(Response<WireBody>),
}

impl PreparedGateway {
    pub(super) async fn dispatch_inference(
        &self,
        dispatch: Dispatch<'_>,
        life: &mut Lifecycle,
    ) -> Result<Outcome> {
        let Dispatch {
            mut peer_permit,
            route,
            exchange,
            client_headers,
            model,
            stream,
            chain,
            request_owner,
            request_budget,
            http,
            max_retries,
            routing,
        } = dispatch;
        let mut request_owner = request_owner;
        let mut request_budget = Some(request_budget);
        let mut route = route;
        let mut winner = None;
        let mut retry_permit = None;
        let protocol = &route.config.upstream_protocol;
        let header_deadline =
            Instant::now() + Duration::from_secs(self.config.upstream_header_timeout_secs);
        let mut deadline = header_deadline;
        let mut retries = 0;
        let mut upstream_body = Some(chain);
        let mut request_changes = Some(http);
        let mut last_limit: Option<RateLimitedReply> = None;
        // Host-selected key chains are bounded by the original ordered
        // subset. They cannot combine with a second retry budget or move a
        // ticket, signature, or encoded body to a different endpoint.
        let rotation = life
            .credentials
            .as_ref()
            .filter(|c| c.rotate && c.deployments.len() > 1);
        if rotation.is_some()
            && (routing.is_none()
                || max_retries != 0
                || life.access.is_some()
                || life.byok.is_some()
                || route.byok
                || route.config.api_key_env.is_none()
                || route.peer_provider.is_some()
                || route.portal_channel.is_some()
                || life.schedule.is_some()
                || route
                    .http_policy
                    .as_ref()
                    .is_some_and(|p| !p.allow_deployment_replay()))
        {
            return Err(Error::Invalid(
                "credential rotation requires replay-safe static routing".into(),
            ));
        }
        loop {
            if retries > 0 && Instant::now() >= deadline {
                life.ctx.state.advance(Phase::Failed)?;
                return Ok(Outcome::Rejected(
                    last_limit.take().expect("saved 429").into_response(),
                ));
            }
            let remaining = rotation
                .zip(life.deployment.as_ref())
                .and_then(|(chain, current)| {
                    let id = current.id();
                    let at = chain.deployments.iter().position(|d| d == id.as_ref())?;
                    let rest = &chain.deployments[at + 1..];
                    (!rest.is_empty()).then_some(rest)
                });
            let retain = remaining.is_some() || retries < max_retries;
            let body = if retain {
                share_request(upstream_body.as_ref().expect("buffered request"))
            } else {
                upstream_body.take().expect("buffered request")
            };
            let http = if retain {
                request_changes.as_ref().expect("request headers").clone()
            } else {
                request_changes.take().expect("request headers")
            };
            if route.peer_provider.is_none()
                && let Some(d) = &mut life.deployment
            {
                d.dispatched();
            }
            if let Some(schedule) = &mut life.schedule {
                schedule.dispatched();
            }
            let correlation = life.access.as_ref().and_then(|a| a.correlation());
            let observer = exchange.and_then(|policy| policy.observer(&body));
            let outcome = self
                .send_inference(
                    InferenceTarget {
                        client_headers,
                        peer_permit: peer_permit.take(),
                        deployment: life.deployment.as_mut(),
                        route,
                        credential: life.byok_active.then_some(life.byok.as_ref()).flatten(),
                        http,
                        header_timeout: deadline.saturating_duration_since(Instant::now()),
                    },
                    body,
                    stream,
                    life.observation.as_mut(),
                    correlation,
                    life.access.as_mut(),
                )
                .await;
            if life.credentials.is_some()
                && let (Some(trace), Some(lease)) = (&life.credential_attempts, &life.deployment)
            {
                trace.push(lease.id(), outcome.as_ref().ok().map(|r| r.status()));
            }
            drop(retry_permit.take());
            let mut response = match outcome {
                Ok(response) => response,
                Err(Error::Timeout(_)) if last_limit.is_some() => {
                    life.ctx.state.advance(Phase::Failed)?;
                    return Ok(Outcome::Rejected(
                        last_limit.take().expect("saved 429").into_response(),
                    ));
                }
                Err(error) => return Err(error),
            };
            if let Some(mut observer) = observer {
                observer.headers(response.status(), response.headers());
                response.observer = Some(observer);
            }
            drop(last_limit.take());
            if !retain {
                drop(request_owner.take());
                drop(request_budget.take());
            }
            if let Some(t) = &mut life.access {
                t.upstream_headers(response.headers());
            }
            if let Some(o) = &mut life.observation {
                o.report.status = if response.status().is_success() {
                    200
                } else {
                    response.status().as_u16()
                };
                o.headers(
                    response
                        .headers()
                        .get("x-request-id")
                        .or_else(|| response.headers().get("request-id")),
                );
            }
            if response.status().is_success() {
                return Ok(Outcome::Accepted(response, winner));
            }

            let rotate = matches!(response.status().as_u16(), 401 | 403 | 429 | 500..=599);
            let received = Instant::now();
            let retry_after = response.headers().get(header::RETRY_AFTER);
            let provider_delay = crate::config::inference_retry::retry_after(retry_after);
            if let Some(d) = &mut life.deployment {
                if life.credentials.is_some()
                    && matches!(response.status().as_u16(), 401 | 403)
                    && route
                        .http_policy
                        .as_ref()
                        .is_some_and(|p| p.credential_auth_failures())
                {
                    d.credential_rejected();
                } else {
                    d.rejected(response.status(), retry_after);
                }
            }
            let changes = exchange
                .as_ref()
                .map(|exchange| exchange.response(response.status(), response.headers()))
                .unwrap_or_default();
            // Error bodies may be drained independently of Lifecycle.
            #[cfg(feature = "otel")]
            let response = {
                let mut response = response;
                if let Some(o) = &mut life.observation
                    && o.promote_owned()
                {
                    response = response.with_observation(o.otel.as_ref().and_then(|r| r.current()));
                }
                response
            };
            let (reply, temporary) = self
                .upstream_error_with_retry(
                    response,
                    route,
                    life.byok.as_ref(),
                    route.client.as_ref(),
                    changes,
                    client_headers,
                )
                .await;
            if let Some(run) = &mut life.schedule {
                run.end_attempt(if temporary {
                    "temporary_429"
                } else {
                    "rejected"
                });
            }
            if temporary && let Some(d) = &mut life.deployment {
                d.mark_temporary();
            }
            if rotate
                && let (Some(ids), Some(selected)) = (remaining, routing)
                && Instant::now() < deadline
            {
                if temporary && let Some(d) = &mut life.deployment {
                    d.complete_rate_limit_rejection();
                }
                drop(life.deployment.take());
                drop(life._scopes.pop().expect("upstream origin permit"));
                let next = self
                    .routing
                    .resolve_request(
                        crate::routing::RoutingRequest {
                            index: selected.entry,
                            model,
                            output_cap: selected.output_cap,
                            order: Some(ids),
                            ..Default::default()
                        },
                        |i| {
                            let other = &self.routes[i];
                            !other.byok
                                && other.peer_provider.is_none()
                                && other.portal_channel.is_none()
                                && other.config.api_key_env.is_some()
                                && other.urls == route.urls
                                && other.config.upstream_protocol == route.config.upstream_protocol
                                && other.effective_model == route.effective_model
                                && other.metering_model == route.metering_model
                        },
                        |i| match self.routes[i]
                            .upstream_admission
                            .acquire(self.upstream_limit)
                        {
                            Ok(p) => Ok(Some(p)),
                            Err(Error::Busy) => Ok(None),
                            Err(e) => Err(e),
                        },
                    )
                    .await;
                if let Ok((mut selection, permit)) = next {
                    route = &self.routes[selection.route];
                    selection.lease.reserve_tokens(
                        upstream_body.as_ref().expect("retained request"),
                        route.upstream.as_ref(),
                        route.effective_model.as_deref().unwrap_or(model),
                        stream,
                    )?;
                    winner = Some(selection.route);
                    if let Some(o) = &mut life.observation {
                        o.report.deployment = Some(selection.lease.id());
                        o.report.upstream_request_id = None;
                    }
                    life._scopes.push(permit);
                    life.deployment = Some(selection.lease);
                    continue;
                }
            }
            if !temporary || max_retries == 0 {
                life.ctx.state.advance(Phase::Failed)?;
                return Ok(Outcome::Rejected(reply));
            }

            let cooldown = life
                .deployment
                .as_mut()
                .map(|lease| lease.complete_rate_limit_rejection())
                .unwrap_or_default();
            // Finish this attempt before waiting or returning a final rate limit.
            drop(life.deployment.take());
            let origin = life._scopes.pop().expect("upstream origin permit");
            drop(origin);
            let hint = provider_delay
                .unwrap_or_default()
                .saturating_sub(received.elapsed())
                .max(cooldown);
            let limited = RateLimitedReply::new(reply, hint);
            deadline = deadline.min(received + RETRY_WINDOW);
            let cross = life.schedule.as_ref().is_some_and(|s| s.cross());
            let wait = if cross {
                Duration::ZERO
            } else {
                retry_delay(retries, hint)
            };
            if retries >= max_retries || wait >= deadline.saturating_duration_since(Instant::now())
            {
                life.ctx.state.advance(Phase::Failed)?;
                return Ok(Outcome::Rejected(limited.into_response()));
            }
            let Ok(waiter) = self.resources.inference_retry_waiters.try_acquire() else {
                life.ctx.state.advance(Phase::Failed)?;
                return Ok(Outcome::Rejected(limited.into_response()));
            };
            if !cross {
                tokio::time::sleep(wait).await;
            }
            // Tiered retries consume the original validated plan, never re-run the plugin.
            if let (Some(selected), Some(run)) = (routing, life.schedule.as_mut()) {
                let eligible = |index: usize| {
                    let candidate = &self.routes[index];
                    // Only replay the already encoded request against the same native
                    // model and provider. Sales permits and supplier correlation are
                    // tied to the original channel until the attempt is finalized.
                    candidate.config.upstream_protocol == route.config.upstream_protocol
                        && candidate.effective_model == route.effective_model
                        && candidate.byok == route.byok
                        && candidate
                            .portal_channel
                            .as_ref()
                            .map(|c| (&c.provider, &c.model))
                            == route
                                .portal_channel
                                .as_ref()
                                .map(|c| (&c.provider, &c.model))
                        && candidate
                            .portal_channel
                            .as_ref()
                            .is_none_or(|channel| channel.available())
                        && life.access.as_ref().is_none_or(|a| {
                            a.allows_channel(candidate.authorization_model(model), candidate.byok)
                                && a.allows_provider(
                                    candidate.authorization_model(model),
                                    candidate.portal_channel.as_deref(),
                                )
                        })
                };
                let origin = |index: usize| match self.routes[index]
                    .upstream_admission
                    .acquire(self.upstream_limit)
                {
                    Ok(p) => Ok(Some(p)),
                    Err(Error::Busy) => Ok(None),
                    Err(e) => Err(e),
                };
                let admission = if Instant::now() >= deadline {
                    None
                } else if cross {
                    self.routing
                        .next_domain(
                            selected.entry,
                            model,
                            run,
                            selected.output_cap,
                            eligible,
                            origin,
                        )
                        .ok()
                } else {
                    self.routing
                        .admit_pinned(
                            selected.entry,
                            model,
                            selected.target,
                            selected.output_cap,
                            eligible,
                            origin,
                        )
                        .ok()
                };
                let Some((selection, permit)) = admission else {
                    life.ctx.state.advance(Phase::Failed)?;
                    return Ok(Outcome::Rejected(limited.into_response()));
                };
                route = &self.routes[selection.route];
                winner = Some(selection.route);
                if let Some(o) = &mut life.observation {
                    o.report.deployment = Some(selection.lease.id());
                    o.report.upstream_request_id = None;
                }
                life._scopes.push(permit);
                life.deployment = Some(selection.lease);
                retry_permit = Some(waiter);
            } else {
                // Legacy routing retains its existing binding and selection semantics.
                let acquire_origin = || route.upstream_admission.acquire(self.upstream_limit);
                let available = || {
                    route
                        .portal_channel
                        .as_ref()
                        .is_none_or(|channel| channel.available())
                        && life.access.as_ref().is_none_or(|access| {
                            access.allows_channel(route.authorization_model(model), route.byok)
                                && access.allows_provider(
                                    route.authorization_model(model),
                                    route.portal_channel.as_deref(),
                                )
                        })
                };
                let admission = if Instant::now() >= deadline || !available() {
                    None
                } else if let Some(selection) = routing {
                    tokio::time::timeout_at(
                        deadline,
                        self.routing.resolve(
                            selection.entry,
                            model,
                            selection.output_cap,
                            life.routing_identity,
                            life.manual_channel.as_deref(),
                            |candidate| candidate == selection.target && available(),
                            |_| match acquire_origin() {
                                Ok(origin) => Ok(Some(origin)),
                                Err(Error::Busy) => Ok(None),
                                Err(error) => Err(error),
                            },
                        ),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(|(selection, origin)| (Some(selection.lease), origin))
                } else {
                    acquire_origin().ok().map(|origin| (None, origin))
                };
                drop(waiter);
                let Some((deployment, origin)) = admission else {
                    life.ctx.state.advance(Phase::Failed)?;
                    return Ok(Outcome::Rejected(limited.into_response()));
                };
                life._scopes.push(origin);
                life.deployment = deployment;
            }
            if let Some(d) = &mut life.deployment {
                d.reserve_tokens(
                    upstream_body.as_ref().expect("buffered request"),
                    route.upstream.as_ref(),
                    route.effective_model.as_deref().unwrap_or(model),
                    stream,
                )?;
            }
            retries += 1;
            tracing::info!(
                request_id = life.ctx.id,
                retry = retries,
                protocol,
                delay_ms = wait.as_millis() as u64,
                "retrying temporary upstream rate limit"
            );
            last_limit = Some(limited);
        }
    }
}
