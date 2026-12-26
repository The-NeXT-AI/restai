//! Opt-in, itemized rating. No account state. A price is bound to one
//! evidence profile; the same facts can be projected onto two different prices.
use super::{
    BillingRecord,
    metering::{self, Component, Line, Measurement, Plan, amount},
    realtime, speech,
};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

mod contract;
pub use contract::{Charge, Contract};
pub(crate) use contract::{mul, token_bound, unit_cost};
mod video;
pub use video::{VideoFacts, VideoFormula};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Profile {
    Text,
    TextTotals,
    TextCached,
    AnthropicTtl,
    ResponsesTtl,
    Deepseek,
    Jev,
    Clairic,
    Embedding,
    RerankTokens,
    SearchUnits,
    ModalityTokens,
    SpeechTokens,
    AsrDuration,
    TtsCharacters,
    AudioDuration,
    ImageCount,
    ImagePixels,
    VideoDuration,
    VideoTotal,
    VideoReference,
    VideoTokens,
    VideoMixed,
    DocumentPages,
    VoiceCreation,
    SuccessfulRequest,
}

/// Independent local price contract. This does not extend the Portal wire schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tariff {
    pub version: u64,
    pub profile: Profile,
    pub currency: String,
    pub components: Vec<Component>,
    /// Optional exact model version for aliases with version-specific rates.
    #[serde(default)]
    pub served_model: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CompiledTariff {
    plan: Plan,
    profile: Profile,
    version: u64,
    served_model: Option<String>,
    reserved: u128,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Statement {
    pub profile: Profile,
    pub version: u64,
    pub currency: String,
    pub upper_bound: String,
    pub amount: String,
    pub lines: Vec<Line>,
}

/// Supply only authenticated, final evidence. Tokens and speech lengths can be
/// present independently. Raw provider bodies and customer content stay outside.
#[derive(Debug, Clone, Copy)]
pub enum UsageFacts<'a> {
    Tokens(&'a BillingRecord),
    Speech(speech::Unit, &'a speech::Usage),
    Modalities(&'a realtime::Usage),
    Video(&'a VideoFacts),
    /// Trusted, already normalized, terminal asset or operation evidence.
    Measurements(&'a [Measurement]),
}

const INPUT: &str = "text.input.uncached_tokens";
const READ: &str = "text.input.cache_read_tokens";
const WRITE: &str = "text.input.cache_write_tokens";
const OUTPUT: &str = "text.output.tokens";
const TEXT: [&str; 4] = [INPUT, READ, WRITE, OUTPUT];
const TOTAL_IN: &str = "usage.input.tokens";
const TOTAL_OUT: &str = "usage.output.tokens";
const MODALITIES: [&str; 12] = [
    INPUT,
    READ,
    OUTPUT,
    "audio.input.uncached_tokens",
    "audio.input.cache_read_tokens",
    "audio.output.tokens",
    "image.input.uncached_tokens",
    "image.input.cache_read_tokens",
    "image.output.tokens",
    "video.input.uncached_tokens",
    "video.input.cache_read_tokens",
    "video.output.tokens",
];
fn invalid() -> Error {
    Error::Protocol("insufficient or inconsistent rating evidence".into())
}
fn unit(meter: &str) -> Option<&'static str> {
    match meter {
        TOTAL_IN | TOTAL_OUT => Some("token"),
        "video.input.duration" | "video.billable.duration" => Some("millisecond"),
        "image.input.count" => Some("image"),
        "rerank.search_units" => Some("search_unit"),
        "document.input.pages" => Some("page"),
        "voice.creation.count" => Some("voice"),
        "request.success.count" => Some("request"),
        _ => metering::unit(meter),
    }
}
impl Profile {
    fn meters(self) -> &'static [&'static str] {
        match self {
            Self::Text | Self::AnthropicTtl | Self::ResponsesTtl => &TEXT,
            Self::TextTotals => &[TOTAL_IN, TOTAL_OUT],
            Self::TextCached | Self::Deepseek => &[INPUT, READ, OUTPUT],
            Self::Jev | Self::Clairic | Self::Embedding | Self::RerankTokens => &[TOTAL_IN],
            Self::SpeechTokens => &[TOTAL_IN, TOTAL_OUT],
            Self::SearchUnits => &["rerank.search_units"],
            Self::ModalityTokens => &MODALITIES,
            Self::AsrDuration => &["audio.input.duration"],
            Self::TtsCharacters => &["text.input.characters"],
            Self::AudioDuration => &["audio.output.duration"],
            Self::ImageCount => &["image.output.count"],
            Self::ImagePixels => &["image.output.pixels"],
            Self::VideoDuration => &["video.output.duration"],
            Self::VideoTotal | Self::VideoReference => &["video.billable.duration"],
            Self::VideoTokens => &["video.output.tokens"],
            Self::VideoMixed => &[
                "video.input.duration",
                "video.output.duration",
                "image.input.count",
            ],
            Self::DocumentPages => &["document.input.pages"],
            Self::VoiceCreation => &["voice.creation.count"],
            Self::SuccessfulRequest => &["request.success.count"],
        }
    }
    fn ttls(self) -> Option<[u64; 2]> {
        match self {
            Self::AnthropicTtl => Some([300, 3600]),
            Self::ResponsesTtl => Some([1800, 43200]),
            _ => None,
        }
    }
}

impl Tariff {
    pub fn compile(&self) -> Result<CompiledTariff> {
        let fail = || {
            Error::Config(
                "price does not match billing profile, version or evidence dimensions".into(),
            )
        };
        let profile = self.profile;
        let meters = profile.meters();
        if self.version == 0
            || self.components.len() != meters.len()
            || self.served_model.as_ref().is_some_and(|s| {
                s.is_empty()
                    || s.len() > 256
                    || !matches!(
                        profile,
                        Profile::Jev
                            | Profile::Clairic
                            | Profile::VideoTotal
                            | Profile::VideoReference
                            | Profile::VideoDuration
                            | Profile::VideoMixed
                            | Profile::VideoTokens
                    )
            })
        {
            return Err(fail());
        }
        let plan = Plan {
            schema: 3,
            limits: None,
            currency: self.currency.clone(),
            components: self.components.clone(),
        };
        plan.validate_with(unit).map_err(|_| fail())?;
        let mut count = 0;
        for c in &plan.components {
            count += c.max_assets;
            if !meters.contains(&c.meter.as_str()) || count > 4096 {
                return Err(fail());
            }
            if c.meter == WRITE
                && let Some(ttls) = profile.ttls()
            {
                if c.scope != "asset"
                    || c.max_assets != 2
                    || c.minimum != "0"
                    || c.rates.len() != 2
                    || !ttls.iter().all(|ttl| {
                        c.rates.iter().any(|r| {
                            r.when.len() == 1
                                && r.when.get("ttlSeconds").and_then(Value::as_u64) == Some(*ttl)
                        })
                    })
                {
                    return Err(fail());
                }
                continue;
            }
            let dims: &[&str] = match profile {
                Profile::VideoDuration
                | Profile::VideoTotal
                | Profile::VideoMixed
                | Profile::VideoTokens => &["resolution", "audio"],
                Profile::VideoReference => &["resolution", "audio", "mode"],
                Profile::ImagePixels => &["resolution", "width", "height"],
                _ => &[],
            };
            if c.rates.iter().any(|r| {
                r.when.keys().any(|k| !dims.contains(&k.as_str()))
                    || r.when
                        .get("mode")
                        .is_some_and(|m| !matches!(m.as_str(), Some("standard" | "reference")))
            }) {
                return Err(fail());
            }
        }
        Ok(CompiledTariff {
            reserved: plan.bound_unchecked()?,
            plan,
            profile,
            version: self.version,
            served_model: self.served_model.clone(),
        })
    }
}

fn measurement(meter: &str, n: u64, asset: &str) -> Measurement {
    Measurement {
        meter: meter.into(),
        quantity: Some(n.to_string()),
        unit: unit(meter).expect("profile meter").into(),
        asset: asset.into(),
        dimensions: Map::new(),
        source: "provider".into(),
        evidence: "provider:final-usage".into(),
    }
}
/// Project only a full modality breakdown that agrees with the provider totals.
pub fn modality_tokens(b: &BillingRecord) -> Result<Vec<Measurement>> {
    let u = b.modality_usage.as_ref().ok_or_else(invalid)?;
    if b.provider_details.as_deref().is_some_and(|d| d.invalid)
        || b.input_tokens != Some(u.input.total()?)
        || b.output_tokens != Some(u.output.total()?)
        || b.cached_input_tokens
            .is_some_and(|n| Some(n) != u.cached.total().ok())
        || b.cache_creation_input_tokens.unwrap_or(0) != 0
        || b.cache_write_ttls.is_some()
    {
        return Err(invalid());
    }
    metering::modality_measurements(u)
}

impl CompiledTariff {
    pub fn profile(&self) -> Profile {
        self.profile
    }
    pub fn version(&self) -> u64 {
        self.version
    }
    pub fn upper_bound_peta(&self) -> u128 {
        self.reserved
    }
    pub fn rate(&self, facts: UsageFacts<'_>) -> Result<Statement> {
        use Profile::*;
        let served = match facts {
            UsageFacts::Tokens(r) => r
                .provider_details
                .as_deref()
                .and_then(|d| d.served_model.as_deref()),
            UsageFacts::Video(v) => v.served_model.as_deref(),
            _ => None,
        };
        if self
            .served_model
            .as_deref()
            .is_some_and(|expected| served != Some(expected))
        {
            return Err(invalid());
        }
        let values = match (self.profile, facts) {
            (
                Text | TextTotals | TextCached | AnthropicTtl | ResponsesTtl | Deepseek | Jev
                | Clairic | Embedding,
                UsageFacts::Tokens(b),
            ) => Self::tokens(self.profile, b)?,
            (ModalityTokens, UsageFacts::Tokens(b)) => modality_tokens(b)?,
            (ModalityTokens, UsageFacts::Modalities(usage)) => {
                metering::modality_measurements(usage)?
            }
            (SpeechTokens, UsageFacts::Speech(_, u)) => {
                let (i, o) = u.terminal_tokens.ok_or_else(invalid)?;
                i.checked_add(o).ok_or_else(invalid)?;
                vec![
                    measurement(TOTAL_IN, i, "request"),
                    measurement(TOTAL_OUT, o, "request"),
                ]
            }
            (AsrDuration, UsageFacts::Speech(speech::Unit::Seconds, u))
            | (TtsCharacters, UsageFacts::Speech(speech::Unit::Characters, u)) => {
                let mut n = u.verified_units()?.ok_or_else(invalid)?;
                if self.profile == AsrDuration {
                    n = n.checked_mul(1000).ok_or_else(invalid)?;
                }
                vec![measurement(self.profile.meters()[0], n, "request")]
            }
            (_, UsageFacts::Video(video)) => video.project(self.profile)?,
            (
                AudioDuration | ImagePixels | ImageCount | DocumentPages | VoiceCreation
                | SuccessfulRequest | SearchUnits | RerankTokens | AsrDuration | TtsCharacters
                | ModalityTokens,
                UsageFacts::Measurements(values),
            ) => {
                self.validate_measurements(values)?;
                return self.statement(values);
            }
            _ => return Err(invalid()),
        };
        self.statement(&values)
    }
    fn validate_measurements(&self, values: &[Measurement]) -> Result<()> {
        use Profile::*;
        if values.len() > 4096 || values.is_empty() {
            return Err(invalid());
        }
        for m in values {
            if !self.profile.meters().contains(&m.meter.as_str()) {
                return Err(invalid());
            }
            if self.profile != ImagePixels && !m.dimensions.is_empty() {
                return Err(invalid());
            }
            match self.profile {
                ImageCount | VoiceCreation | SuccessfulRequest
                    if m.quantity.as_deref() != Some("1") =>
                {
                    return Err(invalid());
                }
                ImagePixels => {
                    let width = m
                        .dimensions
                        .get("width")
                        .and_then(Value::as_u64)
                        .ok_or_else(invalid)?;
                    let height = m
                        .dimensions
                        .get("height")
                        .and_then(Value::as_u64)
                        .ok_or_else(invalid)?;
                    if width.checked_mul(height).map(|q| q.to_string()) != m.quantity
                        || m.dimensions
                            .keys()
                            .any(|k| !matches!(k.as_str(), "width" | "height" | "resolution"))
                    {
                        return Err(invalid());
                    }
                }
                ModalityTokens if values.len() != 12 => return Err(invalid()),
                SuccessfulRequest | RerankTokens | SearchUnits | AsrDuration | TtsCharacters
                    if values.len() != 1 =>
                {
                    return Err(invalid());
                }
                _ => {}
            }
        }
        Ok(())
    }
    fn statement(&self, values: &[Measurement]) -> Result<Statement> {
        let (total, lines) = self.plan.rate_validated(values, unit)?;
        if total > self.reserved {
            return Err(invalid());
        }
        Ok(Statement {
            version: self.version,
            profile: self.profile,
            currency: self.plan.currency.clone(),
            upper_bound: amount(self.reserved)?,
            amount: amount(total)?,
            lines,
        })
    }
    fn tokens(profile: Profile, b: &BillingRecord) -> Result<Vec<Measurement>> {
        let i = b.input_tokens.ok_or_else(invalid)?;
        let o = b.output_tokens.ok_or_else(invalid)?;
        i.checked_add(o).ok_or_else(invalid)?;
        let details = b.provider_details.as_deref();
        if details.is_some_and(|d| d.invalid) {
            return Err(invalid());
        }
        if matches!(
            profile,
            Profile::Jev | Profile::Clairic | Profile::Embedding
        ) {
            if profile == Profile::Embedding && o != 0
                || b.cached_input_tokens.unwrap_or(0) != 0
                || b.cache_creation_input_tokens.unwrap_or(0) != 0
                || b.cache_write_ttls.is_some()
            {
                return Err(invalid());
            }
            return Ok(vec![measurement(TOTAL_IN, i, "request")]);
        }
        if b.cache_write_ttls.is_some() {
            return Err(invalid());
        }
        if profile == Profile::TextTotals {
            i.checked_sub(b.cached_input_tokens.unwrap_or(0))
                .and_then(|n| n.checked_sub(b.cache_creation_input_tokens.unwrap_or(0)))
                .ok_or_else(invalid)?;
            return Ok(vec![
                measurement(TOTAL_IN, i, "request"),
                measurement(TOTAL_OUT, o, "request"),
            ]);
        }
        let read = if profile == Profile::Deepseek {
            let d = details.ok_or_else(invalid)?;
            let hit = d.cache_hit.ok_or_else(invalid)?;
            let miss = d.cache_miss.ok_or_else(invalid)?;
            if hit.checked_add(miss) != Some(i)
                || b.cached_input_tokens.is_some_and(|v| v != hit)
                || b.cache_creation_input_tokens.unwrap_or(0) != 0
            {
                return Err(invalid());
            }
            hit
        } else {
            b.cached_input_tokens.ok_or_else(invalid)?
        };
        let no_write = matches!(profile, Profile::Deepseek | Profile::TextCached);
        let written = if no_write {
            if b.cache_creation_input_tokens.unwrap_or(0) != 0
                || details.is_some_and(|d| d.writes.is_some())
            {
                return Err(invalid());
            }
            0
        } else {
            b.cache_creation_input_tokens.ok_or_else(invalid)?
        };
        let mut values = vec![
            measurement(READ, read, "request"),
            measurement(OUTPUT, o, "request"),
        ];
        if let Some(ttls) = profile.ttls() {
            let total = written;
            let writes = match details.and_then(|d| d.writes) {
                Some(w)
                    if w.map(|v| v.ttl_seconds) == ttls
                        && w[0].tokens.checked_add(w[1].tokens) == Some(total) =>
                {
                    w.map(|v| v.tokens)
                }
                None if total == 0 => [0, 0],
                _ => return Err(invalid()),
            };
            for (ttl, n) in ttls.into_iter().zip(writes) {
                let mut m = measurement(WRITE, n, &format!("ttl-{ttl}"));
                m.dimensions.insert("ttlSeconds".into(), ttl.into());
                values.push(m);
            }
        } else if !no_write {
            if details
                .and_then(|d| d.writes)
                .is_some_and(|w| w[0].tokens.checked_add(w[1].tokens) != Some(written))
            {
                return Err(invalid());
            }
            values.push(measurement(WRITE, written, "request"));
        }
        let ordinary = i
            .checked_sub(read)
            .and_then(|n| n.checked_sub(written))
            .ok_or_else(invalid)?;
        values.push(measurement(INPUT, ordinary, "request"));
        Ok(values)
    }
}

/// Old v3 aggregate records may already have *disjoint* TTL writes. Keep their
/// original asset names for wire compatibility. Raw provider TTL subtotals
/// never add to the aggregate here.
pub fn aggregate_text(r: &BillingRecord) -> Result<Option<Vec<Measurement>>> {
    let (Some(input), Some(output)) = (r.input_tokens, r.output_tokens) else {
        return Ok(None);
    };
    let read = r.cached_input_tokens.unwrap_or(0);
    let write = r.cache_creation_input_tokens.unwrap_or(0);
    let ttls = r.cache_write_ttls.as_deref().unwrap_or_default();
    let ordinary = ttls.iter().try_fold(
        input
            .checked_sub(read)
            .and_then(|n| n.checked_sub(write))
            .ok_or_else(invalid)?,
        |n, w| n.checked_sub(w.tokens).ok_or_else(invalid),
    )?;
    let mut values = vec![
        measurement(INPUT, ordinary, "request"),
        measurement(READ, read, "request"),
        measurement(OUTPUT, output, "request"),
    ];
    if write > 0 || ttls.is_empty() {
        values.push(measurement(WRITE, write, "default"));
    }
    for w in ttls {
        let mut m = measurement(WRITE, w.tokens, &format!("ttl-{}", w.ttl_seconds));
        m.dimensions
            .insert("ttlSeconds".into(), w.ttl_seconds.into());
        values.push(m);
    }
    Ok(Some(values))
}
impl Contract {
    /// Use the negotiated v3 write dimensions without extending its wire schema.
    pub fn text_measurements(&self, record: &BillingRecord) -> Result<Option<Vec<Measurement>>> {
        let Self::Portal(price) = self else {
            return Err(invalid());
        };
        if let Some(profile) = price.ttl_profile()
            && record.cache_write_ttls.is_none()
        {
            return Ok(CompiledTariff::tokens(profile, record).ok());
        }
        aggregate_text(record)
    }
}
