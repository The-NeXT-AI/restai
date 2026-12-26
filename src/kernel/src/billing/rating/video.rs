//! Quantities for one completed task. The same monotone formula computes the
//! admission ceiling and checks any supplier-supplied billable duration.
use super::{Measurement, Profile, Result, invalid, measurement};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFormula {
    Output,
    Total,
    Reference,
}
impl VideoFormula {
    pub fn milliseconds(self, input: u64, output: u64, has_reference: bool) -> Result<u64> {
        if !has_reference && input != 0 || output == 0 {
            return Err(invalid());
        }
        let extra = match self {
            Self::Output => 0,
            Self::Total => input,
            Self::Reference if has_reference => input.max(output),
            Self::Reference => 0,
        };
        output.checked_add(extra).ok_or_else(invalid)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VideoFacts {
    pub input_ms: Option<u64>,
    /// Duration per delivered clip. Omitted count means one clip.
    pub output_ms: Option<u64>,
    pub output_count: Option<u32>,
    pub billed_ms: Option<u64>,
    pub has_reference: Option<bool>,
    pub input_images: Option<u64>,
    pub billed_tokens: Option<u64>,
    pub resolution: Option<String>,
    pub audio: Option<bool>,
    pub served_model: Option<String>,
}

impl VideoFacts {
    /// Apply the same task identity-independent validation and duration fallback
    /// as the native video ledger. The caller verifies the provider resource ID.
    pub fn completed(
        quote: &crate::billing::video::VideoQuote,
        result: &crate::billing::video::VideoResult,
    ) -> Result<Self> {
        if result.count > 8 {
            return Err(invalid());
        }
        Ok(Self {
            output_ms: Some(
                quote
                    .completed_seconds(result)?
                    .checked_mul(1000)
                    .ok_or_else(invalid)?,
            ),
            output_count: Some(result.count),
            resolution: Some(quote.rate.resolution.clone()),
            audio: quote.rate.audio,
            ..Default::default()
        })
    }
    pub(super) fn project(&self, profile: Profile) -> Result<Vec<Measurement>> {
        let count = self.output_count.unwrap_or(1);
        if !(1..=8).contains(&count) || count != 1 && profile != Profile::VideoDuration {
            return Err(invalid());
        }
        let mut values = Vec::new();
        let mut add = |meter, n| {
            let mut m = measurement(meter, n, "task");
            if let Some(s) = &self.resolution {
                m.dimensions.insert("resolution".into(), s.clone().into());
            }
            if let Some(audio) = self.audio {
                m.dimensions.insert("audio".into(), audio.into());
            }
            if profile == Profile::VideoReference {
                let mode = if self.has_reference == Some(true) {
                    "reference"
                } else {
                    "standard"
                };
                m.dimensions.insert("mode".into(), mode.into());
            }
            values.push(m);
        };
        if profile == Profile::VideoTokens {
            add(
                "video.output.tokens",
                self.billed_tokens.ok_or_else(invalid)?,
            );
            return Ok(values);
        }
        let output = self.output_ms.filter(|&o| o > 0).ok_or_else(invalid)?;
        match profile {
            Profile::VideoDuration => add("video.output.duration", output),
            Profile::VideoTotal | Profile::VideoReference => {
                let input = self.input_ms.ok_or_else(invalid)?;
                let (formula, reference) = if profile == Profile::VideoReference {
                    (
                        VideoFormula::Reference,
                        self.has_reference.ok_or_else(invalid)?,
                    )
                } else {
                    (
                        VideoFormula::Total,
                        self.has_reference.unwrap_or(input != 0),
                    )
                };
                let n = formula.milliseconds(input, output, reference)?;
                if self.billed_ms != Some(n) {
                    return Err(invalid());
                }
                add("video.billable.duration", n);
            }
            Profile::VideoMixed => {
                add("video.input.duration", self.input_ms.ok_or_else(invalid)?);
                add("video.output.duration", output);
                add("image.input.count", self.input_images.ok_or_else(invalid)?);
            }
            _ => return Err(invalid()),
        }
        if count > 1 {
            let clip = values.pop().ok_or_else(invalid)?;
            for i in 0..count {
                let mut m = clip.clone();
                m.asset = format!("clip-{i}");
                values.push(m);
            }
        }
        Ok(values)
    }
}
