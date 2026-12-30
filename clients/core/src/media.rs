//! Binary media frames: `[1 byte kind][8 bytes float64 ts][4 bytes uint32 seq][payload]`,
//! header big endian (struct `>BdI`, 13 bytes).

pub const HEADER_BYTES: usize = 13;

/// A `ScreenDelta` payload starts with its region `[x, y, w, h]` as four
/// big-endian u32s, then the JPEG of that region.
pub const DELTA_HEADER_BYTES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MediaKind {
    /// Client -> brain JPEG screen frame.
    ScreenFrame = 1,
    /// Client -> brain PCM16 24 kHz mono audio.
    AudioIn = 2,
    /// Brain -> client PCM16 24 kHz mono agent voice.
    VoiceOut = 3,
    /// Client -> brain region of the screen that changed, as
    /// `[x, y, w, h]` (four big-endian u32s) then its JPEG.
    ScreenDelta = 4,
}

impl MediaKind {
    pub fn from_byte(b: u8) -> Option<MediaKind> {
        match b {
            1 => Some(MediaKind::ScreenFrame),
            2 => Some(MediaKind::AudioIn),
            3 => Some(MediaKind::VoiceOut),
            4 => Some(MediaKind::ScreenDelta),
            _ => None,
        }
    }
}

pub fn encode(kind: MediaKind, ts: f64, seq: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_BYTES + payload.len());
    out.push(kind as u8);
    out.extend_from_slice(&ts.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn decode(frame: &[u8]) -> Result<(MediaKind, f64, u32, &[u8]), String> {
    if frame.len() < HEADER_BYTES {
        return Err("short media frame".into());
    }
    let kind = MediaKind::from_byte(frame[0]).ok_or("unknown media kind")?;
    let ts = f64::from_be_bytes(frame[1..9].try_into().unwrap());
    let seq = u32::from_be_bytes(frame[9..13].try_into().unwrap());
    if !ts.is_finite() || ts < 0.0 {
        return Err("invalid media timestamp".into());
    }
    Ok((kind, ts, seq, &frame[HEADER_BYTES..]))
}

/// A `ScreenDelta` frame: `ts` and `seq` in the header, then `[x, y, w, h]`
/// big endian and the JPEG of that region of the frame.
pub fn encode_delta(ts: f64, seq: u32, rect: [u32; 4], jpeg: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(DELTA_HEADER_BYTES + jpeg.len());
    for v in rect {
        payload.extend_from_slice(&v.to_be_bytes());
    }
    payload.extend_from_slice(jpeg);
    encode(MediaKind::ScreenDelta, ts, seq, &payload)
}

/// The region and JPEG of a `ScreenDelta` payload.
pub fn decode_delta(payload: &[u8]) -> Result<([u32; 4], &[u8]), String> {
    if payload.len() <= DELTA_HEADER_BYTES {
        return Err("short screen delta".into());
    }
    let mut rect = [0u32; 4];
    for (i, v) in rect.iter_mut().enumerate() {
        *v = u32::from_be_bytes(payload[i * 4..i * 4 + 4].try_into().unwrap());
    }
    Ok((rect, &payload[DELTA_HEADER_BYTES..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_matches_python_struct_layout() {
        let f = encode(MediaKind::ScreenFrame, 0.5, 17, b"jpeg");
        // struct.pack(">BdI", 1, 0.5, 17) in Python
        assert_eq!(&f[..13], &[1, 0x3f, 0xe0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 17]);
        let (k, ts, seq, p) = decode(&f).unwrap();
        assert_eq!((k, ts, seq, p), (MediaKind::ScreenFrame, 0.5, 17, &b"jpeg"[..]));
        assert!(decode(&f[..5]).is_err());
        assert!(decode(&encode(MediaKind::VoiceOut, f64::NAN, 1, b"")).is_err());
    }

    #[test]
    fn a_screen_delta_carries_its_region_before_the_jpeg() {
        let f = encode_delta(0.5, 17, [10, 20, 30, 40], b"jpeg");
        assert_eq!(&f[..13], &[4, 0x3f, 0xe0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 17]);
        assert_eq!(&f[13..29], &[0, 0, 0, 10, 0, 0, 0, 20, 0, 0, 0, 30, 0, 0, 0, 40]);
        let (kind, ts, seq, payload) = decode(&f).unwrap();
        assert_eq!((kind, ts, seq), (MediaKind::ScreenDelta, 0.5, 17));
        assert_eq!(decode_delta(payload).unwrap(), ([10, 20, 30, 40], &b"jpeg"[..]));
        assert!(decode_delta(&payload[..16]).is_err(), "no JPEG after the region");
    }
}
