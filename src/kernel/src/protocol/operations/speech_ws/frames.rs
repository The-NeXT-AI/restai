//! Bound compressed TTS by decoded duration, independently of response byte
//! limits. WebSocket message boundaries may split any header or payload.
use super::{OutputFormat, protocol};
use crate::Result;

pub(super) struct Frames {
    pub format: OutputFormat,
    rate: u32,
    seconds: u64,
    header: Vec<u8>,
    skip: usize,
    samples: u64,
    tag: bool,
    serial: Option<u32>,
    page: u32,
    pre_skip: u64,
    eos: bool,
}

fn invalid() -> crate::Error {
    protocol("invalid or incomplete compressed TTS audio")
}

impl Frames {
    pub fn new(format: OutputFormat, rate: u32, seconds: u64) -> Self {
        Self {
            format,
            rate,
            seconds,
            header: Vec::new(),
            skip: 0,
            samples: 0,
            tag: false,
            serial: None,
            page: 0,
            pre_skip: 0,
            eos: false,
        }
    }

    pub fn push(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            if self.skip > 0 {
                let n = self.skip.min(bytes.len());
                bytes = &bytes[n..];
                self.skip -= n;
                continue;
            }
            if self.eos {
                return Err(invalid());
            }
            self.header.push(bytes[0]);
            bytes = &bytes[1..];
            let size = match self.format {
                OutputFormat::Mp3 => self.mp3()?,
                OutputFormat::Opus => self.ogg()?,
                _ => return Err(invalid()),
            };
            if let Some(size) = size {
                self.skip = size.checked_sub(self.header.len()).ok_or_else(invalid)?;
                self.header.clear();
            }
        }
        Ok(())
    }

    pub fn finish(&self) -> Result<()> {
        if self.skip != 0
            || !self.header.is_empty()
            || self.samples == 0
            || (self.format == OutputFormat::Opus && !self.eos)
        {
            return Err(invalid());
        }
        Ok(())
    }

    // MPEG Layer III frame length and samples per frame depend on version.
    fn mp3(&mut self) -> Result<Option<usize>> {
        let h = &self.header;
        if h.len() < 4 {
            return Ok(None);
        }
        if h.starts_with(b"ID3") && !self.tag && self.samples == 0 {
            if h.len() < 10 {
                return Ok(None);
            }
            self.tag = true;
            if !(2..=4).contains(&h[3]) || h[6..].iter().any(|n| *n >= 128) {
                return Err(invalid());
            }
            let size = h[6..].iter().fold(0usize, |a, &b| a * 128 + b as usize);
            let footer = h[3] == 4 && h[5] & 16 != 0;
            return Ok(Some(size + if footer { 20 } else { 10 }));
        }
        let version = (h[1] >> 3) & 3;
        let index = (h[2] >> 4) as usize;
        if h[0] != 0xff || h[1] & 0xe6 != 0xe2 || version == 1 || !(1..=14).contains(&index) {
            return Err(invalid());
        }
        let rate = [44100, 48000, 32000, 0][((h[2] >> 2) & 3) as usize]
            / match version {
                3 => 1,
                2 => 2,
                _ => 4,
            };
        if rate == 0 || rate != self.rate {
            return Err(invalid());
        }
        let (samples, kbps) = if version == 3 {
            (
                1152,
                [
                    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
                ][index],
            )
        } else {
            (
                576,
                [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160][index],
            )
        };
        self.samples += samples;
        if self.samples > self.seconds.saturating_mul(rate as u64) {
            return Err(crate::Error::UpstreamLimit("TTS output audio duration"));
        }
        let padding = (h[2] >> 1) & 1;
        Ok(Some(
            (samples * kbps * 125 / rate as u64) as usize + padding as usize,
        ))
    }

    // Ogg Opus granule positions always use a 48 kHz clock. Keep only the
    // page header/lacing table and the first Opus identification header.
    fn ogg(&mut self) -> Result<Option<usize>> {
        let h = &self.header;
        if h.len() < 27 {
            return Ok(None);
        }
        let offset = 27 + h[26] as usize;
        let first = self.serial.is_none();
        if h.len() < offset + if first { 19 } else { 0 } {
            return Ok(None);
        }
        let serial = u32::from_le_bytes(h[14..18].try_into().unwrap());
        let seq = u32::from_le_bytes(h[18..22].try_into().unwrap());
        let end = u64::from_le_bytes(h[6..14].try_into().unwrap());
        if &h[..5] != b"OggS\0"
            || h[5] & !7 != 0
            || seq != self.page
            || self.serial.is_some_and(|s| s != serial)
            || (h[5] & 2 != 0) != first
        {
            return Err(invalid());
        }
        let size = h[27..offset].iter().map(|&n| n as usize).sum::<usize>();
        if first {
            if size < 19 || &h[offset..offset + 8] != b"OpusHead" || h[offset + 9] != 1 || end != 0
            {
                return Err(invalid());
            }
            self.pre_skip = u16::from_le_bytes([h[offset + 10], h[offset + 11]]) as u64;
            self.serial = Some(serial);
        }
        self.page = self.page.checked_add(1).ok_or_else(invalid)?;
        self.eos = h[5] & 4 != 0;
        if end != u64::MAX {
            let samples = end.saturating_sub(self.pre_skip);
            if samples < self.samples {
                return Err(invalid());
            }
            if samples > self.seconds.saturating_mul(48000) {
                return Err(crate::Error::UpstreamLimit("TTS output audio duration"));
            }
            self.samples = samples;
        } else if self.eos {
            return Err(invalid());
        }
        Ok(Some(offset + size))
    }
}
