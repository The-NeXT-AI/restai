//! OpenAI primary Live socket. Session duration is independent of Realtime tokens.
use super::*;
use crate::json::Ref;

#[derive(PartialEq, Eq)]
enum State {
    New,
    Starting,
    Active(String),
    Closing(String),
}

pub(super) struct Session<'a> {
    state: State,
    parent: Option<String>,
    replay: bool,
    model: &'a str,
    public_model: &'a str,
    shared_key: bool,
}

impl<'a> Session<'a> {
    pub(super) fn new(model: &'a str, public_model: &'a str, shared_key: bool) -> Self {
        Self {
            state: State::New,
            parent: None,
            replay: false,
            model,
            public_model,
            shared_key,
        }
    }

    /// Only a host-pinned upstream path or a BYOK route may select an existing session.
    pub(super) fn for_path(mut self, path: &str) -> Result<Self> {
        let Some((_, suffix)) = path.rsplit_once("/sessions/") else {
            return Ok(self);
        };
        let Some((id, action @ ("attach" | "fork"))) = suffix.split_once('/') else {
            return Ok(self);
        };
        if self.shared_key
            || id.is_empty()
            || id.len() > 512
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err(invalid(
                "Live attach and fork require a host-authorized source session",
            ));
        }
        if action == "attach" {
            self.state = State::Active(id.into());
            self.replay = true;
        } else {
            self.parent = Some(id.into());
        }
        Ok(self)
    }

    fn client(&mut self, event: &mut Value) -> Result<()> {
        let kind = event_type(Ref::Compat(event))?;
        match (&self.state, kind) {
            (State::New, "session.start") if self.parent.is_some() => {
                if !event["session"].is_object() || event["session"].get("model").is_some() {
                    return Err(invalid(
                        "Live fork requires session overrides without a model",
                    ));
                }
                self.state = State::Starting;
            }
            (State::New, "session.start") => {
                let session = &mut event["session"];
                match session["model"].as_str() {
                    Some(name) if name == self.model => {}
                    Some(name) if name == self.public_model => session["model"] = self.model.into(),
                    _ => {
                        return Err(invalid(
                            "Live session.start must select the authorized model",
                        ));
                    }
                }
                self.check_shared(Ref::Compat(event))?;
                self.state = State::Starting;
            }
            (State::New, _) => return Err(invalid("send Live session.start first")),
            (_, "session.start") => return Err(invalid("Live connection already started")),
            (State::Starting, _) => return Err(invalid("wait for Live session.started")),
            (State::Closing(_), _) => return Err(invalid("Live session is closing")),
            (State::Active(_), "session.update") if event["session"].get("model").is_some() => {
                return Err(invalid("Live session model is immutable"));
            }
            (State::Active(id), "session.close") => self.state = State::Closing(id.clone()),
            (State::Active(_), _) => self.check_shared(Ref::Compat(event))?,
        }
        Ok(())
    }

    fn check_shared(&self, event: Ref<'_>) -> Result<()> {
        if self.shared_key {
            let session = event.at("session");
            if session.at("store").as_bool() == Some(true) {
                return Err(invalid(
                    "shared Live sessions cannot request provider storage",
                ));
            }
            for value in [
                session,
                session.at("delegation").at("responses"),
                event.at("item"),
                event.at("decision"),
            ] {
                crate::protocol::media::reject_shared_references(value)?;
            }
        }
        Ok(())
    }

    fn server(&mut self, event: Ref<'_>) -> Result<bool> {
        let session = event.at("session");
        match event_type(event)? {
            "session.started" => {
                let id = session
                    .at("id")
                    .as_str()
                    .filter(|id| !id.is_empty() && id.len() <= 512);
                let model = session.at("model").as_str();
                if self.replay
                    && matches!(&self.state, State::Active(active) | State::Closing(active)
                    if Some(active.as_str()) == id)
                    && model.is_none_or(|m| m == self.model)
                {
                    self.replay = false;
                    return Ok(false);
                }
                if self.state != State::Starting
                    || model.is_some_and(|m| m != self.model)
                    || (model.is_none() && self.parent.is_none())
                    || self.parent.as_deref().is_some_and(|p| Some(p) == id)
                {
                    return Err(Error::Protocol("unexpected Live session.started".into()));
                }
                self.state = State::Active(
                    id.ok_or_else(|| {
                        Error::Protocol("Live session.started lacks a session ID".into())
                    })?
                    .into(),
                );
            }
            "session.closed" => {
                let (State::Active(id) | State::Closing(id)) = &self.state else {
                    return Err(Error::Protocol("unexpected Live session.closed".into()));
                };
                if session.at("id").as_str() != Some(id)
                    || !event
                        .at("usage")
                        .at("seconds")
                        .as_f64()
                        .is_some_and(|n| n.is_finite() && n >= 0.0)
                {
                    return Err(Error::Protocol(
                        "Live session.closed lacks matching final usage".into(),
                    ));
                }
                return Ok(true);
            }
            // An error can reject one command while the provider keeps the session open.
            _ => {}
        }
        Ok(false)
    }
}

fn invalid(reason: &str) -> Error {
    Error::Invalid(reason.into())
}

fn event_type<'a>(event: Ref<'a>) -> Result<&'a str> {
    let object = event
        .as_object()
        .ok_or_else(|| invalid("Live event must be a JSON object"))?;
    let mut kinds = object
        .iter()
        .filter_map(|(key, value)| (key == "type").then_some(value));
    let kind = kinds
        .next()
        .and_then(Ref::as_str)
        .filter(|name| !name.is_empty());
    if kinds.next().is_some() {
        return Err(invalid("duplicate Live event type"));
    }
    kind.ok_or_else(|| invalid("Live event must specify a type"))
}

fn control(event: &Value) -> bool {
    matches!(
        event["type"].as_str(),
        Some("session.started" | "session.closed" | "session.usage.updated")
    )
}

struct Traffic {
    messages: u64,
    bytes: u64,
}

impl Traffic {
    fn charge(&mut self, size: usize) -> Result<()> {
        self.messages = self
            .messages
            .checked_sub(1)
            .ok_or(Error::Limit("Live session messages"))?;
        self.bytes = self
            .bytes
            .checked_sub(size as u64)
            .ok_or(Error::Limit("Live session bytes"))?;
        Ok(())
    }
}

async fn write<S>(
    socket: &mut WebSocketStream<S>,
    message: Message,
    deadline: Instant,
    traffic: &mut Traffic,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    traffic.charge(message.len())?;
    tokio::time::timeout_at(deadline, socket.send(message))
        .await
        .map_err(|_| Error::Timeout("Live WebSocket write"))?
        .map_err(|_| ws_error())
}

pub(super) async fn relay<D, U>(
    mut down: WebSocketStream<D>,
    mut up: WebSocketStream<U>,
    config: &Config,
    stop: &tokio_util::sync::CancellationToken,
    hooks: &mut Hooks,
    mut session: Session<'_>,
) -> Result<bool>
where
    D: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    U: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let idle = Duration::from_secs(config.stream_idle_timeout_secs);
    let write_timeout = Duration::from_secs(config.downstream_write_timeout_secs);
    let mut last_progress = Instant::now();
    let lifetime = last_progress + Duration::from_secs(config.max_stream_secs);
    let startup = last_progress + Duration::from_secs(config.upstream_header_timeout_secs);
    let mut traffic = Traffic {
        messages: config.websocket.max_session_messages,
        bytes: config.websocket.max_session_bytes,
    };
    let forward = async {
        loop {
            let mut deadline = lifetime.min(last_progress + idle);
            if matches!(session.state, State::New | State::Starting) {
                deadline = deadline.min(startup);
            }
            if Instant::now() >= deadline {
                return Err(Error::Timeout("Live WebSocket session"));
            }
            let (client, message) = tokio::select! {
                _ = tokio::time::sleep_until(deadline) => return Err(Error::Timeout("Live WebSocket session")),
                message = down.next() => (true, message),
                message = up.next() => (false, message),
            };
            let Some(message) = message else {
                return Ok(false);
            };
            let message = message.map_err(|_| ws_error())?;
            let send_by = deadline.min(Instant::now() + write_timeout);
            match message {
                Message::Close(_) => return Ok(false),
                Message::Ping(_) | Message::Pong(_) => {
                    let flushed = if client {
                        tokio::time::timeout_at(send_by, down.flush()).await
                    } else {
                        tokio::time::timeout_at(send_by, up.flush()).await
                    };
                    flushed
                        .map_err(|_| Error::Timeout("Live WebSocket control write"))?
                        .map_err(|_| ws_error())?;
                    continue;
                }
                _ => {}
            }
            let bytes = match &message {
                Message::Text(text) => text.as_bytes(),
                Message::Binary(bytes) if !client => bytes.as_ref(),
                _ => return Err(invalid("Live audio must be sent as base64 in JSON events")),
            };
            traffic.charge(bytes.len())?;
            last_progress = Instant::now();
            if client {
                let value = crate::json::with_slice(bytes, |event| {
                    let kind = event_type(event)?;
                    // Audio frames have no model or resource fields and can use the original wire bytes.
                    let raw_audio = hooks.empty()
                        && matches!(session.state, State::Active(_))
                        && kind == "session.input_audio.append"
                        && event.as_object().is_some_and(|object| {
                            object
                                .iter()
                                .all(|(key, _)| matches!(key, "type" | "event_id" | "audio"))
                        });
                    Ok((!raw_audio).then(|| event.to_owned()))
                })?;
                if let Some(value) = value {
                    let events = if hooks.empty() {
                        vec![value]
                    } else {
                        tokio::time::timeout_at(
                            send_by,
                            hooks.message(
                                WebSocketDirection::Client,
                                value,
                                config.max_event_bytes,
                            ),
                        )
                        .await
                        .map_err(|_| Error::Timeout("Live WebSocket client hook"))??
                    };
                    for mut event in events {
                        session.client(&mut event)?;
                        let output = crate::json::to_string(&event)?;
                        if output.len() > config.max_event_bytes {
                            return Err(Error::Limit("Live transformed event"));
                        }
                        write(&mut up, Message::Text(output.into()), send_by, &mut traffic).await?;
                    }
                } else {
                    write(&mut up, message, send_by, &mut traffic).await?;
                }
            } else {
                let (ended, value) = crate::json::with_slice(bytes, |event| {
                    Ok((
                        session.server(event)?,
                        (!hooks.empty()).then(|| event.to_owned()),
                    ))
                })?;
                if let Some(value) = value {
                    let events = tokio::time::timeout_at(
                        send_by,
                        hooks.message(
                            WebSocketDirection::Upstream,
                            value.clone(),
                            config.max_event_bytes,
                        ),
                    )
                    .await
                    .map_err(|_| Error::Timeout("Live WebSocket upstream hook"))??;
                    if (control(&value) || events.iter().any(control))
                        && events.as_slice() != std::slice::from_ref(&value)
                    {
                        return Err(Error::Plugin(
                            "Live WebSocket lifecycle and usage events must be preserved".into(),
                        ));
                    }
                    for event in events {
                        write(
                            &mut down,
                            Message::Text(crate::json::to_string(&event)?.into()),
                            send_by,
                            &mut traffic,
                        )
                        .await?;
                    }
                } else {
                    write(&mut down, message, send_by, &mut traffic).await?;
                }
                if ended {
                    return Ok(true);
                }
            }
        }
    };
    let result = tokio::select! {
        biased;
        _ = stop.cancelled() => Ok(false),
        result = forward => result,
    };
    let close = CloseFrame {
        code: match result {
            Ok(true) => CloseCode::Normal,
            Ok(false) => CloseCode::Away,
            Err(_) => CloseCode::Policy,
        },
        reason: if matches!(result, Ok(true)) {
            "Live session closed"
        } else {
            "Live session incomplete"
        }
        .into(),
    };
    let _ = timeout(Duration::from_millis(100), async {
        tokio::join!(down.close(Some(close.clone())), up.close(Some(close)))
    })
    .await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn attach_replays_matching_session_and_fork_inherits_model() {
        let attach = "/v1/live/sessions/live_a/attach";
        assert!(Session::new("m", "m", true).for_path(attach).is_err());
        let mut side = Session::new("m", "m", false).for_path(attach).unwrap();
        side.client(&mut json!({"type":"session.update","session":{}}))
            .unwrap();
        assert!(
            side.client(&mut json!({"type":"session.start","session":{"model":"m"}}))
                .is_err()
        );
        let replay = json!({"type":"session.started","session":{"id":"live_a"}});
        assert!(!side.server(Ref::Compat(&replay)).unwrap());
        assert!(side.server(Ref::Compat(&replay)).is_err());
        let mut fork = Session::new("m", "m", false)
            .for_path("/v1/live/sessions/live_a/fork")
            .unwrap();
        assert!(
            fork.client(&mut json!({"type":"session.start","session":{"model":"m"}}))
                .is_err()
        );
        fork.client(&mut json!({"type":"session.start","session":{}}))
            .unwrap();
        assert!(fork.server(Ref::Compat(&replay)).is_err());
        assert!(
            !fork
                .server(Ref::Compat(
                    &json!({"type":"session.started","session":{"id":"live_b"}})
                ))
                .unwrap()
        );
    }

    #[test]
    fn live_requires_an_authorized_start_and_matching_terminal_usage() {
        let mut live = Session::new("upstream", "provider/alias", true);
        assert!(
            live.client(&mut json!({"type":"session.input_audio.append"}))
                .is_err()
        );
        assert!(
            live.client(&mut json!({"type":"session.start","session":{"model":"other"}}))
                .is_err()
        );
        assert!(live.client(&mut json!({"type":"session.start","session":{"model":"upstream","delegation":{"responses":{"tools":[{"file_ids":["foreign"]}]}}}})).is_err());
        let mut start = json!({"type":"session.start","session":{"model":"provider/alias"}});
        live.client(&mut start).unwrap();
        assert_eq!(start["session"]["model"], "upstream");
        assert!(live.client(&mut start).is_err());
        assert!(
            live.client(&mut json!({"type":"session.input_audio.append"}))
                .is_err()
        );
        assert!(
            !live
                .server(Ref::Compat(
                    &json!({"type":"session.started","session":{"id":"live_1","model":"upstream"}})
                ))
                .unwrap()
        );
        assert!(
            live.client(&mut json!({"type":"session.update","session":{"model":"other"}}))
                .is_err()
        );
        live.client(&mut json!({"type":"session.close"})).unwrap();
        assert!(live.server(Ref::Compat(&json!({"type":"session.closed","session":{"id":"live_other"},"usage":{"seconds":1.5}}))).is_err());
        assert!(
            live.server(Ref::Compat(
                &json!({"type":"session.closed","session":{"id":"live_1"}})
            ))
            .is_err()
        );
        assert!(
            live.server(Ref::Compat(
                &json!({"type":"session.closed","session":{"id":"live_1"},"usage":{"seconds":1.5}})
            ))
            .unwrap()
        );
    }
}
