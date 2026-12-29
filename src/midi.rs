//! MIDI to go with the pads: what was last played on them, and writing it
//! (or a chop's slices in their original order) as a MIDI file to drag into
//! the set.

use std::sync::atomic::{AtomicU64, Ordering};

/// Ticks per beat in the files.
const PPQ: f64 = 960.0;
/// Pad hits (and releases) remembered.
const EVENTS: usize = 512;
/// A pause this long, in beats, starts a new take: two bars.
const TAKE_GAP: f64 = 8.0;

/// A note, in beats from the start of the clip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Note {
    pub start: f64,
    pub length: f64,
    pub note: u8,
    /// 1..=127
    pub velocity: u8,
}

/// Notes and the clip's length in beats (whole bars).
#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    pub notes: Vec<Note>,
    pub beats: f64,
}

impl Clip {
    /// A standard MIDI file (format 0). It carries no tempo: Live would ask
    /// whether to change the set's.
    pub fn to_file(&self) -> Vec<u8> {
        let tick = |beats: f64| (beats.max(0.0) * PPQ).round() as u32;
        // (tick, note-off first at the same tick, note, velocity)
        let mut events: Vec<(u32, bool, u8, u8)> = Vec::new();
        for n in &self.notes {
            let on = tick(n.start);
            events.push((on, true, n.note, n.velocity.clamp(1, 127)));
            events.push((tick(n.start + n.length).max(on + 1), false, n.note, 0));
        }
        events.sort_by_key(|&(t, on, note, _)| (t, on, note));
        let mut track = Vec::new();
        let mut now = 0;
        for (t, on, note, velocity) in events {
            push_varlen(&mut track, t - now);
            now = t;
            track.extend_from_slice(&[if on { 0x90 } else { 0x80 }, note & 0x7f, velocity]);
        }
        push_varlen(&mut track, tick(self.beats).saturating_sub(now));
        track.extend_from_slice(&[0xff, 0x2f, 0x00]); // end of track
        let mut out = Vec::with_capacity(22 + track.len());
        out.extend_from_slice(b"MThd");
        out.extend_from_slice(&6u32.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // format 0
        out.extend_from_slice(&1u16.to_be_bytes()); // one track
        out.extend_from_slice(&(PPQ as u16).to_be_bytes());
        out.extend_from_slice(b"MTrk");
        out.extend_from_slice(&(track.len() as u32).to_be_bytes());
        out.extend_from_slice(&track);
        out
    }
}

/// A MIDI variable-length number.
fn push_varlen(out: &mut Vec<u8>, v: u32) {
    for shift in [21, 14, 7] {
        if v >> shift != 0 {
            out.push((v >> shift & 0x7f) as u8 | 0x80);
        }
    }
    out.push((v & 0x7f) as u8);
}

/// The last pad hits, written by the audio thread (never blocks) and read
/// by the window. A ring that overwrites its oldest entries, so it works
/// whether or not anyone ever reads it.
pub struct Played {
    /// Per event: when, on a clock that never jumps; the host's position
    /// (NaN while stopped); and note, velocity and on/off packed. All f64s
    /// as bits, in beats.
    events: Box<[[AtomicU64; 3]]>,
    /// Events written so far.
    head: AtomicU64,
    /// Events before this were played on other pads.
    from: AtomicU64,
}

impl Default for Played {
    fn default() -> Self {
        Self {
            events: (0..EVENTS).map(|_| std::array::from_fn(|_| AtomicU64::new(0))).collect(),
            head: AtomicU64::new(0),
            from: AtomicU64::new(0),
        }
    }
}

impl Played {
    /// Records a hit (velocity 0..1) or, with `None`, a release. Realtime-safe;
    /// one writer.
    pub fn push(&self, clock: f64, host: Option<f64>, note: u8, velocity: Option<f32>) {
        let head = self.head.load(Ordering::Relaxed);
        let velocity = velocity.map_or(0, |v| (v * 127.0).round().clamp(1.0, 127.0) as u64);
        let slot = &self.events[head as usize % EVENTS];
        slot[0].store(clock.to_bits(), Ordering::Relaxed);
        slot[1].store(host.unwrap_or(f64::NAN).to_bits(), Ordering::Relaxed);
        slot[2].store((note as u64) << 8 | velocity, Ordering::Relaxed);
        self.head.store(head + 1, Ordering::Release);
    }

    /// Forgets what was played: the pads mean something else now.
    pub fn clear(&self) {
        self.from.store(self.head.load(Ordering::Acquire), Ordering::Relaxed);
    }

    /// Bumped with every event, to notice new ones cheaply.
    pub fn count(&self) -> u64 {
        self.head.load(Ordering::Relaxed) - self.from.load(Ordering::Relaxed)
    }

    /// The last take: the hits since the last long pause. If the set was
    /// playing it keeps its place in the bar; otherwise it starts with its
    /// first note.
    pub fn take(&self) -> Option<Clip> {
        let head = self.head.load(Ordering::Acquire);
        let first = self.from.load(Ordering::Relaxed).max(head.saturating_sub(EVENTS as u64));
        let mut events: Vec<(f64, f64, u8, u8)> = (first..head)
            .map(|i| {
                let slot = &self.events[i as usize % EVENTS];
                let [clock, host, packed] = std::array::from_fn(|k| slot[k].load(Ordering::Relaxed));
                (f64::from_bits(clock), f64::from_bits(host), (packed >> 8) as u8, packed as u8)
            })
            .collect();
        // Drop any the audio thread wrote over while we read.
        let overwritten = (self.head.load(Ordering::Acquire) + 1).saturating_sub(EVENTS as u64).saturating_sub(first);
        events.drain(..(overwritten as usize).min(events.len()));

        // Back from the last hit to the last long pause.
        let hits: Vec<usize> = (0..events.len()).filter(|&i| events[i].3 > 0).collect();
        let mut begin = *hits.last()?;
        for &i in hits.iter().rev() {
            if events[begin].0 - events[i].0 > TAKE_GAP {
                break;
            }
            begin = i;
        }
        let (clock0, host0, ..) = events[begin];
        let into_bar = if host0.is_nan() { 0.0 } else { host0.rem_euclid(4.0) };
        // Just ahead of the bar line is on it, not a bar early.
        let into_bar = if into_bar > 3.75 { into_bar - 4.0 } else { into_bar };
        let at = |clock: f64| (clock - clock0 + into_bar).max(0.0);
        let last = at(events[*hits.last()?].0);
        let beats = ((last + 1e-6) / 4.0).floor() * 4.0 + 4.0;
        let mut notes = Vec::new();
        for i in begin..events.len() {
            let (clock, _, note, velocity) = events[i];
            if velocity == 0 {
                continue;
            }
            let off = events[i + 1..].iter().find(|e| e.2 == note).map_or(beats, |e| at(e.0));
            let start = at(clock);
            notes.push(Note { start, length: (off.min(beats) - start).max(0.05), note, velocity });
        }
        Some(Clip { notes, beats })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_file_bytes() {
        let clip = Clip {
            notes: vec![
                Note { start: 0.0, length: 1.0, note: 36, velocity: 100 },
                Note { start: 1.0, length: 0.5, note: 36, velocity: 90 },
            ],
            beats: 4.0,
        };
        let f = clip.to_file();
        assert_eq!(&f[..14], b"MThd\0\0\0\x06\0\0\0\x01\x03\xc0");
        assert_eq!(&f[14..18], b"MTrk");
        assert_eq!(u32::from_be_bytes(f[18..22].try_into().unwrap()) as usize, f.len() - 22);
        // The first note ends before the second (same pitch) begins, and
        // the track ends at the end of the bar: 3840 - 1440 = 2400 ticks.
        assert_eq!(
            &f[22..],
            [0, 0x90, 36, 100, 0x87, 0x40, 0x80, 36, 0, 0, 0x90, 36, 90, 0x83, 0x60, 0x80, 36, 0, 0x92, 0x60, 0xff, 0x2f, 0]
        );
    }

    #[test]
    fn take_is_the_hits_since_the_last_pause() {
        let p = Played::default();
        assert_eq!(p.take(), None);
        p.push(1.0, None, 40, Some(1.0)); // long before: another take
        p.push(1.5, None, 40, None);
        // Playing from bar 3, beat 2 (host beat 9).
        for (i, note) in [36u8, 37, 38].into_iter().enumerate() {
            let t = i as f64;
            p.push(20.0 + t, Some(9.0 + t), note, Some(0.5));
            p.push(20.5 + t, Some(9.5 + t), note, None);
        }
        let take = p.take().unwrap();
        assert_eq!(take.beats, 4.0);
        assert_eq!(take.notes.iter().map(|n| (n.start, n.length, n.note, n.velocity)).collect::<Vec<_>>(), [
            (1.0, 0.5, 36, 64),
            (2.0, 0.5, 37, 64),
            (3.0, 0.5, 38, 64)
        ]);
        p.clear();
        assert_eq!((p.take(), p.count()), (None, 0));
    }

    #[test]
    fn take_starts_at_its_first_note_when_stopped() {
        let p = Played::default();
        p.push(7.25, None, 36, Some(1.0));
        p.push(12.25, None, 37, Some(1.0)); // never released: to the end
        let take = p.take().unwrap();
        assert_eq!(take.beats, 8.0);
        assert_eq!((take.notes[0].start, take.notes[1].start, take.notes[1].length), (0.0, 5.0, 3.0));
    }

    #[test]
    fn a_note_just_before_the_bar_is_on_it() {
        let p = Played::default();
        p.push(0.0, Some(15.98), 36, Some(1.0));
        p.push(1.02, Some(17.0), 37, Some(1.0));
        let take = p.take().unwrap();
        assert_eq!((take.beats, take.notes[0].start), (4.0, 0.0));
        assert!((take.notes[1].start - 1.0).abs() < 1e-9);
    }

    #[test]
    fn keeps_the_newest_when_full() {
        let p = Played::default();
        for i in 0..2000 {
            p.push(i as f64 * 0.25, None, 36, Some(1.0));
        }
        let take = p.take().unwrap();
        assert!(take.notes.len() > 500 && take.notes.len() <= 512, "{}", take.notes.len());
    }
}
