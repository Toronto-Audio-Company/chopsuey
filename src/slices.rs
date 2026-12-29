//! Cutting a chop into slices for the pads: every beat, 1/8 or 1/16, or at
//! each hit.
//!
//! Slices are cut from the chop as it's played (already at the set's tempo
//! and pitch), so playing them in order gives the chop back exactly.

use crate::dsp;

/// Pads (and tiles) a sliced chop can fill: 4 bars of 1/16.
pub const MAX_SLICES: usize = 64;
/// Hits closer together than this are one hit.
const MIN_HIT_SECS: f32 = 0.07;
/// How far a hit has to stick out of the chop's onset strength (in standard
/// deviations) to get a slice.
const HIT_STRENGTH: f32 = 0.8;
/// A grid slice may start this much before or after its grid line, to catch
/// a hit that's played early or late.
const GRID_REACH_SECS: f32 = 0.03;
/// Smallest jump in level that counts as an attack (6 dB, as a power ratio).
const ATTACK_RISE: f32 = 4.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slicing {
    Off,
    Beats,
    Eighths,
    Sixteenths,
    Hits,
}

impl Slicing {
    pub const ALL: [Slicing; 5] = [Slicing::Off, Slicing::Beats, Slicing::Eighths, Slicing::Sixteenths, Slicing::Hits];

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or(Slicing::Off)
    }

    pub fn index(self) -> usize {
        self as usize
    }

    /// Grid step in beats (none for Off and Hits).
    fn step(self) -> Option<f64> {
        match self {
            Slicing::Beats => Some(1.0),
            Slicing::Eighths => Some(0.5),
            Slicing::Sixteenths => Some(0.25),
            Slicing::Off | Slicing::Hits => None,
        }
    }
}

/// Frames where the slices of `mono` (`beats` beats long) start: ascending,
/// the first always 0. Each slice runs to the next one's start.
pub fn slice_starts(mono: &[f32], sample_rate: u32, beats: f32, how: Slicing) -> Vec<usize> {
    let frames = mono.len();
    let mut starts = vec![0];
    if frames == 0 || how == Slicing::Off {
        return starts;
    }
    match how.step() {
        Some(step) if beats > 0.0 => {
            let step_frames = frames as f64 * step / beats as f64;
            // Never so far that it could reach a neighbour's hit.
            let reach = ((GRID_REACH_SECS * sample_rate as f32) as usize).min((step_frames / 4.0) as usize);
            for k in 1..MAX_SLICES {
                let line = (k as f64 * step_frames).round() as usize;
                // A last sliver (a free-length chop) stays with its neighbour.
                if line as f64 + step_frames * 0.1 >= frames as f64 {
                    break;
                }
                starts.push(attack_near(mono, sample_rate, line, reach).unwrap_or(line));
            }
        }
        Some(_) => {}
        None => starts.extend(hits(mono, sample_rate)),
    }
    starts.dedup();
    starts
}

/// The hits in `mono` after the very start, at most `MAX_SLICES - 1`, the
/// strongest if there are more.
fn hits(mono: &[f32], sample_rate: u32) -> Vec<usize> {
    let hop = dsp::hop_size(sample_rate);
    let mut flux = Vec::new();
    let mut prev: Vec<f32> = Vec::new();
    dsp::stft_log_mags(mono, sample_rate, hop, |_, mag| {
        flux.push(if prev.is_empty() { 0.0 } else { mag.iter().zip(&prev).map(|(m, p)| (m - p).max(0.0)).sum() });
        prev.clear();
        prev.extend_from_slice(mag);
    });
    let strength = dsp::detrend(&flux, 25);
    let sd = (strength.iter().map(|v| v * v).sum::<f32>() / strength.len().max(1) as f32).sqrt();
    if sd <= 1e-6 {
        return Vec::new();
    }
    let gap = (MIN_HIT_SECS * 100.0) as usize;
    let first = (MIN_HIT_SECS * sample_rate as f32) as usize;
    let reach = (0.025 * sample_rate as f32) as usize;
    let mut found: Vec<(usize, f32)> = Vec::new(); // (frame, strength)
    for i in 1..strength.len() {
        let around = &strength[i.saturating_sub(gap)..(i + gap + 1).min(strength.len())];
        if strength[i] < sd * HIT_STRENGTH || around.iter().any(|&v| v > strength[i]) {
            continue;
        }
        // The window's middle, then the attack itself to the millisecond.
        let near = i * hop + dsp::fft_size(sample_rate) / 2;
        let at = attack_near(mono, sample_rate, near, reach).unwrap_or(near);
        if at >= first && at + first <= mono.len() && found.last().is_none_or(|&(p, _)| at >= p + first) {
            found.push((at, strength[i]));
        }
    }
    if found.len() > MAX_SLICES - 1 {
        found.sort_by(|a, b| b.1.total_cmp(&a.1));
        found.truncate(MAX_SLICES - 1);
        found.sort_by_key(|&(at, _)| at);
    }
    found.into_iter().map(|(at, _)| at).collect()
}

/// Where the sharpest rise in level within `reach` frames of `at` begins
/// (just before it, so the attack isn't clipped), if anything there rises
/// sharply enough to be an attack.
fn attack_near(mono: &[f32], sample_rate: u32, at: usize, reach: usize) -> Option<usize> {
    let ms = (sample_rate as usize / 1000).max(1);
    let power = |a: usize, b: usize| {
        let w = &mono[a.min(mono.len())..b.min(mono.len())];
        w.iter().map(|x| x * x).sum::<f32>() / w.len().max(1) as f32
    };
    let (from, to) = (at.saturating_sub(reach).max(5 * ms), (at + reach).min(mono.len().saturating_sub(3 * ms)));
    let mut best = (ATTACK_RISE, None);
    let mut p = from;
    while p < to {
        let after = power(p, p + 3 * ms);
        // Silence to near-silence isn't an attack.
        let rise = after / (power(p - 5 * ms, p) + 1e-7);
        if after > 1e-5 && rise > best.0 {
            best = (rise, Some(p));
        }
        p += ms / 2 + 1;
    }
    best.1.map(|p| p.saturating_sub(ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: u32 = 48_000;

    /// Decaying noise-like hits at `times` seconds.
    fn drums(times: &[f32], secs: f32) -> Vec<f32> {
        let mut out = vec![0.0f32; (secs * SR as f32) as usize];
        for &t in times {
            let at = (t * SR as f32) as usize;
            for i in 0..(SR as usize / 5).min(out.len() - at) {
                let s = i as f32 / SR as f32;
                out[at + i] += 0.6 * (-s * 30.0).exp() * ((i * 7919 % 1000) as f32 / 500.0 - 1.0);
            }
        }
        out
    }

    fn near(starts: &[usize], times: &[f32]) {
        assert_eq!(starts.len(), times.len(), "{starts:?} vs {times:?}");
        for (&s, &t) in starts.iter().zip(times) {
            let off = s as f32 / SR as f32 - t;
            assert!((-0.004..=0.0005).contains(&off), "slice at {} s for a hit at {t} s", s as f32 / SR as f32);
        }
    }

    #[test]
    fn grid_slices_divide_the_chop() {
        // Silence: exactly on the grid. One bar at 120 BPM is 2 s.
        let quiet = vec![0.0; 2 * SR as usize];
        assert_eq!(slice_starts(&quiet, SR, 4.0, Slicing::Beats), [0, 24_000, 48_000, 72_000]);
        assert_eq!(slice_starts(&quiet, SR, 4.0, Slicing::Eighths).len(), 8);
        assert_eq!(slice_starts(&quiet, SR, 4.0, Slicing::Sixteenths).len(), 16);
        assert_eq!(slice_starts(&quiet, SR, 4.0, Slicing::Off), [0]);
        // 3.05 beats: the last sliver isn't a slice of its own.
        assert_eq!(slice_starts(&quiet, SR, 3.05, Slicing::Beats).len(), 3);
        // Never more than there are pads.
        assert_eq!(slice_starts(&quiet, SR, 64.0, Slicing::Sixteenths).len(), MAX_SLICES);
        assert_eq!(slice_starts(&[], SR, 4.0, Slicing::Beats), [0]);
    }

    #[test]
    fn grid_slices_catch_early_and_late_hits() {
        // Beats of 0.5 s, the snare 20 ms late and the last hit 15 ms early.
        let times = [0.0, 0.52, 1.0, 1.485];
        near(&slice_starts(&drums(&times, 2.0), SR, 4.0, Slicing::Beats)[1..], &times[1..]);
    }

    #[test]
    fn hits_are_found_to_the_millisecond() {
        let times = [0.0, 0.31, 0.62, 0.75, 1.1, 1.52];
        let starts = slice_starts(&drums(&times, 2.0), SR, 4.0, Slicing::Hits);
        assert_eq!(starts[0], 0);
        near(&starts[1..], &times[1..]);
        assert_eq!(slice_starts(&vec![0.0; 96_000], SR, 4.0, Slicing::Hits), [0], "nothing in silence");
        // The next bar's downbeat, just caught by the end of the chop, isn't
        // a slice: it would be a click on a pad of its own.
        near(&slice_starts(&drums(&[0.0, 1.0, 1.98], 2.0), SR, 4.0, Slicing::Hits)[1..], &[1.0]);
    }
}
