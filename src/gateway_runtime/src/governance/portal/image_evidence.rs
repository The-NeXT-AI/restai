//! Native image dimensions from bounded returned bytes. Never fetch supplier URLs.
use super::*;
use base64::Engine;
fn dimensions(b: &[u8]) -> Option<(u32, u32)> {
    let be = |p: usize| Some(u32::from_be_bytes(b.get(p..p + 4)?.try_into().ok()?));
    let le = |p: usize| Some(u32::from_le_bytes(b.get(p..p + 4)?.try_into().ok()?));
    let (w, h) = if b.starts_with(b"\x89PNG\r\n\x1a\n")
        && b.get(8..16) == Some(&b"\0\0\0\rIHDR"[..])
        && b.len() >= 45
        && b.ends_with(b"IEND\xaeB`\x82")
    {
        (be(16)?, be(20)?)
    } else if b.starts_with(&[255, 216]) && b.ends_with(&[255, 217]) {
        let mut p = 2;
        let mut found = None;
        while p + 4 <= b.len() {
            if b[p] != 255 {
                return None;
            }
            p += 1;
            while *b.get(p)? == 255 {
                p += 1;
            }
            let marker = *b.get(p)?;
            p += 1;
            if marker == 0xda || marker == 0xd9 {
                break;
            }
            if marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
                continue;
            }
            let len = u16::from_be_bytes(b.get(p..p + 2)?.try_into().ok()?) as usize;
            if len < 2 || p.checked_add(len)? > b.len() {
                return None;
            }
            if [
                0xc0, 0xc1, 0xc2, 0xc3, 0xc5, 0xc6, 0xc7, 0xc9, 0xca, 0xcb, 0xcd, 0xce, 0xcf,
            ]
            .contains(&marker)
            {
                if len < 8 {
                    return None;
                }
                found = Some((
                    u16::from_be_bytes(b.get(p + 5..p + 7)?.try_into().ok()?) as u32,
                    u16::from_be_bytes(b.get(p + 3..p + 5)?.try_into().ok()?) as u32,
                ));
                break;
            }
            p += len;
        }
        found?
    } else if b.starts_with(b"RIFF")
        && b.get(8..12) == Some(&b"WEBP"[..])
        && u64::from(le(4)?) + 8 == b.len() as u64
    {
        match b.get(12..16)? {
            b"VP8X" if b.len() >= 30 => {
                let u24 = |p| {
                    Some(u32::from_le_bytes([*b.get(p)?, *b.get(p + 1)?, *b.get(p + 2)?, 0]) + 1)
                };
                (u24(24)?, u24(27)?)
            }
            b"VP8 " if b.get(23..26) == Some(&[0x9d, 0x01, 0x2a][..]) => (
                u16::from_le_bytes(b.get(26..28)?.try_into().ok()?) as u32 & 0x3fff,
                u16::from_le_bytes(b.get(28..30)?.try_into().ok()?) as u32 & 0x3fff,
            ),
            b"VP8L" if *b.get(20)? == 0x2f => {
                let n = le(21)?;
                ((n & 0x3fff) + 1, ((n >> 14) & 0x3fff) + 1)
            }
            _ => return None,
        }
    } else {
        return None;
    };
    (w > 0 && h > 0 && w <= 65536 && h <= 65536).then_some((w, h))
}
pub(super) fn pixels(encoded: &str, index: usize) -> Result<Measurement> {
    if encoded.len() > 48 * 1024 * 1024 {
        return Err(unavailable());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| unavailable())?;
    let (w, h) = dimensions(&bytes).ok_or_else(unavailable)?;
    let hash = ring::digest::digest(&ring::digest::SHA256, &bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    Ok(Measurement {
        meter: "image.output.pixels".into(),
        unit: "pixel".into(),
        quantity: Some((u64::from(w) * u64::from(h)).to_string()),
        asset: format!("image-{index}"),
        dimensions: serde_json::json!({"width":w,"height":h,"resolution":format!("{w}x{h}")})
            .as_object()
            .ok_or_else(unavailable)?
            .clone(),
        source: "gateway".into(),
        evidence: format!("sha256:{hash}"),
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn returned_container_not_requested_size() {
        let b=base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Y9Zl1sAAAAASUVORK5CYII=").unwrap();
        assert_eq!(dimensions(&b), Some((1, 1)));
        assert!(pixels("https://evil.invalid/1024.png", 0).is_err());
        assert_eq!(
            pixels(&base64::engine::general_purpose::STANDARD.encode(b), 0)
                .unwrap()
                .quantity
                .as_deref(),
            Some("1")
        );
    }
}
