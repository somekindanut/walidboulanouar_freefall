//! Region-delta capture: compare each frame the Linux clients would send with
//! the last one and report only the box that changed, so the client can encode
//! and send that region instead of the whole screen.
//!
//! The macOS client's `FrameGate` does the same on a sampled luma grid and
//! reports `changed_rect`; on Linux the canvas is already RGB in memory before
//! JPEG, so every pixel is compared. The first frame, a new size and a box
//! covering half the frame or more are sent whole (a keyframe). Pure, so it is
//! tested on any OS.

use std::time::Duration;

use freefall_client_core::backend::Frame;
use freefall_client_core::privacy::TargetBinding;

use crate::pixels::{self, Canvas};

/// Per-channel difference (0..255) above which a pixel counts as changed.
/// Matches the macOS FrameGate's default threshold (6).
pub const PIXEL_THRESHOLD: u8 = 6;

/// A changed box covering at least this share of the frame is sent whole: a
/// crop that large saves little, and the brain treats a change of half the
/// frame or more as a real change, not a small one.
pub const FULL_SHARE: f64 = 0.5;

/// Longest an unchanged screen goes without a frame. The macOS client keeps
/// the same 1 s heartbeat so the brain's settle always gets a fresh frame.
pub const HEARTBEAT: Duration = Duration::from_secs(1);

/// What to send for one captured frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delta {
    /// Nothing changed and the heartbeat is not due: send nothing.
    None,
    /// Send the whole frame. `changed` is the brain's `changed_rect`: None for
    /// an unchanged heartbeat, else the box that changed (the whole frame for
    /// the first one or a new size).
    Full { changed: Option<[i64; 4]> },
    /// Send only this `[x, y, w, h]` region of the frame, in frame pixels.
    Region([i64; 4]),
}

/// The region-delta state of one capture: the last frame sent, and when.
pub struct RegionDelta {
    last: Vec<u8>,
    size: [u32; 2],
    last_sent: Option<Duration>,
    heartbeat: Duration,
}

impl Default for RegionDelta {
    fn default() -> Self {
        RegionDelta {
            last: Vec::new(),
            size: [0, 0],
            last_sent: None,
            heartbeat: HEARTBEAT,
        }
    }
}

impl RegionDelta {
    pub fn new() -> RegionDelta {
        RegionDelta::default()
    }

    /// Compare `canvas` with the last frame sent at `now` (capture clock) and
    /// decide what to send.
    pub fn feed(&mut self, canvas: &Canvas, now: Duration) -> Delta {
        let size = [canvas.width, canvas.height];
        if self.last_sent.is_none() || self.size != size {
            self.remember(canvas, now);
            return Delta::Full {
                changed: Some(full(canvas)),
            };
        }
        let Some(rect) = moved(&self.last, &canvas.rgb, canvas.width, canvas.height) else {
            let sent = self.last_sent.unwrap_or(now);
            if now.saturating_sub(sent) >= self.heartbeat {
                self.last_sent = Some(now);
                return Delta::Full { changed: None };
            }
            return Delta::None;
        };
        self.remember(canvas, now);
        let area = rect[2] as f64 * rect[3] as f64;
        if area >= FULL_SHARE * canvas.width as f64 * canvas.height as f64 {
            return Delta::Full {
                changed: Some(full(canvas)),
            };
        }
        Delta::Region(rect)
    }

    fn remember(&mut self, canvas: &Canvas, now: Duration) {
        self.last.clear();
        self.last.extend_from_slice(&canvas.rgb);
        self.size = [canvas.width, canvas.height];
        self.last_sent = Some(now);
    }
}

fn full(canvas: &Canvas) -> [i64; 4] {
    [0, 0, canvas.width as i64, canvas.height as i64]
}

/// The box around every pixel whose channels moved by more than
/// [`PIXEL_THRESHOLD`] from `before` to `after`, or None when none did.
fn moved(before: &[u8], after: &[u8], width: u32, height: u32) -> Option<[i64; 4]> {
    let (w, h) = (width as usize, height as usize);
    if before.len() < w * h * 3 || after.len() < w * h * 3 {
        return None;
    }
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
    for y in 0..h {
        let row = y * w * 3;
        for x in 0..w {
            let p = row + x * 3;
            let changed = (0..3).any(|c| before[p + c].abs_diff(after[p + c]) > PIXEL_THRESHOLD);
            if changed {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    (x0 != usize::MAX).then(|| [x0 as i64, y0 as i64, (x1 - x0 + 1) as i64, (y1 - y0 + 1) as i64])
}

/// The frame to send for `delta` over `canvas`: the whole frame or only its
/// changed region, JPEG encoded, with `changed_rect` and `delta` set for the
/// session. None when `delta` says nothing changed.
pub fn encode(canvas: &Canvas, owner: Option<TargetBinding>, delta: Delta) -> Result<Option<Frame>, String> {
    match delta {
        Delta::None => Ok(None),
        Delta::Full { changed } => Ok(Some(Frame {
            jpeg: canvas.jpeg(pixels::JPEG_QUALITY)?,
            width: canvas.width,
            height: canvas.height,
            owner,
            delta: None,
            changed_rect: Some(changed.map_or_else(Vec::new, |r| r.to_vec())),
        })),
        Delta::Region(rect) => {
            let region = canvas.crop(rect);
            Ok(Some(Frame {
                jpeg: region.jpeg(pixels::JPEG_QUALITY)?,
                width: canvas.width,
                height: canvas.height,
                owner,
                delta: Some([rect[0] as u32, rect[1] as u32, rect[2] as u32, rect[3] as u32]),
                changed_rect: Some(rect.to_vec()),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas(w: u32, h: u32) -> Canvas {
        Canvas {
            width: w,
            height: h,
            rgb: vec![10; (w * h * 3) as usize],
        }
    }

    fn fill(c: &mut Canvas, x: u32, y: u32, w: u32, h: u32, value: u8) {
        for yy in y..y + h {
            for xx in x..x + w {
                let p = ((yy * c.width + xx) * 3) as usize;
                c.rgb[p..p + 3].fill(value);
            }
        }
    }

    fn t(secs: f64) -> Duration {
        Duration::from_secs_f64(secs)
    }

    #[test]
    fn the_first_frame_is_a_keyframe() {
        let mut d = RegionDelta::new();
        let c = canvas(32, 24);
        assert_eq!(
            d.feed(&c, t(0.0)),
            Delta::Full {
                changed: Some([0, 0, 32, 24])
            }
        );
    }

    #[test]
    fn an_unchanged_frame_sends_nothing_until_the_heartbeat() {
        let mut d = RegionDelta::new();
        let c = canvas(32, 24);
        assert!(matches!(d.feed(&c, t(0.0)), Delta::Full { .. }));
        assert_eq!(d.feed(&c, t(0.25)), Delta::None);
        assert_eq!(d.feed(&c, t(0.5)), Delta::None);
        assert_eq!(d.feed(&c, t(1.0)), Delta::Full { changed: None });
        // The heartbeat moves the clock: the next second is quiet again.
        assert_eq!(d.feed(&c, t(1.25)), Delta::None);
        assert_eq!(d.feed(&c, t(2.0)), Delta::Full { changed: None });
    }

    #[test]
    fn a_small_change_sends_only_its_box() {
        let mut d = RegionDelta::new();
        let mut c = canvas(32, 24);
        d.feed(&c, t(0.0));
        fill(&mut c, 10, 6, 4, 3, 200);
        assert_eq!(d.feed(&c, t(0.25)), Delta::Region([10, 6, 4, 3]));
        // A second change is relative to the frame just sent, not the first.
        fill(&mut c, 20, 2, 2, 2, 200);
        assert_eq!(d.feed(&c, t(0.5)), Delta::Region([20, 2, 2, 2]));
    }

    #[test]
    fn separate_changes_merge_into_one_box() {
        let mut d = RegionDelta::new();
        let mut c = canvas(64, 48);
        d.feed(&c, t(0.0));
        fill(&mut c, 2, 3, 2, 2, 200);
        fill(&mut c, 20, 15, 2, 2, 200);
        assert_eq!(d.feed(&c, t(0.25)), Delta::Region([2, 3, 20, 14]));
    }

    #[test]
    fn a_change_covering_half_the_frame_or_more_is_a_keyframe() {
        let mut d = RegionDelta::new();
        let mut c = canvas(32, 24);
        d.feed(&c, t(0.0));
        // 16 x 24 = half the frame.
        fill(&mut c, 0, 0, 16, 24, 200);
        assert_eq!(
            d.feed(&c, t(0.25)),
            Delta::Full {
                changed: Some([0, 0, 32, 24])
            }
        );
        // Two far apart changes whose box is over half the frame as well.
        let mut d = RegionDelta::new();
        let mut c = canvas(64, 48);
        d.feed(&c, t(0.0));
        fill(&mut c, 0, 0, 2, 2, 200);
        fill(&mut c, 40, 30, 2, 2, 200);
        // Box 42 x 32 = 1344 of 3072 (43.75%): still a region.
        assert_eq!(d.feed(&c, t(0.25)), Delta::Region([0, 0, 42, 32]));
        // A change at the far corner makes the box the whole frame.
        fill(&mut c, 0, 0, 2, 2, 10);
        fill(&mut c, 62, 46, 2, 2, 200);
        assert_eq!(
            d.feed(&c, t(0.5)),
            Delta::Full {
                changed: Some([0, 0, 64, 48])
            }
        );
    }

    #[test]
    fn a_difference_at_the_threshold_is_not_a_change() {
        let mut d = RegionDelta::new();
        let mut c = canvas(16, 16);
        d.feed(&c, t(0.0));
        for p in c.rgb.iter_mut() {
            *p = p.saturating_add(PIXEL_THRESHOLD);
        }
        assert_eq!(d.feed(&c, t(0.25)), Delta::None);
        c.rgb[0] = c.rgb[0].saturating_add(1);
        assert_eq!(d.feed(&c, t(0.5)), Delta::Region([0, 0, 1, 1]));
    }

    #[test]
    fn a_new_size_is_a_keyframe() {
        let mut d = RegionDelta::new();
        d.feed(&canvas(32, 24), t(0.0));
        assert_eq!(
            d.feed(&canvas(16, 12), t(0.25)),
            Delta::Full {
                changed: Some([0, 0, 16, 12])
            }
        );
    }

    #[test]
    fn a_region_frame_encodes_only_the_region() {
        let mut d = RegionDelta::new();
        let mut c = canvas(64, 48);
        d.feed(&c, t(0.0));
        fill(&mut c, 10, 12, 8, 6, 200);
        let f = encode(&c, None, d.feed(&c, t(0.25))).unwrap().unwrap();
        assert_eq!((f.width, f.height), (64, 48));
        assert_eq!(f.delta, Some([10, 12, 8, 6]));
        assert_eq!(f.changed_rect, Some(vec![10, 12, 8, 6]));
        assert_eq!(&f.jpeg[..2], &[0xff, 0xd8]);
    }

    #[test]
    fn a_heartbeat_reports_no_changed_area() {
        let mut d = RegionDelta::new();
        let c = canvas(8, 8);
        d.feed(&c, t(0.0));
        let f = encode(&c, None, d.feed(&c, t(1.0))).unwrap().unwrap();
        assert_eq!(f.delta, None);
        assert_eq!(f.changed_rect, Some(vec![]));
    }
}
