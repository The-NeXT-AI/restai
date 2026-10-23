//! Bounded streaming mono audio conversion. No network, codec processes or unsafe.
use crate::{Error, Result};
use std::{collections::VecDeque, f64::consts::PI};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    Pcm16(u32),
    MuLaw,
    ALaw,
}
impl AudioFormat {
    pub fn rate(self) -> u32 {
        match self {
            Self::Pcm16(n) => n,
            _ => 8000,
        }
    }
}
/// PCM16LE/G.711 plus a normalized 33-tap Hann-windowed sinc rate converter.
/// Samples/phase survive arbitrary byte boundaries; finish rejects a partial PCM sample.
pub struct AudioConverter {
    from: AudioFormat,
    to: AudioFormat,
    odd: Option<u8>,
    samples: VecDeque<i16>,
    start: i64,
    total: u64,
    position: u64,
    emitted: u64,
    taps: Vec<Vec<f64>>,
    gcd: u32,
}
const RADIUS: i64 = 16;
impl AudioConverter {
    pub fn new(from: AudioFormat, to: AudioFormat) -> Result<Self> {
        if ![8000, 16000, 24000, 48000].contains(&from.rate())
            || ![8000, 16000, 24000, 48000].contains(&to.rate())
        {
            return Err(Error::Unsupported(
                "audio rate must be 8/16/24/48 kHz".into(),
            ));
        }
        let (mut a, mut b) = (from.rate(), to.rate());
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let phases = to.rate() / a;
        let cutoff = (f64::from(to.rate()) / f64::from(from.rate())).min(1.0) * 0.92;
        let taps = (0..phases)
            .map(|phase| {
                let fraction = f64::from(phase) / f64::from(phases);
                let mut weights: Vec<f64> = (-RADIUS..=RADIUS)
                    .map(|i| {
                        let x = i as f64 - fraction;
                        if x.abs() > RADIUS as f64 {
                            return 0.0;
                        }
                        let sinc = if x.abs() < 1e-12 {
                            cutoff
                        } else {
                            (PI * cutoff * x).sin() / (PI * x)
                        };
                        sinc * (0.5 + 0.5 * (PI * x / RADIUS as f64).cos())
                    })
                    .collect();
                let sum: f64 = weights.iter().sum();
                for x in &mut weights {
                    *x /= sum;
                }
                weights
            })
            .collect();
        Ok(Self {
            from,
            to,
            odd: None,
            samples: VecDeque::new(),
            start: 0,
            total: 0,
            position: 0,
            emitted: 0,
            taps,
            gcd: a,
        })
    }
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut samples = Vec::with_capacity(bytes.len());
        match self.from {
            AudioFormat::Pcm16(_) => {
                let mut iter = bytes.iter().copied();
                if let Some(first) = self.odd.take() {
                    if let Some(second) = iter.next() {
                        samples.push(i16::from_le_bytes([first, second]));
                    } else {
                        self.odd = Some(first);
                    }
                }
                while let Some(first) = iter.next() {
                    if let Some(second) = iter.next() {
                        samples.push(i16::from_le_bytes([first, second]));
                    } else {
                        self.odd = Some(first);
                    }
                }
            }
            AudioFormat::MuLaw => samples.extend(bytes.iter().map(|b| decode_mu(*b))),
            AudioFormat::ALaw => samples.extend(bytes.iter().map(|b| decode_a(*b))),
        }
        if self.from.rate() == self.to.rate() {
            return Ok(self.encode(samples));
        }
        self.total = self
            .total
            .checked_add(samples.len() as u64)
            .ok_or(Error::Limit("audio samples"))?;
        self.samples.extend(samples);
        self.render(false)
    }
    pub fn finish(&mut self) -> Result<Vec<u8>> {
        if self.odd.is_some() {
            return Err(Error::Invalid("incomplete PCM16 sample at turn end".into()));
        }
        self.render(true)
    }
    fn render(&mut self, finish: bool) -> Result<Vec<u8>> {
        let limit = self
            .total
            .checked_mul(u64::from(self.to.rate()))
            .ok_or(Error::Limit("audio duration"))?
            / u64::from(self.from.rate());
        let mut out = Vec::new();
        while self.emitted < limit {
            let center = (self.position / u64::from(self.to.rate())) as i64;
            if !finish && center + RADIUS >= self.total as i64 {
                break;
            }
            let phase =
                ((self.position % u64::from(self.to.rate())) / u64::from(self.gcd)) as usize;
            let mut sample = 0.0;
            for (offset, w) in (-RADIUS..=RADIUS).zip(&self.taps[phase]) {
                let at = center + offset;
                if at >= self.start && at < self.total as i64 {
                    sample += f64::from(self.samples[(at - self.start) as usize]) * w;
                }
            }
            out.push(sample.round().clamp(-32768.0, 32767.0) as i16);
            self.emitted += 1;
            self.position = self
                .position
                .checked_add(u64::from(self.from.rate()))
                .ok_or(Error::Limit("audio position"))?;
            let retain = (self.position / u64::from(self.to.rate())) as i64 - RADIUS;
            while self.start < retain && !self.samples.is_empty() {
                self.samples.pop_front();
                self.start += 1;
            }
        }
        Ok(self.encode(out))
    }
    fn encode(&self, samples: Vec<i16>) -> Vec<u8> {
        match self.to {
            AudioFormat::Pcm16(_) => samples.into_iter().flat_map(i16::to_le_bytes).collect(),
            AudioFormat::MuLaw => samples.into_iter().map(encode_mu).collect(),
            AudioFormat::ALaw => samples.into_iter().map(encode_a).collect(),
        }
    }
}
fn decode_mu(byte: u8) -> i16 {
    let x = !byte;
    let magnitude = (((i32::from(x & 15) << 3) + 132) << ((x >> 4) & 7)) - 132;
    if x & 128 != 0 {
        -magnitude as i16
    } else {
        magnitude as i16
    }
}
fn encode_mu(sample: i16) -> u8 {
    let sign = if sample < 0 { 128 } else { 0 };
    let x = i32::from(sample).abs().min(32635) + 132;
    let mut exponent = 7u8;
    while exponent > 0 && x & (1 << (exponent + 7)) == 0 {
        exponent -= 1;
    }
    !(sign | (exponent << 4) | ((x >> (exponent + 3)) as u8 & 15))
}
fn decode_a(byte: u8) -> i16 {
    let x = byte ^ 0x55;
    let shift = (x >> 4) & 7;
    let mantissa = i32::from(x & 15) << 4;
    let value = if shift == 0 {
        mantissa + 8
    } else {
        (mantissa + 264) << (shift - 1)
    };
    if x & 128 == 0 {
        -value as i16
    } else {
        value as i16
    }
}
fn encode_a(sample: i16) -> u8 {
    let (mask, x) = if sample >= 0 {
        (0xd5, i32::from(sample) >> 3)
    } else {
        (0x55, (-i32::from(sample) - 1) >> 3)
    };
    let mut segment = 0u8;
    while segment < 8 && x > ((0x20 << segment) - 1) {
        segment += 1;
    }
    let code = if segment >= 8 {
        0x7f
    } else if segment == 0 {
        (x >> 1) as u8 & 15
    } else {
        (segment << 4) | ((x >> segment) as u8 & 15)
    };
    code ^ mask
}
