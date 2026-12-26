//! Short-lived replay of Gemini's provider state through protocols without a signature field.
use crate::{
    Error, Result,
    protocol::{Completion, Content, Delta, GenerateRequest, StreamDecoder},
    sse::Event,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const PREFIX: &str = "call_restai_gemini_";
const REPLAY_AGE: Duration = Duration::from_secs(60 * 60);
const MAX_ENTRIES: usize = 2048;
const MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct History {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    order: VecDeque<String>,
    entries: HashMap<String, Entry>,
    bytes: usize,
}

struct Entry {
    expires: Instant,
    scope: [u8; 32],
    name: String,
    arguments: [u8; 32],
    signature: String,
}

impl State {
    fn evict(&mut self) {
        if let Some(id) = self.order.pop_front()
            && let Some(entry) = self.entries.remove(&id)
        {
            self.bytes -= entry.signature.len() + entry.name.len();
        }
    }
}

fn finish_digest(context: digest::Context) -> [u8; 32] {
    let mut out = [0; 32];
    out.copy_from_slice(context.finish().as_ref());
    out
}

fn update(context: &mut digest::Context, value: &[u8]) {
    context.update(&value.len().to_be_bytes());
    context.update(value);
}

pub(super) fn request_identity(headers: &http::HeaderMap) -> [u8; 32] {
    let mut context = digest::Context::new(&digest::SHA256);
    for name in ["authorization", "x-api-key", "x-goog-api-key", "api-key"] {
        update(&mut context, name.as_bytes());
        for value in headers.get_all(name) {
            update(&mut context, value.as_bytes());
        }
    }
    finish_digest(context)
}

#[derive(Clone)]
pub(super) struct Session {
    history: Arc<History>,
    origin: [u8; 32],
}

impl Session {
    pub(super) fn new(
        history: Arc<History>,
        route: &str,
        upstream: &str,
        credential: &[u8; 32],
        upstream_headers: &http::HeaderMap,
    ) -> Self {
        let mut context = digest::Context::new(&digest::SHA256);
        update(&mut context, route.as_bytes());
        update(&mut context, upstream.as_bytes());
        update(&mut context, credential);
        update(&mut context, &request_identity(upstream_headers));
        Self {
            history,
            origin: finish_digest(context),
        }
    }

    pub(super) fn scope(&self, model: &str) -> [u8; 32] {
        let mut context = digest::Context::new(&digest::SHA256);
        update(&mut context, &self.origin);
        update(&mut context, model.as_bytes());
        finish_digest(context)
    }

    pub(super) fn restore(&self, request: &mut GenerateRequest) -> Result<()> {
        let scope = self.scope(&request.model);
        for message in &mut request.messages {
            for part in &mut message.content {
                let Content::ToolCall {
                    id,
                    name,
                    arguments,
                    thought_signature,
                } = part
                else {
                    continue;
                };
                if !id.starts_with(PREFIX) || thought_signature.is_some() {
                    continue;
                }
                let encoded = crate::json::to_vec(arguments)?;
                let fingerprint = digest::digest(&digest::SHA256, &encoded);
                let state = self.history.state.lock().map_err(|_| Error::Busy)?;
                if let Some(entry) = state.entries.get(id).filter(|entry| {
                    entry.scope == scope
                        && entry.name == *name
                        && entry.expires > Instant::now()
                        && entry.arguments.as_slice() == fingerprint.as_ref()
                }) {
                    *thought_signature = Some(entry.signature.clone());
                }
            }
        }
        Ok(())
    }

    fn remember(
        &self,
        scope: [u8; 32],
        name: &str,
        arguments: &serde_json::Value,
        signature: &str,
    ) -> Result<String> {
        let mut random = [0u8; 18];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| Error::Protocol("cannot allocate a Gemini tool identifier".into()))?;
        let id = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(random));
        let mut arguments_digest = digest::Context::new(&digest::SHA256);
        arguments_digest.update(&crate::json::to_vec(arguments)?);
        let now = Instant::now();
        let mut state = self.history.state.lock().map_err(|_| Error::Busy)?;
        let weight = name.len() + signature.len();
        while state
            .order
            .front()
            .is_some_and(|id| state.entries[id].expires <= now)
            || state.entries.len() >= MAX_ENTRIES
            || state.bytes + weight > MAX_BYTES
        {
            state.evict();
        }
        state.bytes += weight;
        state.order.push_back(id.clone());
        state.entries.insert(
            id.clone(),
            Entry {
                expires: now + REPLAY_AGE,
                scope,
                name: name.to_owned(),
                arguments: finish_digest(arguments_digest),
                signature: signature.to_owned(),
            },
        );
        Ok(id)
    }

    pub(super) fn complete(&self, scope: [u8; 32], completion: &mut Completion) -> Result<()> {
        for part in &mut completion.content {
            if let Content::ToolCall {
                id,
                name,
                arguments,
                thought_signature: Some(signature),
            } = part
            {
                *id = self.remember(scope, name, arguments, signature)?;
            }
        }
        Ok(())
    }
}

/// GenerateContent delivers each function call's complete argument object in one frame.
pub(super) struct Decoder {
    pub upstream: Box<dyn StreamDecoder>,
    pub session: Session,
    pub scope: [u8; 32],
}

impl Decoder {
    fn remember(&self, deltas: &mut [Delta]) -> Result<()> {
        for i in 0..deltas.len() {
            let (prefix, following) = deltas.split_at_mut(i + 1);
            if let Delta::ToolStart {
                index,
                id,
                name,
                thought_signature: Some(signature),
            } = &mut prefix[i]
            {
                let args = following
                    .iter()
                    .find_map(|delta| match delta {
                        Delta::ToolArguments { index: other, json } if index == other => Some(json),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        Error::Protocol("signed Gemini function call missing arguments".into())
                    })?;
                *id = self.session.remember(
                    self.scope,
                    name,
                    &crate::json::from_str(args)?,
                    signature,
                )?;
            }
        }
        Ok(())
    }
}

impl StreamDecoder for Decoder {
    fn decode(&mut self, event: Event) -> Result<Vec<Delta>> {
        let mut deltas = self.upstream.decode(event)?;
        self.remember(&mut deltas)?;
        Ok(deltas)
    }
    fn finish(&mut self) -> Result<Vec<Delta>> {
        let mut deltas = self.upstream.finish()?;
        self.remember(&mut deltas)?;
        Ok(deltas)
    }
    fn enable_content_observation(&mut self) {
        self.upstream.enable_content_observation();
    }
    fn has_content(&self) -> bool {
        self.upstream.has_content()
    }
    fn enable_usage_observation(&mut self) -> bool {
        self.upstream.enable_usage_observation()
    }
    fn take_usage_observation(&mut self) -> Option<(&crate::billing::BillingRecord, Result<bool>)> {
        self.upstream.take_usage_observation()
    }
    fn enable_billing(&mut self) -> bool {
        self.upstream.enable_billing()
    }
    fn billing(&self) -> Option<&crate::billing::BillingRecord> {
        self.upstream.billing()
    }
    fn billing_complete(&self) -> bool {
        self.upstream.billing_complete()
    }
    fn is_complete(&self) -> bool {
        self.upstream.is_complete()
    }
}
