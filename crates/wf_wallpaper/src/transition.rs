//! Workspace-switch transition effects.
//!
//! Original design: three effects (`slide`, `fade`, `cut`) rendered by the
//! backend as a sequence of frames over a fixed duration. This module owns the
//! direction choice and the per-frame blending math; the backend owns timing
//! and presentation.

use serde::{Deserialize, Serialize};

/// Available effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Effect {
    #[default]
    Slide,
    Fade,
    Cut,
}

impl Effect {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "slide" => Some(Self::Slide),
            "fade" => Some(Self::Fade),
            "cut" | "none" => Some(Self::Cut),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Slide => "slide",
            Self::Fade => "fade",
            Self::Cut => "none",
        }
    }
}

/// Slide direction derived from workspace order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
    Flat,
}

pub fn direction_for(from: Option<i32>, to: i32) -> Direction {
    match from {
        None => Direction::Flat,
        Some(f) if f < to => Direction::Forward,
        Some(f) if f > to => Direction::Backward,
        _ => Direction::Flat,
    }
}

/// Default switch animation length. Short on purpose: a wallpaper switch
/// should feel immediate, and the compositor already animates workspace
/// changes. Override with `[wallpaper] duration_ms`.
pub const DEFAULT_DURATION_MS: u64 = 200;
/// Animation cadence. Matched to the common 60 Hz refresh rate: the compositor
/// presents at most one frame per vblank, so producing faster only makes the
/// producer wait on buffer releases (measured: 120 fps stretched a 200 ms
/// slide to ~370 ms because every frame blocked ~8 ms for a free slot).
pub const FPS: u64 = 60;

/// Frames for `duration_ms` at [`FPS`].
pub fn frame_count(duration_ms: u64) -> usize {
    ((duration_ms.clamp(50, 2000) * FPS) / 1000).max(2) as usize
}

/// Wall-clock spacing of one animation frame at [`FPS`].
pub fn frame_period() -> std::time::Duration {
    std::time::Duration::from_nanos(1_000_000_000 / FPS)
}

/// Ease-out cubic.
pub fn ease(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Blend `old_frame` into `new_frame` (both `w*h` RGBA) into `out`.
/// `progress` runs 0.0 (all old) to 1.0 (all new).
///
/// Nine scalar parameters is the honest shape of this function (two frames +
/// geometry + effect + direction + progress); call sites pass them through.
#[allow(clippy::too_many_arguments)]
pub fn render_into(
    old_frame: &[u8],
    new_frame: &[u8],
    out: &mut [u8],
    w: u32,
    h: u32,
    effect: Effect,
    dir: Direction,
    progress: f64,
) {
    let px = (w as usize) * (h as usize);
    debug_assert_eq!(old_frame.len(), px * 4);
    debug_assert_eq!(new_frame.len(), px * 4);
    debug_assert_eq!(out.len(), px * 4);
    let t = ease(progress);
    match effect {
        Effect::Cut => out.copy_from_slice(new_frame),
        Effect::Fade => {
            // Weighted blend in integer space, 2 packed bytes at a time: the
            // previous version did four f64 conversions and a `round()` per pixel
            // (8M of them per 1080p frame), which cost ~13 ms per frame and pushed
            // a 200 ms fade to ~350 ms.
            let weight = (t.clamp(0.0, 1.0) * 256.0).round() as u32;
            let inv = 256 - weight;
            let (pairs_out, rest_out) = out.as_chunks_mut::<8>();
            let (pairs_old, rest_old) = old_frame.as_chunks::<8>();
            let (pairs_new, rest_new) = new_frame.as_chunks::<8>();
            for ((o, a), b) in pairs_out.iter_mut().zip(pairs_old).zip(pairs_new) {
                *o = blend_pair(*a, *b, inv, weight);
            }
            // A trailing pixel when the frame has an odd number of them.
            for ((o, a), b) in rest_out
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(rest_old.as_chunks::<4>().0)
                .zip(rest_new.as_chunks::<4>().0)
            {
                for c in 0..4 {
                    o[c] = ((a[c] as u32 * inv + b[c] as u32 * weight) >> 8) as u8;
                }
            }
        }
        Effect::Slide => {
            let w = w as usize;
            let h = h as usize;
            let shift = ((t * w as f64).round() as usize).min(w);
            if shift == 0 {
                out.copy_from_slice(old_frame);
                return;
            }
            if shift >= w {
                out.copy_from_slice(new_frame);
                return;
            }
            // `out` is the concatenation `old[shift..] ++ new[..shift]` (forward) or
            // `new[w-shift..] ++ old[..w-shift]` (backward), so each row is two
            // slice copies instead of a per-pixel branch over 2M pixels.
            for y in 0..h {
                let row = y * w * 4;
                let o = &mut out[row..row + w * 4];
                match dir {
                    Direction::Backward => {
                        let (head, tail) = o.split_at_mut(shift * 4);
                        head.copy_from_slice(&new_frame[row + (w - shift) * 4..row + w * 4]);
                        tail.copy_from_slice(&old_frame[row..row + (w - shift) * 4]);
                    }
                    _ => {
                        let (head, tail) = o.split_at_mut((w - shift) * 4);
                        head.copy_from_slice(&old_frame[row + shift * 4..row + w * 4]);
                        tail.copy_from_slice(&new_frame[row..row + shift * 4]);
                    }
                }
            }
        }
    }
}

/// Blend two 8-byte chunks (two RGBA pixels) of `old` towards `new`.
/// Bytes are blended independently: each weighted sum is at most
/// `255 * 256`, which fits in 16 bits, so no carry crosses a byte boundary.
fn blend_pair(old: [u8; 8], new: [u8; 8], inv: u32, weight: u32) -> [u8; 8] {
    const LO: u32 = 0x00ff_00ff; // bytes 0 and 2 of each pixel
    let mix = |a: u32, b: u32| -> u32 {
        let lo = (((a & LO) * inv + (b & LO) * weight) >> 8) & LO;
        let hi = ((((a >> 8) & LO) * inv + ((b >> 8) & LO) * weight) >> 8) & LO;
        lo | (hi << 8)
    };
    let a = u32::from_le_bytes([old[0], old[1], old[2], old[3]]);
    let b = u32::from_le_bytes([new[0], new[1], new[2], new[3]]);
    let first = mix(a, b).to_le_bytes();
    let a = u32::from_le_bytes([old[4], old[5], old[6], old[7]]);
    let b = u32::from_le_bytes([new[4], new[5], new[6], new[7]]);
    let second = mix(a, b).to_le_bytes();
    [
        first[0], first[1], first[2], first[3], second[0], second[1], second[2], second[3],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effect_names() {
        assert_eq!(Effect::from_name("slide"), Some(Effect::Slide));
        assert_eq!(Effect::from_name("FADE"), Some(Effect::Fade));
        assert_eq!(Effect::from_name("none"), Some(Effect::Cut));
        assert_eq!(Effect::from_name("wipe"), None);
    }

    /// The integer blend must agree with the linear definition at the endpoints
    /// and in the middle (it replaced a per-pixel f64 version for speed).
    #[test]
    fn fade_matches_linear_blend() {
        let (w, h) = (8u32, 4u32);
        let old: Vec<u8> = (0..(w * h * 4)).map(|i| (i * 7 % 251) as u8).collect();
        let new: Vec<u8> = (0..(w * h * 4))
            .map(|i| (255 - (i * 3 % 241)) as u8)
            .collect();
        let mut out = vec![0u8; old.len()];

        render_into(
            &old,
            &new,
            &mut out,
            w,
            h,
            Effect::Fade,
            Direction::Flat,
            0.0,
        );
        assert_eq!(out, old, "progress 0 must be the old frame");
        render_into(
            &old,
            &new,
            &mut out,
            w,
            h,
            Effect::Fade,
            Direction::Flat,
            1.0,
        );
        assert_eq!(out, new, "progress 1 must be the new frame");

        // 0.5 eased to 0.875 by ease-out cubic, so compare against the linear
        // definition at the same eased weight rather than a plain average.
        let progress = 0.5;
        let t = ease(progress);
        render_into(
            &old,
            &new,
            &mut out,
            w,
            h,
            Effect::Fade,
            Direction::Flat,
            progress,
        );
        for (i, (a, b)) in old.iter().zip(&new).enumerate() {
            let expected = (*a as f64 + (*b as f64 - *a as f64) * t).round() as i32;
            let got = out[i] as i32;
            assert!(
                (expected - got).abs() <= 1,
                "byte {i}: expected ~{expected}, got {got}"
            );
        }
    }

    /// Slide is two slice copies per row: old content shifted out, new content
    /// shifted in. Verify the exact arrangement for both directions.
    #[test]
    fn slide_rows_are_two_copies() {
        let (w, h) = (5u32, 2u32);
        let old: Vec<u8> = (0..(w * h * 4))
            .map(|i| if i % 4 == 3 { 255 } else { 10 })
            .collect();
        let new: Vec<u8> = (0..(w * h * 4))
            .map(|i| if i % 4 == 3 { 255 } else { 200 })
            .collect();
        // Progress 1.0 shifts by the full width; use a partial shift by choosing
        // the progress that yields exactly 2 columns after easing inversion.
        let shift = 2usize;
        // Solve ease(p) * w == shift numerically (ease is monotonic).
        let mut p = 0.0f64;
        while (ease(p) * w as f64).round() as usize != shift && p < 1.0 {
            p += 0.001;
        }
        let mut out = vec![0u8; old.len()];
        render_into(
            &old,
            &new,
            &mut out,
            w,
            h,
            Effect::Slide,
            Direction::Forward,
            p,
        );
        for y in 0..h as usize {
            let row = y * w as usize * 4;
            for x in 0..w as usize {
                let px = &out[row + x * 4..row + x * 4 + 4];
                // Forward: the old frame slides out to the left, so it occupies
                // the left part and the new frame enters on the right.
                if x < w as usize - shift {
                    assert_eq!(px[0], 10, "forward x={x} y={y} should be old");
                } else {
                    assert_eq!(px[0], 200, "forward x={x} y={y} should be new");
                }
            }
        }
        render_into(
            &old,
            &new,
            &mut out,
            w,
            h,
            Effect::Slide,
            Direction::Backward,
            p,
        );
        for y in 0..h as usize {
            let row = y * w as usize * 4;
            for x in 0..w as usize {
                let px = &out[row + x * 4..row + x * 4 + 4];
                // Backward mirrors it: new content comes in from the left.
                if x < shift {
                    assert_eq!(px[0], 200, "backward x={x} y={y} should be new");
                } else {
                    assert_eq!(px[0], 10, "backward x={x} y={y} should be old");
                }
            }
        }
    }

    #[test]
    fn directions() {
        assert_eq!(direction_for(None, 2), Direction::Flat);
        assert_eq!(direction_for(Some(1), 2), Direction::Forward);
        assert_eq!(direction_for(Some(3), 2), Direction::Backward);
        assert_eq!(direction_for(Some(2), 2), Direction::Flat);
    }

    #[test]
    fn fade_endpoints() {
        let old = vec![0u8; 4 * 4];
        let new = vec![255u8; 4 * 4];
        let mut out = vec![0u8; 4 * 4];
        render_into(
            &old,
            &new,
            &mut out,
            2,
            2,
            Effect::Fade,
            Direction::Flat,
            0.0,
        );
        assert!(out.iter().all(|&b| b == 0));
        render_into(
            &old,
            &new,
            &mut out,
            2,
            2,
            Effect::Fade,
            Direction::Flat,
            1.0,
        );
        assert!(out.iter().all(|&b| b == 255));
        render_into(
            &old,
            &new,
            &mut out,
            2,
            2,
            Effect::Cut,
            Direction::Flat,
            0.5,
        );
        assert!(out.iter().all(|&b| b == 255));
    }

    #[test]
    fn slide_endpoints_cover_all_pixels() {
        let old = vec![1u8; 8 * 4 * 4];
        let new = vec![2u8; 8 * 4 * 4];
        let mut out = vec![0u8; 8 * 4 * 4];
        for dir in [Direction::Forward, Direction::Backward, Direction::Flat] {
            render_into(&old, &new, &mut out, 8, 4, Effect::Slide, dir, 1.0);
            assert!(
                out.as_chunks::<4>().0.iter().all(|p| p == &[2, 2, 2, 2]),
                "{dir:?}"
            );
            render_into(&old, &new, &mut out, 8, 4, Effect::Slide, dir, 0.0);
            assert!(
                out.as_chunks::<4>().0.iter().all(|p| p == &[1, 1, 1, 1]),
                "{dir:?}"
            );
        }
    }
}
