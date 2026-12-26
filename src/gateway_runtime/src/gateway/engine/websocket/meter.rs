//! Session accounting state. A terminal model response is not a socket EOF.
use crate::kernel::billing::realtime::Usage;
use crate::{
    Error, Result,
    protocol::realtime::{self, Protocol},
    websocket::ModelPolicy,
};
use serde_json::{Value, json};
use std::collections::HashMap;

pub(super) struct Meter {
    protocol: Protocol,
    model: String,
    pub(super) policy: Option<ModelPolicy>,
    strict: bool,
    tenant: bool,
    pub(super) usage: Usage,
    pub(super) completed: usize,
    started: usize,
    active: bool,
    active_output_cap: u64,
    session_output_cap: Option<u64>,
    dirty: bool,
    setup: bool,
    collecting: bool,
    uncertain: bool,
    ids: HashMap<String, Usage>,
    google_snapshot: Option<Usage>,
    google_ended: bool,
}
fn reject<T>(reason: &str) -> Result<T> {
    Err(Error::Unsupported(reason.into()))
}
impl Meter {
    pub(super) fn model_name(&self) -> &str {
        &self.model
    }
    pub(super) fn new(
        protocol: Protocol,
        model: &str,
        policy: Option<ModelPolicy>,
        strict: bool,
        tenant: bool,
    ) -> Self {
        Self {
            protocol,
            model: model.into(),
            policy,
            strict,
            tenant,
            usage: Usage::default(),
            completed: 0,
            started: 0,
            active: false,
            active_output_cap: 0,
            session_output_cap: None,
            dirty: false,
            setup: false,
            collecting: false,
            uncertain: false,
            ids: HashMap::new(),
            google_snapshot: None,
            google_ended: false,
        }
    }
    pub(super) fn complete(&self) -> bool {
        !self.active && !self.dirty && !self.uncertain
    }
    pub(super) fn poison(&mut self) {
        self.uncertain = true;
    }
    fn cap(&self) -> Result<u64> {
        self.policy
            .as_ref()
            .and_then(|p| {
                p.max_output_tokens
                    .checked_sub(self.usage.output.total().ok()?)
            })
            .filter(|n| *n > 0)
            .ok_or(Error::Limit("WebSocket output budget"))
    }
    fn limit(v: &mut Value, field: &str, cap: u64) -> Result<()> {
        let requested = match v.get(field) {
            None => cap,
            Some(n) if n.as_str() == Some("inf") => cap,
            Some(n) => n
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| Error::Invalid("output token limit must be positive".into()))?,
        };
        v[field] = json!(requested.min(cap));
        Ok(())
    }
    fn start(&mut self) -> Result<()> {
        if self.active {
            return reject("funded WebSocket supports one explicit response at a time");
        }
        let p = self.policy.as_ref().expect("strict policy");
        if self.started >= p.max_responses || self.usage.input.total()? >= p.max_input_tokens {
            return Err(Error::Limit("WebSocket response/input budget"));
        }
        self.active_output_cap = self.cap()?.min(self.session_output_cap.unwrap_or(u64::MAX));
        self.started += 1;
        self.active = true;
        self.dirty = false;
        Ok(())
    }
    fn functions_only(v: &Value) -> Result<()> {
        if let Some(tools) = v.get("tools") {
            for t in tools
                .as_array()
                .ok_or_else(|| Error::Invalid("tools must be an array".into()))?
            {
                if t["type"] != "function" {
                    return reject(
                        "hosted tools have separate fees and are not funded by WebSocket token pricing",
                    );
                }
            }
        }
        Ok(())
    }
    fn realtime_config(&self, session: &mut Value) -> Result<()> {
        if !session.is_object() {
            return reject("session must be an object");
        }
        if session
            .get("model")
            .is_some_and(|m| m.as_str() != Some(&self.model))
        {
            return reject("WebSocket model is fixed by route");
        }
        if session.get("type").is_some_and(|t| t != "realtime") {
            return reject("only token-billed realtime sessions are supported");
        }
        if !self.strict {
            return Ok(());
        }
        Self::functions_only(session)?;
        if session
            .pointer("/audio/input/transcription")
            .is_some_and(|v| !v.is_null())
            || session
                .get("input_audio_transcription")
                .is_some_and(|v| !v.is_null())
        {
            return reject(
                "input transcription has independent fees; configure a separately metered endpoint",
            );
        }
        session["type"] = json!("realtime");
        Self::limit(session, "max_output_tokens", self.cap()?)?;
        if session.get("audio").is_none() {
            session["audio"] = json!({});
        }
        if !session["audio"].is_object() {
            return reject("audio must be an object");
        }
        if session["audio"].get("input").is_none() {
            session["audio"]["input"] = json!({});
        }
        if !session["audio"]["input"].is_object() {
            return reject("audio.input must be an object");
        }
        session["audio"]["input"]["turn_detection"] = Value::Null;
        session["audio"]["input"]["transcription"] = Value::Null;
        if session.get("turn_detection").is_some() {
            return reject("legacy beta turn_detection is not supported; use GA audio.input");
        }
        Ok(())
    }
    pub(super) fn initial(&self) -> Result<Option<Value>> {
        if self.protocol != Protocol::OpenaiRealtime || !self.strict {
            return Ok(None);
        }
        let mut session = json!({"type":"realtime"});
        self.realtime_config(&mut session)?;
        Ok(Some(json!({"type":"session.update","session":session})))
    }
    pub(super) fn client(&mut self, v: &mut Value) -> Result<()> {
        if !v.is_object() {
            return reject("WebSocket event must be a JSON object");
        }
        if self.tenant {
            match self.protocol {
                Protocol::GeminiLive => {
                    if let Some(setup) = v.get("setup") {
                        crate::protocol::media::reject_shared_references(
                            crate::json::Ref::Compat(setup),
                        )?;
                    }
                    if let Some(turns) = v.pointer("/clientContent/turns") {
                        let wrapped = json!({"contents":turns});
                        crate::protocol::media::reject_shared_references(
                            crate::json::Ref::Compat(&wrapped),
                        )?;
                    }
                }
                Protocol::OpenaiRealtime => {
                    for key in ["item", "session", "response"] {
                        if let Some(value) = v.get(key) {
                            crate::protocol::media::reject_shared_references(
                                crate::json::Ref::Compat(value),
                            )?;
                        }
                    }
                }
                _ => {}
            }
        }
        match self.protocol {
            Protocol::GeminiLiveInteractions => {
                let Some(kind) = v["event_type"].as_str().filter(|s| !s.is_empty()) else {
                    return reject("missing Live Interactions event_type");
                };
                if self.strict {
                    return reject("Live Interactions requires host-managed usage");
                }
                if self.tenant {
                    crate::protocol::media::reject_shared_references(crate::json::Ref::Compat(v))?;
                }
                if v.get("previous_interaction_id").is_some()
                    || v.get("continuation_token").is_some()
                {
                    return reject("Live Interactions cannot inherit unverified state");
                }
                match (self.setup, kind) {
                    (false, "interaction.create")
                        if v["model"] == self.model && v["store"] == false => {}
                    (false, "interaction.connect")
                        if !self.tenant
                            && v.get("model").is_none()
                            && v["id"]
                                .as_str()
                                .is_some_and(|id| !id.trim().is_empty() && id.len() <= 512) => {}
                    (false, _) => {
                        return reject(
                            "expected authorized Live interaction.create or interaction.connect",
                        );
                    }
                    (true, "interaction.create" | "interaction.connect") => {
                        return reject("duplicate Live Interactions handshake");
                    }
                    (true, _) if v.get("model").is_some() || v.get("store").is_some() => {
                        return reject("Live Interactions model and storage are immutable");
                    }
                    (true, _) => {}
                }
                self.setup = true;
            }
            Protocol::OpenaiLive => unreachable!("GPT-Live has its own session relay"),
            Protocol::OpenaiRealtime => {
                let kind = v["type"]
                    .as_str()
                    .ok_or_else(|| Error::Invalid("missing event type".into()))?
                    .to_owned();
                if kind == "session.update" {
                    if self.strict
                        && v["session"].is_object()
                        && v["session"].get("max_output_tokens").is_none()
                        && let Some(cap) = self.session_output_cap
                    {
                        v["session"]["max_output_tokens"] = json!(cap);
                    }
                    self.realtime_config(&mut v["session"])?;
                    if self.strict {
                        self.session_output_cap = v["session"]["max_output_tokens"].as_u64();
                    }
                    return Ok(());
                }
                if kind == "response.create" && v.pointer("/response/model").is_some() {
                    return reject(
                        "response model override is not supported on fixed-model WS routes",
                    );
                }
                if !self.strict {
                    return Ok(());
                }
                match kind.as_str() {
                    "response.create" => {
                        if v.get("response").is_none() {
                            v["response"] = json!({});
                        }
                        if !v["response"].is_object() {
                            return reject("response must be an object");
                        }
                        Self::functions_only(&v["response"])?;
                        if v["response"].get("model").is_some() {
                            return reject("response model override is not supported");
                        }
                        if v["response"].get("max_output_tokens").is_none()
                            && let Some(cap) = self.session_output_cap
                        {
                            v["response"]["max_output_tokens"] = json!(cap);
                        }
                        Self::limit(&mut v["response"], "max_output_tokens", self.cap()?)?;
                        self.start()?;
                        self.active_output_cap = v["response"]["max_output_tokens"]
                            .as_u64()
                            .expect("clamped cap");
                    }
                    "response.cancel" | "conversation.item.truncate" => {}
                    "input_audio_buffer.append"
                    | "input_audio_buffer.commit"
                    | "input_audio_buffer.clear"
                    | "conversation.item.create"
                    | "conversation.item.delete"
                    | "conversation.item.retrieve" => {
                        if self.active {
                            return reject(
                                "cancel and await response.done before sending the next funded turn",
                            );
                        }
                        // Retrieving, deleting or clearing cannot make previously accepted audio unbilled.
                        if matches!(
                            kind.as_str(),
                            "input_audio_buffer.append"
                                | "input_audio_buffer.commit"
                                | "conversation.item.create"
                        ) {
                            self.dirty = true;
                        }
                    }
                    _ => return reject("unsupported funded Realtime client event"),
                }
            }
            Protocol::OpenaiResponsesWs => {
                if v["type"] != "response.create" {
                    return if self.strict || self.tenant {
                        reject(
                            "only explicit response.create is supported on this Responses WebSocket route",
                        )
                    } else {
                        Ok(())
                    };
                }
                if v.get("model")
                    .is_some_and(|m| m.as_str() != Some(&self.model))
                {
                    return reject("WebSocket model is fixed by route");
                }
                v["model"] = json!(self.model);
                if self.tenant {
                    if v.get("conversation").is_some_and(|x| !x.is_null()) {
                        return reject(
                            "external conversation IDs require tenant ownership authorization",
                        );
                    }
                    if v.get("previous_response_id").is_some_and(|x| {
                        !x.is_null() && x.as_str().is_none_or(|id| !self.ids.contains_key(id))
                    }) {
                        return reject("previous_response_id must belong to this connection");
                    }
                    let mut scan = v.clone();
                    scan.as_object_mut()
                        .expect("object")
                        .remove("previous_response_id");
                    crate::protocol::media::reject_shared_references(crate::json::Ref::Compat(
                        &scan,
                    ))?;
                    v["store"] = json!(false);
                }
                if !self.strict {
                    return Ok(());
                }
                for key in [
                    "stream_id",
                    "stream",
                    "background",
                    "service_tier",
                    "prompt",
                    "prompt_cache_retention",
                    "context_management",
                ] {
                    if v.get(key).is_some() {
                        return reject("unsupported funded Responses option/lane/service fee");
                    }
                }
                Self::functions_only(v)?;
                text_only(&v["input"])?;
                v["store"] = json!(false);
                Self::limit(v, "max_output_tokens", self.cap()?)?;
                self.start()?;
                self.active_output_cap = v["max_output_tokens"].as_u64().expect("clamped cap");
            }
            Protocol::GeminiLive => {
                if v.as_object().expect("object").len() != 1 {
                    return reject("Gemini client events must contain exactly one message type");
                }
                if v.get("setup").is_some() {
                    if self.setup {
                        return reject("Gemini setup is allowed only once");
                    }
                    self.setup = true;
                    let setup = &mut v["setup"];
                    if !setup.is_object() {
                        return reject("Gemini setup must be an object");
                    }
                    let expected = format!("models/{}", self.model.trim_start_matches("models/"));
                    if setup.get("model").is_some_and(|m| {
                        m.as_str() != Some(&expected) && m.as_str() != Some(&self.model)
                    }) {
                        return reject("WebSocket model is fixed by route");
                    }
                    setup["model"] = json!(expected);
                    if (self.tenant || self.strict) && setup.get("sessionResumption").is_some() {
                        return reject(
                            "session resumption requires a persistent tenant ownership repository",
                        );
                    }
                    if !self.strict {
                        return Ok(());
                    }
                    if setup
                        .get("tools")
                        .is_some_and(|t| t.as_array().is_none_or(|a| !a.is_empty()))
                        || setup.get("inputAudioTranscription").is_some()
                        || setup.get("outputAudioTranscription").is_some()
                    {
                        return reject(
                            "funded Gemini Live currently excludes tools and independent transcription",
                        );
                    }
                    if setup.get("generationConfig").is_none() {
                        setup["generationConfig"] = json!({});
                    }
                    if !setup["generationConfig"].is_object() {
                        return reject("generationConfig must be an object");
                    }
                    Self::limit(
                        &mut setup["generationConfig"],
                        "maxOutputTokens",
                        self.cap()?,
                    )?;
                    self.session_output_cap = setup["generationConfig"]["maxOutputTokens"].as_u64();
                    setup["generationConfig"]["candidateCount"] = json!(1);
                    setup["realtimeInputConfig"] =
                        json!({"automaticActivityDetection":{"disabled":true}});
                    return Ok(());
                }
                if !self.setup {
                    return reject("Gemini setup must be the first event");
                }
                if !self.strict {
                    return Ok(());
                }
                if let Some(content) = v.get("clientContent") {
                    if self.active {
                        return reject("await turnComplete before submitting another funded turn");
                    }
                    self.dirty = true;
                    if content["turnComplete"] == true {
                        self.start()?;
                    }
                } else if let Some(input) = v.get("realtimeInput") {
                    if input.get("activityStart").is_some() {
                        self.start()?;
                        self.collecting = true;
                        self.dirty = true;
                    }
                    if !self.collecting {
                        return reject("funded audio requires explicit activityStart/activityEnd");
                    }
                    self.dirty = true;
                    if input.get("activityEnd").is_some() {
                        self.collecting = false;
                        self.dirty = false;
                    }
                    if input.get("audioStreamEnd").is_some() {
                        return reject("use explicit activityEnd in manual turn mode");
                    }
                } else {
                    return reject("unsupported funded Gemini client event");
                }
            }
        }
        Ok(())
    }
    pub(super) fn server(&mut self, v: &Value) -> Result<()> {
        // Only scoped errors are recoverable. A funded request still needs
        // unambiguous terminal usage before its reservation can be released.
        if !self.strict
            && v["type"] == "error"
            && v["error"].is_object()
            && (self.protocol == Protocol::OpenaiRealtime
                || (self.protocol == Protocol::OpenaiResponsesWs
                    && v["stream_id"].as_str().is_some_and(|id| !id.is_empty())))
        {
            return Ok(());
        }
        if v["type"] == "error" || v.get("error").is_some() {
            self.uncertain = true;
            return Err(Error::Protocol("upstream WebSocket error".into()));
        }
        if !self.strict {
            // Still track same-connection Responses ownership without treating it as a financial proof.
            if self.protocol == Protocol::OpenaiResponsesWs
                && v["type"] == "response.completed"
                && let Some(id) = v["response"]["id"].as_str()
            {
                if self.ids.len() >= 4096 {
                    return Err(Error::Limit("WebSocket response IDs"));
                }
                self.ids.insert(id.into(), Usage::default());
            }
            return Ok(());
        }
        if self.protocol == Protocol::OpenaiRealtime
            && v["type"]
                .as_str()
                .is_some_and(|t| t.contains("input_audio_transcription"))
        {
            self.poison();
            return Err(Error::Protocol(
                "unexpected separately billed input transcription".into(),
            ));
        }
        if matches!(
            v["type"].as_str(),
            Some("response.created" | "response.in_progress")
        ) && !self.active
        {
            self.poison();
            return Err(Error::Protocol("unsolicited response generation".into()));
        }
        if self.protocol == Protocol::GeminiLive
            && self.google_ended
            && v.pointer("/serverContent/modelTurn").is_some()
        {
            self.poison();
            return Err(Error::Protocol(
                "funded Gemini session received another generation".into(),
            ));
        }
        match self.protocol {
            Protocol::OpenaiLive => unreachable!("GPT-Live has its own session relay"),
            Protocol::GeminiLiveInteractions => {
                return reject("Live Interactions requires host-managed usage");
            }
            Protocol::OpenaiRealtime | Protocol::OpenaiResponsesWs => {
                let terminal = if self.protocol == Protocol::OpenaiRealtime {
                    v["type"] == "response.done"
                } else {
                    matches!(
                        v["type"].as_str(),
                        Some("response.completed" | "response.incomplete" | "response.failed")
                    )
                };
                if !terminal {
                    return Ok(());
                }
                let response = &v["response"];
                let id = response["id"]
                    .as_str()
                    .filter(|id| !id.is_empty() && id.len() <= 256)
                    .ok_or_else(|| Error::Protocol("terminal response ID missing".into()))?;
                let usage = if self.protocol == Protocol::OpenaiRealtime {
                    realtime::openai_realtime_usage(&response["usage"])?
                } else {
                    realtime::responses_usage(&response["usage"])?
                };
                if let Some(old) = self.ids.get(id) {
                    if *old != usage {
                        self.uncertain = true;
                        return Err(Error::Protocol("conflicting terminal usage replay".into()));
                    }
                    return Ok(());
                }
                if !self.active {
                    self.uncertain = true;
                    return Err(Error::Protocol(
                        "unsolicited billable model response".into(),
                    ));
                }
                if usage.output.total()? > self.active_output_cap {
                    self.poison();
                    return Err(Error::Protocol(
                        "provider exceeded requested output cap".into(),
                    ));
                }
                self.usage = self.usage.checked_add(&usage)?;
                self.ids.insert(id.into(), usage);
                self.completed += 1;
                self.active = false;
            }
            Protocol::GeminiLive => {
                let terminal = realtime::gemini_turn_finished(v)?;
                if terminal && !self.active && !self.google_ended {
                    self.poison();
                    return Err(Error::Protocol("unsolicited Gemini turn".into()));
                }
                if let Some(usage) = v.get("usageMetadata") {
                    let snapshot = realtime::gemini_usage(usage)?;
                    if let Some(old) = &self.google_snapshot {
                        if self.google_ended && self.completed > 0 && snapshot != *old {
                            self.poison();
                            return Err(Error::Protocol(
                                "conflicting Gemini terminal usage".into(),
                            ));
                        }
                        for (a, b) in old
                            .input
                            .entries()
                            .into_iter()
                            .chain(old.output.entries())
                            .chain(old.cached.entries())
                            .zip(
                                snapshot
                                    .input
                                    .entries()
                                    .into_iter()
                                    .chain(snapshot.output.entries())
                                    .chain(snapshot.cached.entries()),
                            )
                        {
                            if b.1 < a.1 {
                                self.uncertain = true;
                                return Err(Error::Protocol(
                                    "Gemini usage snapshot regressed".into(),
                                ));
                            }
                        }
                    }
                    if snapshot.output.total()? > self.active_output_cap {
                        self.poison();
                        return Err(Error::Protocol(
                            "provider exceeded requested output cap".into(),
                        ));
                    }
                    self.google_snapshot = Some(snapshot.clone());
                    // Until per-turn vs session accumulation is unambiguously specified, funded
                    // Gemini is a single explicit generation. Never sum periodic usage reports.
                    if terminal || self.google_ended {
                        self.usage = snapshot;
                        self.completed = 1;
                        self.active = false;
                    }
                }
                if terminal {
                    if !self.active && self.completed == 0 {
                        self.uncertain = true;
                        return Err(Error::Protocol("unsolicited Gemini turn".into()));
                    }
                    self.google_ended = true;
                }
            }
        }
        if let Some(p) = &self.policy {
            if self.usage.input.total()? > p.max_input_tokens
                || self.usage.output.total()? > p.max_output_tokens
                || self.completed > p.max_responses
            {
                self.uncertain = true;
                return Err(Error::Limit("WebSocket session token exposure"));
            }
            p.metered_cost(&self.usage)?;
        }
        Ok(())
    }
}
fn text_only(v: &Value) -> Result<()> {
    if v.is_string() || v.is_null() {
        return Ok(());
    }
    for item in v
        .as_array()
        .ok_or_else(|| Error::Invalid("Responses input must be text or items".into()))?
    {
        match item["type"].as_str() {
            Some("function_call_output") if item["output"].is_string() => {}
            Some("function_call") if item["arguments"].is_string() => {}
            Some("message") | None if item.get("role").is_some() => {
                if item["content"].is_string() {
                    continue;
                }
                for part in item["content"]
                    .as_array()
                    .ok_or_else(|| Error::Invalid("message content must be text".into()))?
                {
                    if !matches!(part["type"].as_str(), Some("input_text" | "output_text"))
                        || !part["text"].is_string()
                    {
                        return reject(
                            "funded Responses WebSocket supports text/function inputs, not media pricing",
                        );
                    }
                }
            }
            _ => return reject("unsupported funded Responses input item"),
        }
    }
    Ok(())
}
