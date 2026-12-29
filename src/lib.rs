use crate::safety::LockExt;
use atomic_float::{AtomicF32, AtomicF64};
use nih_plug::prelude::*;
use nih_plug_vizia::ViziaState;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub mod audio_file;
pub mod bpm;
pub mod chops;
pub mod dsp;
mod dialog;
mod drag;
pub mod key;
pub mod library;
#[macro_use]
pub mod log;
mod editor;
mod wave;
mod logo;
pub mod loops;
pub mod midi;
pub mod one_shots;
pub mod safety;
pub mod slices;
pub mod stems;
pub mod update;

use library::{Library, SongEdits};
use loops::{LoopAsset, Pitch, RenderedLoop};
use slices::Slicing;

/// Wait this long after the tempo stops changing before re-stretching, so
/// dragging the tempo in Ableton doesn't queue up dozens of renders.
const RENDER_DEBOUNCE_SECS: f32 = 0.15;
/// Fade time for the preview on/off switch, to avoid clicks.
const PREVIEW_FADE_SECS: f32 = 0.01;
/// Fade-in of a pad hit: just enough not to click, so a drum keeps its attack.
const PAD_ATTACK_SECS: f32 = 0.001;

/// Transport info the audio thread writes and the GUI reads.
///
/// The audio thread must never block, so everything here is a lock-free atomic.
pub struct HostTransport {
    /// Project tempo in BPM. 0.0 until the host has told us anything.
    pub tempo: AtomicF32,
    pub playing: AtomicBool,
    /// Playhead position in quarter notes since the start of the song.
    pub pos_beats: AtomicF64,
    pub time_sig_numerator: AtomicI32,
    pub time_sig_denominator: AtomicI32,
}

impl Default for HostTransport {
    fn default() -> Self {
        Self {
            tempo: AtomicF32::new(0.0),
            playing: AtomicBool::new(false),
            pos_beats: AtomicF64::new(0.0),
            time_sig_numerator: AtomicI32::new(4),
            time_sig_denominator: AtomicI32::new(4),
        }
    }
}

/// The loop the user picked, and the tempo it was recorded at.
#[derive(Clone, PartialEq)]
pub struct Selection {
    pub key: String,
    /// `None` for the built-in test loop.
    pub path: Option<PathBuf>,
    pub name: String,
    pub bpm: f32,
    /// A chop of this song instead of the whole file.
    pub chop: Option<ChopSel>,
    /// Which stems to hear (bit i = `stems::STEM_NAMES[i]`). `ALL_STEMS`
    /// plays the original file; anything else needs the song's stems.
    pub stem_mask: u8,
}

/// Every stem on: the original audio.
pub const ALL_STEMS: u8 = 0b1111;

/// Where stem separation is for the selected song.
#[derive(Clone, Debug, PartialEq)]
pub enum StemState {
    Idle,
    /// Reading cached stems from disk.
    Loading,
    /// Separating; progress is in `Shared::stem_progress`.
    Splitting,
    Ready,
    Failed(String),
}

#[derive(Clone, PartialEq)]
pub struct ChopSel {
    /// Index in the song's chop list, or `NO_TILE`.
    pub index: usize,
    /// Number shown to the user, counted within chops of the same length.
    pub number: usize,
    pub chop: chops::Chop,
}

/// `ChopSel::index` of a chop that isn't in the song's list (picked in the
/// waveform and not kept).
pub const NO_TILE: usize = usize::MAX;

impl Selection {
    fn builtin() -> Self {
        Self {
            key: library::BUILTIN_KEY.into(),
            path: None,
            name: "Test Loop".into(),
            bpm: 120.0,
            chop: None,
            stem_mask: ALL_STEMS,
        }
    }

    /// Key of the audio this selection plays: the file or one chop of it,
    /// and which stems.
    pub fn render_key(&self) -> String {
        let mut key = match &self.chop {
            Some(c) => format!("{}#{}-{}", self.key, c.chop.start, c.chop.end),
            None => self.key.clone(),
        };
        if self.stem_mask != ALL_STEMS {
            key += &format!("|stems{:04b}", self.stem_mask);
        }
        key
    }

    /// " (drums+bass)" when only some stems are on, else "".
    pub fn stems_suffix(&self) -> String {
        if self.stem_mask == ALL_STEMS {
            return String::new();
        }
        let on: Vec<&str> = (0..4).filter(|i| self.stem_mask & (1 << i) != 0).map(|i| stems::STEM_NAMES[i]).collect();
        format!(" ({})", on.join("+"))
    }
}

/// A decoded audio file (interleaved stereo).
pub struct Source {
    pub samples: Arc<Vec<f32>>,
    pub sample_rate: u32,
}

impl Source {
    pub fn frames(&self) -> usize {
        self.samples.len() / 2
    }
}

/// The selected song, analysed: its waveform, beats and bars, and chops.
#[derive(Clone)]
pub struct SongView {
    pub key: String,
    pub bpm: f32,
    pub frames: usize,
    pub sample_rate: u32,
    /// (min, max) of the mono signal for every `PEAK_FRAMES` frames.
    pub peaks: Arc<Vec<(f32, f32)>>,
    /// Frames where beats and bars start.
    pub beats: Vec<usize>,
    pub bar_starts: Vec<usize>,
    /// Where the user said bars start, as this was analysed.
    pub bar_fixes: Vec<usize>,
    /// Bar-aligned chops, then the one-shots (`bars == one_shots::ONE_SHOT`),
    /// then the user's own (`bars == chops::MINE`).
    pub chops: Vec<chops::Chop>,
    /// Stem mask of the audio the one-shots were found in: they follow the
    /// stem switches (solo the horns and their blasts are one-shots).
    pub one_shot_mask: u8,
}

impl SongView {
    /// The range of `chops` in group `bars` (1, 2, 4, one-shots, mine).
    pub fn group(&self, bars: usize) -> std::ops::Range<usize> {
        let start = self.chops.iter().position(|c| c.bars == bars).unwrap_or(0);
        start..start + self.chops[start..].iter().take_while(|c| c.bars == bars).count()
    }

    /// The selection of `chop`: with its tile, if it has one.
    fn select(&self, chop: chops::Chop) -> ChopSel {
        let group = self.group(chop.bars);
        match self.chops[group.clone()].iter().position(|c| (c.start, c.end) == (chop.start, chop.end)) {
            Some(i) => ChopSel { index: group.start + i, number: i + 1, chop: self.chops[group.start + i].clone() },
            None => ChopSel { index: NO_TILE, number: 0, chop },
        }
    }

    /// A chop from `start` to `end`, picked by the user.
    fn picked(&self, start: usize, end: usize) -> chops::Chop {
        chops::picked(&self.beats, &self.bar_starts, start, end.min(self.frames), self.sample_rate, self.bpm)
    }

    /// Replaces the user's chops (last in the list) with those in `edits`.
    fn set_mine(&mut self, edits: &SongEdits) {
        self.chops.retain(|c| c.bars != chops::MINE);
        for &(start, end) in &edits.chops {
            if start < end && end <= self.frames {
                let chop = self.picked(start, end);
                self.chops.push(chop);
            }
        }
    }

    /// The range picked by dragging from `anchor` to `to`, in order: on the
    /// beat and at least one beat long, or `free` of the beats and at least
    /// 50 ms.
    pub fn range(&self, anchor: usize, to: usize, free: bool) -> (usize, usize) {
        let to = to.min(self.frames);
        if free || self.beats.len() < 2 {
            let min = self.sample_rate as usize / 20;
            return match to >= anchor {
                true => (anchor, to.max(anchor + min).min(self.frames)),
                false => (to.min(anchor.saturating_sub(min)), anchor),
            };
        }
        let half_beat = 30.0 / self.bpm.max(1.0) * self.sample_rate as f32;
        let snapped = self.snap(to);
        if snapped.abs_diff(anchor) as f32 >= half_beat {
            return (anchor.min(snapped), anchor.max(snapped));
        }
        // Back at the start: one beat, on the side the pointer is.
        let i = chops::nearest(&self.beats, anchor).unwrap_or(0);
        match (self.beats.get(i + 1), i.checked_sub(1).map(|j| self.beats[j])) {
            (Some(&next), _) if to >= anchor => (anchor, next),
            (_, Some(previous)) => (previous, anchor),
            (Some(&next), None) => (anchor, next),
            (None, None) => (anchor, self.frames),
        }
    }

    /// `range` moved so that it starts at (the beat nearest to) `start`,
    /// keeping its number of beats.
    pub fn moved(&self, (from, to): (usize, usize), start: usize, free: bool) -> (usize, usize) {
        let near = |x: usize| chops::nearest(&self.beats, x);
        let on_beats = near(from).zip(near(to)).filter(|&(a, b)| b > a && self.beats[a] == from && self.beats[b] == to);
        match (on_beats, near(start)) {
            (Some((a, b)), Some(i)) if !free => {
                let i = i.min(self.beats.len() - 1 - (b - a));
                (self.beats[i], self.beats[i + b - a])
            }
            _ => {
                let start = if free { start } else { self.snap(start) };
                let start = start.min(self.frames.saturating_sub(to - from));
                (start, start + (to - from))
            }
        }
    }

    /// Frame of the beat nearest to `frame`.
    pub fn snap(&self, frame: usize) -> usize {
        chops::nearest(&self.beats, frame).map_or(frame, |i| self.beats[i])
    }

    /// The `bars` bars from the bar `frame` is in: the suggested chop there
    /// if there is one, else one made for it.
    pub fn bars_at(&self, frame: usize, bars: usize) -> Option<chops::Chop> {
        let bar = self.bar_starts.partition_point(|&b| b <= frame).saturating_sub(1);
        let start = *self.bar_starts.get(bar)?;
        if let Some(c) = self.chops.iter().find(|c| c.bars == bars && c.start == start) {
            return Some(c.clone());
        }
        let beat = chops::nearest(&self.beats, start)?;
        // Fewer at the very end of the song.
        let end = self.beats.get(beat + bars * 4).or(self.beats.last()).copied()?;
        (end > start).then(|| self.picked(start, end))
    }
}

/// Frames per entry of `SongView::peaks`: fine enough to draw a short
/// one-shot, or a beat across the window.
pub const PEAK_FRAMES: usize = 64;

const OVERVIEW_POINTS: usize = 1200;
/// Points in a slice tile's waveform.
const SLICE_OVERVIEW_POINTS: usize = 200;

/// (min, max) of the mono mix of interleaved stereo `x` in `points` equal
/// slices, without building the mono signal first. Same values as
/// `min_max_overview` on `(l + r) * 0.5`.
fn min_max_overview_stereo(x: &[f32], points: usize) -> Vec<(f32, f32)> {
    let frames = x.len() / 2;
    let bucket = frames.div_ceil(points).max(1);
    x.chunks(bucket * 2)
        .map(|c| {
            c.chunks_exact(2).fold((0.0f32, 0.0f32), |(lo, hi), f| {
                let v = (f[0] + f[1]) * 0.5;
                (lo.min(v), hi.max(v))
            })
        })
        .collect()
}

/// `SongView::peaks` of the sum of the stems in `mask`, without mixing them
/// into a buffer first.
fn mixed_peaks(stems: &stems::Stems, mask: u8) -> Vec<(f32, f32)> {
    let frames = stems.stems[0].len() / 2;
    let on: Vec<&[f32]> = (0..4).filter(|i| mask & (1 << i) != 0).map(|i| &stems.stems[i][..]).collect();
    let blocks: Vec<usize> = (0..frames.div_ceil(PEAK_FRAMES * 4096)).collect();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let parts = library::parallel_map(&blocks, threads, |&b| {
        let end = ((b + 1) * PEAK_FRAMES * 4096).min(frames);
        let mut out = Vec::with_capacity(4096);
        let mut f = b * PEAK_FRAMES * 4096;
        while f < end {
            let stop = (f + PEAK_FRAMES).min(end);
            let (mut lo, mut hi) = (0.0f32, 0.0f32);
            for g in f..stop {
                let v = on.iter().map(|s| s[g * 2] + s[g * 2 + 1]).sum::<f32>() * 0.5;
                lo = lo.min(v);
                hi = hi.max(v);
            }
            out.push((lo, hi));
            f = stop;
        }
        Some(out)
    });
    parts.concat()
}

/// (min, max) of every `bucket` samples of `x`.
fn peaks_of(x: &[f32], bucket: usize) -> Vec<(f32, f32)> {
    x.chunks(bucket).map(|c| c.iter().fold((0.0f32, 0.0f32), |(lo, hi), &v| (lo.min(v), hi.max(v)))).collect()
}
/// Files at least this long (and not whole-bar loops) get chop analysis.
pub const SONG_MIN_SECS: f32 = 20.0;
/// Non-loop files longer than this are stretched on their own thread so
/// they don't hold up quick renders (chops) queued behind them.
const LONG_RENDER_SECS: f32 = 20.0;
/// Seconds of a long render's start (in the original file) stretched and
/// played first, while the rest stretches.
const START_RENDER_SECS: f32 = 10.0;

/// State shared by the audio thread, the background render thread and the GUI.
pub struct Shared {
    pub transport: HostTransport,
    pub library: Arc<Library>,
    /// What the GUI wants playing. Read by the render thread.
    pub selection: Mutex<Selection>,
    /// Decoded audio of the selected file, by key.
    source: Mutex<Option<(String, Arc<Source>)>>,
    /// Render-thread cache of the selection's audio at its original tempo.
    loaded: Mutex<Option<(Selection, Arc<LoopAsset>)>>,
    /// Analysis of the selected song, if it is one. Check `key` before use.
    pub song_view: Mutex<Option<Arc<SongView>>>,
    /// Bumped when `song_view` changes, so the GUI redraws.
    pub song_view_version: AtomicU64,
    /// "key@bpm" of the chop analysis running now, if any.
    analysing: Mutex<Option<String>>,
    /// `loops::key_hash` of the clip the GUI last asked for (0: any). The
    /// audio thread plays a render only if it's that clip.
    pub wanted_key: AtomicU64,
    /// What the current / in-progress pad set was built for (see
    /// `refresh_pads`), and the queue that hands sets to the audio thread.
    pads_sig: Mutex<String>,
    to_audio_pads: Mutex<rtrb::Producer<Arc<PadSet>>>,
    pad_garbage: Mutex<rtrb::Consumer<Arc<PadSet>>>,
    /// Bit k set: pad k (the k-th tile shown) is held. Tiles past 63 don't
    /// light up.
    pub pads_down: AtomicU64,
    /// The set the pads have, for the window (slice tiles, dragging them
    /// all out). `None` while one is being rendered.
    pad_set: Mutex<Option<Arc<PadSet>>>,
    /// Slice tiles to show: 0 when nothing is being sliced. Stays while the
    /// slices are being cut again, so the tiles don't flicker.
    pub slice_tiles: AtomicUsize,
    /// The part of the song the waveform shows: (song key, first frame, last
    /// frame). Here so closing the window or a new analysis doesn't undo it.
    wave_range: Mutex<(String, f64, f64)>,
    /// Bumped when `pad_set` changes.
    pub pads_version: AtomicU64,
    /// What the pads stand for, whatever the tempo: when it changes, what
    /// was played on them no longer applies.
    pads_meaning: Mutex<String>,
    /// How the selected chop is sliced across the pads (`Slicing::index`).
    slicing: AtomicUsize,
    /// What was last played on the pads.
    pub played: midi::Played,
    /// A slice tile pressed in the window, for the audio thread to play as
    /// if its pad was hit: press count << 8 | pad...
    gui_press: AtomicU64,
    /// ...and the count of the press that was let go of.
    gui_release: AtomicU64,
    /// The audio thread hit a bug and went silent (see `process`). The GUI
    /// says so; re-initialising the plugin clears it.
    pub audio_fault: AtomicBool,
    /// Saved with the Live set (the same Arc as the persisted param field).
    pub session: Arc<Mutex<SessionState>>,
    /// The session state currently in effect (last restored or saved). When
    /// `session` differs, the host has loaded new state that needs applying.
    applied_session: Mutex<SessionState>,
    /// A chop to re-select once the restored song has been analysed (true:
    /// one the user picked in the waveform).
    restore_chop: Mutex<Option<(String, usize, usize, bool)>>,
    /// The user's chops and bar fixes for a song, by key. Saved with the set
    /// too, so its pads don't change when they're edited in another set.
    edits: Mutex<(String, SongEdits)>,
    /// Tile of the selection: its index in `song_view.chops`, -1 for the
    /// whole file, -2 for a chop without a tile.
    pub selected_tile: std::sync::atomic::AtomicI64,
    /// Gain that plays the selected sample at a matched loudness (1.0 if
    /// unknown). Previews only; exports are untouched.
    pub preview_gain: AtomicF32,
    /// The host's sample rate (0 until known); renders are converted to it.
    pub host_rate: std::sync::atomic::AtomicU32,
    /// Transpose (semitones) and Detune (cents) applied to every render.
    transpose: AtomicI32,
    detune: AtomicI32,
    /// Match the tempo by changing speed (see `Pitch::repitch`).
    repitch: AtomicBool,
    /// Chop length (bars) shown in the chop grid. Kept here so it survives
    /// closing the window.
    pub chop_length: AtomicUsize,
    /// The stem switches (bit i = `stems::STEM_NAMES[i]`). Kept across
    /// songs; applied once a song's stems are ready.
    pub stem_switches: AtomicU8,
    /// Separated stems of the selected song, by key.
    stems: Mutex<Option<(String, Arc<stems::Stems>)>>,
    /// The song's waveform mixed from stems: (song key, mask, peaks).
    mixed_peaks: Mutex<Option<(String, u8, Arc<Vec<(f32, f32)>>)>>,
    /// Separation status for `stem_state.0` (a song key).
    pub stem_state: Mutex<(String, StemState)>,
    /// 0..1 while splitting.
    pub stem_progress: AtomicF32,
    /// The running split: song key and its cancel flag.
    stem_job: Mutex<Option<(String, Arc<AtomicBool>)>>,
    /// Preview position within the selected song (0..1), or -1 when not playing.
    pub playhead: AtomicF32,
    /// Serialises publishing renders, which can finish on two threads.
    publish_lock: Mutex<()>,
    /// Id of the newest render request. Queued requests with an older id are
    /// skipped, since a newer tempo or loop superseded them.
    latest_request: AtomicU64,
    /// Id of the request the current render came from.
    rendered_request: AtomicU64,
    /// Tempo of the most recently finished render, 0.0 before the first one.
    pub rendered_bpm: AtomicF32,
    pub render_error: Mutex<Option<String>>,
    /// Whether the loop preview is playing. GUI-only state rather than a host
    /// parameter: it isn't saved with the set, doesn't create undo steps, and
    /// is switched off when the window closes or Ableton's transport stops.
    pub preview: AtomicBool,
    /// Latest render, for the GUI (export / drag). Never touched by the audio thread.
    current: Mutex<Option<Arc<RenderedLoop>>>,
    /// Waveform of `current`: (min, max) in `OVERVIEW_POINTS` slices.
    current_overview: Mutex<Arc<Vec<(f32, f32)>>>,
    /// The render most recently written to disk, and where.
    exported: Mutex<Option<(Arc<RenderedLoop>, PathBuf)>>,
    /// New renders travel to the audio thread through this lock-free queue...
    to_audio: Mutex<rtrb::Producer<Arc<RenderedLoop>>>,
    /// ...and the ones it replaces come back here, so their memory is freed
    /// on the render thread instead of the audio thread.
    garbage: Mutex<rtrb::Consumer<Arc<RenderedLoop>>>,
}

impl Shared {
    /// Makes sure the audio thread has pads for what's selected, at the host
    /// tempo (rendered here, on a background thread, in parallel): the
    /// selected chop's slices if it's being sliced, else the chop tiles
    /// shown, or "play the current clip" for a loop or short sample. Cheap
    /// when nothing changed.
    pub fn refresh_pads(self: &Arc<Self>) {
        let tempo = self.transport.tempo.load(Ordering::Relaxed);
        let selection = self.selection.locked().clone();
        let length = self.chop_length.load(Ordering::Relaxed);
        let view = self.song_view.locked().clone().filter(|v| v.key == selection.key);
        let slicing = self.slicing_of(&selection);
        let tiles = view.as_ref().map(|v| v.group(length));
        let meaning = match (&view, &tiles) {
            _ if slicing != Slicing::Off => {
                let chop = selection.chop.as_ref().map(|c| (c.chop.start, c.chop.end));
                format!("{}|{}|{chop:?}|{slicing:?}", selection.key, selection.bpm)
            }
            (Some(v), Some(tiles)) => {
                let spans: Vec<_> = v.chops[tiles.clone()].iter().map(|c| (c.start, c.end)).collect();
                format!("{}|{}|{spans:?}", v.key, v.bpm)
            }
            _ => "current".to_string(),
        };
        let sig = if meaning == "current" || tempo <= 0.0 {
            "current".to_string()
        } else {
            let rate = self.host_rate.load(Ordering::Relaxed);
            format!("{meaning}|{}|{rate}|{tempo}|{:?}", selection.stem_mask, self.pitch())
        };
        {
            let mut built = self.pads_sig.locked();
            if *built == sig {
                return;
            }
            *built = sig.clone();
        }
        if slicing == Slicing::Off {
            self.slice_tiles.store(0, Ordering::Relaxed);
        }
        {
            let mut old = self.pads_meaning.locked();
            if *old != meaning {
                *old = meaning;
                self.played.clear();
            }
        }
        if sig == "current" {
            self.send_pads(PadSet { play_current: true, ..PadSet::default() });
            return;
        }
        // Silence the old pads at once, then render the new ones.
        self.send_pads(PadSet::default());
        let shared = self.clone();
        crate::safety::spawn("tempo-sampler-pads", move || {
            let set = match (slicing, &view) {
                (Slicing::Off, Some(view)) => shared.chop_pads(&selection, view, tiles.unwrap_or_default(), tempo),
                (Slicing::Off, None) => None,
                _ => shared.slice_pads(&selection, slicing, tempo),
            };
            let set = set.unwrap_or(PadSet { play_current: view.is_none(), ..PadSet::default() });
            let built = shared.pads_sig.locked();
            if *built == sig {
                shared.send_pads(set); // else superseded while rendering
            }
        });
    }

    fn send_pads(&self, set: PadSet) {
        while self.pad_garbage.locked().pop().is_ok() {}
        if set.slices.is_some() {
            self.slice_tiles.store(set.clips.len(), Ordering::Relaxed);
        }
        let set = Arc::new(set);
        *self.pad_set.locked() = (!set.clips.is_empty()).then(|| set.clone());
        self.pads_version.fetch_add(1, Ordering::Relaxed);
        let _ = self.to_audio_pads.locked().push(set);
    }

    /// The set the pads have, unless it's still being rendered (or they
    /// just play the current clip).
    pub fn pad_set(&self) -> Option<Arc<PadSet>> {
        self.pad_set.locked().clone()
    }

    /// Pads that play the chop tiles `tiles` of `view`.
    fn chop_pads(&self, selection: &Selection, view: &SongView, tiles: std::ops::Range<usize>, tempo: f32) -> Option<PadSet> {
        let src = self.source(selection).ok()?;
        let total = view.frames.max(1) as f32;
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        let indices: Vec<usize> = tiles.clone().collect();
        let clips = library::parallel_map(&indices, threads, |&i| {
            let chop = view.chops[i].clone();
            let mut sel = selection.clone();
            sel.chop = Some(ChopSel { index: i, number: i - tiles.start + 1, chop: chop.clone() });
            // Never dropped: pad k has to stay tile k.
            let clip = self.make_asset(&sel, &src).map(|asset| {
                let mut r = self.at_host_rate(asset.stretch_to(tempo));
                r.span = Some((chop.start as f32 / total, chop.end as f32 / total));
                Arc::new(r)
            });
            Some(clip)
        });
        let clips: Vec<Arc<RenderedLoop>> = clips.into_iter().collect::<Result<_, _>>().ok()?;
        let first = view.chops.get(tiles.start)?;
        let what = match first.bars {
            one_shots::ONE_SHOT => "one shots".to_string(),
            chops::MINE => "my chops".to_string(),
            1 => "1 bar chops".to_string(),
            n => format!("{n} bar chops"),
        };
        let names = tiles
            .map(|i| match view.chops[i].bars {
                one_shots::ONE_SHOT => "one shot".to_string(),
                _ => format!("bar {}", view.chops[i].position()),
            })
            .collect();
        Some(PadSet {
            folder: format!("{} - {what}{}", selection.name, selection.stems_suffix()),
            names,
            clips,
            gain: self.loudness_gain(&selection.key),
            tempo,
            ..PadSet::default()
        })
    }

    /// Pads that play the selection's slices.
    fn slice_pads(&self, selection: &Selection, slicing: Slicing, tempo: f32) -> Option<PadSet> {
        let whole = match self.current().filter(|r| self.is_render_of(r, selection, tempo)) {
            Some(r) => r,
            None => {
                let src = self.source(selection).ok()?;
                let asset = self.make_asset(selection, &src).ok()?;
                if !asset.is_loop && src.frames() as f32 > SONG_MIN_SECS * src.sample_rate as f32 && selection.chop.is_none() {
                    return None; // a whole song that isn't analysed yet
                }
                let mut r = self.at_host_rate(asset.stretch_to(tempo));
                r.span = self.span_of(selection);
                Arc::new(r)
            }
        };
        let mono: Vec<f32> = whole.samples.chunks_exact(2).map(|f| (f[0] + f[1]) * 0.5).collect();
        let starts = slices::slice_starts(&mono, whole.sample_rate, whole.beats, slicing);
        let clips: Vec<Arc<RenderedLoop>> = (0..starts.len())
            .map(|k| {
                let end = starts.get(k + 1).copied().unwrap_or(whole.frames());
                // Cut from a stretched chop, so its tempo is worth knowing.
                let name = format!("{} - slice {:02} - {}", whole.name, k + 1, loops::bpm_label(whole.bpm));
                Arc::new(whole.slice(starts[k], end, &name))
            })
            .collect();
        Some(PadSet {
            folder: format!("{} - slices", whole.name),
            names: vec!["slice".to_string(); clips.len()],
            overviews: clips.iter().map(|c| min_max_overview_stereo(&c.samples, SLICE_OVERVIEW_POINTS)).collect(),
            slices: Some(SliceInfo { starts, frames: whole.frames(), beats: whole.beats }),
            clips,
            gain: self.loudness_gain(&selection.key),
            tempo,
            ..PadSet::default()
        })
    }

    /// Whether `r` is `selection`, complete, at `tempo` and the current pitch.
    fn is_render_of(&self, r: &RenderedLoop, selection: &Selection, tempo: f32) -> bool {
        r.key == selection.render_key() && (r.bpm - tempo).abs() < 1e-3 && !r.partial && r.pitch == self.pitch()
    }

    /// A song by an earlier analysis or as saved with the set, even if it
    /// hasn't been analysed (again) yet.
    fn is_known_song(&self, key: &str) -> bool {
        let session = self.session.locked();
        session.is_song && session.key == key
    }

    pub fn slicing(&self) -> Slicing {
        Slicing::from_index(self.slicing.load(Ordering::Relaxed))
    }

    /// How `selection` is sliced: a chop, or a file that isn't a song, can
    /// be; a whole song or a one-shot can't.
    fn slicing_of(&self, selection: &Selection) -> Slicing {
        let song = || {
            self.song_view.locked().as_ref().is_some_and(|v| v.key == selection.key) || self.is_known_song(&selection.key)
        };
        match &selection.chop {
            Some(c) if c.chop.bars == one_shots::ONE_SHOT => Slicing::Off,
            None if song() => Slicing::Off,
            _ => self.slicing(),
        }
    }

    /// How what's selected right now is sliced.
    pub fn effective_slicing(&self) -> Slicing {
        let selection = self.selection.locked().clone();
        self.slicing_of(&selection)
    }

    pub fn set_slicing(self: &Arc<Self>, slicing: Slicing) {
        if self.slicing.swap(slicing.index(), Ordering::Relaxed) != slicing.index() {
            self.refresh_pads();
        }
    }

    /// Plays pad `k` from the window, as if it was hit (`release_pad` lets go).
    pub fn press_pad(&self, k: usize) {
        let count = (self.gui_press.load(Ordering::Relaxed) >> 8) + 1;
        self.gui_press.store(count << 8 | k.min(127) as u64, Ordering::Relaxed);
    }

    pub fn release_pad(&self) {
        self.gui_release.store(self.gui_press.load(Ordering::Relaxed) >> 8, Ordering::Relaxed);
    }

    // ---- The waveform's zoom ----

    /// The frames of `view` the waveform shows: all of them until zoomed.
    pub fn visible(&self, view: &SongView) -> (f64, f64) {
        let range = self.wave_range.locked();
        if range.0 == view.key && range.2 > range.1 { (range.1, range.2) } else { (0.0, view.frames as f64) }
    }

    /// Shows frames `from..to` (moved inside the song; not less than half a
    /// second).
    pub fn show_range(&self, view: &SongView, from: f64, to: f64) {
        let all = view.frames as f64;
        let width = (to - from).max(view.sample_rate as f64 * 0.5).min(all);
        let from = from.min(all - width).max(0.0);
        *self.wave_range.locked() = (view.key.clone(), from, from + width);
    }

    /// Scrolls the waveform just far enough to show frames `from..to`.
    pub fn reveal(&self, view: &SongView, from: usize, to: usize) {
        let (a, b) = self.visible(view);
        let (from, to) = (from as f64, to as f64);
        if from >= a && to <= b {
            return;
        }
        if to - from >= b - a {
            self.show_range(view, from, to);
        } else {
            let middle = (from + to) / 2.0;
            self.show_range(view, middle - (b - a) / 2.0, middle + (b - a) / 2.0);
        }
    }

    // ---- The user's own chops ----

    /// The edits in effect for `key`: this set's, or the last ones made in
    /// any set for a song that's new to this one.
    pub fn edits_for(&self, key: &str) -> SongEdits {
        let mut edits = self.edits.locked();
        if edits.0 != key {
            *edits = (key.to_string(), self.library.edits(key));
        }
        edits.1.clone()
    }

    /// Changes the selected song's edits, here and in the library.
    fn change_edits(&self, key: &str, change: impl FnOnce(&mut SongEdits)) {
        let mut edits = self.edits_for(key);
        change(&mut edits);
        edits.chops.sort_unstable();
        edits.chops.dedup();
        edits.bar_fixes.sort_unstable();
        *self.edits.locked() = (key.to_string(), edits.clone());
        self.library.set_edits(key, &edits);
    }

    /// The selected song's analysis.
    pub fn view(&self) -> Option<Arc<SongView>> {
        let key = self.selection.locked().key.clone();
        self.song_view.locked().clone().filter(|v| v.key == key)
    }

    /// Puts `chop` of the selected song in the selection (not rendered yet).
    /// True if that changed it.
    pub fn select_chop(&self, chop: chops::Chop) -> bool {
        let Some(view) = self.view() else { return false };
        let new = Some(view.select(chop));
        let mut sel = self.selection.locked();
        if sel.key != view.key || sel.chop == new {
            return false;
        }
        sel.chop = new;
        self.publish_tile(&sel);
        true
    }

    /// Selects frames `start..end` of the song.
    pub fn pick(&self, start: usize, end: usize) -> bool {
        self.view().is_some_and(|view| self.select_chop(view.picked(start, end)))
    }

    /// Keeps the selected chop among the user's own and shows those. With
    /// `instead_of` (start, end), it takes that one's place.
    pub fn keep_chop(self: &Arc<Self>, instead_of: Option<(usize, usize)>) {
        let Some((key, chop)) = self.selected_chop() else { return };
        self.change_edits(&key, |e| {
            e.chops.retain(|c| Some(*c) != instead_of);
            e.chops.push((chop.start, chop.end));
        });
        self.chop_length.store(chops::MINE, Ordering::Relaxed);
        self.show_mine(Some(&chop));
    }

    /// Drops the selected chop from the user's own.
    pub fn forget_chop(self: &Arc<Self>) {
        let Some((key, chop)) = self.selected_chop() else { return };
        self.change_edits(&key, |e| e.chops.retain(|c| *c != (chop.start, chop.end)));
        self.show_mine(Some(&chop));
    }

    /// The song and its selected chop, if one is selected.
    pub fn selected_chop(&self) -> Option<(String, chops::Chop)> {
        let sel = self.selection.locked();
        Some((sel.key.clone(), sel.chop.as_ref()?.chop.clone()))
    }

    /// Whether the selection is one of the user's own chops.
    pub fn is_kept(&self) -> bool {
        self.selection.locked().chop.as_ref().is_some_and(|c| c.chop.bars == chops::MINE && c.index != NO_TILE)
    }

    /// Puts the user's chops, as edited, in the song's list, and points the
    /// selection at `chop`'s tile there (if it has one).
    fn show_mine(self: &Arc<Self>, chop: Option<&chops::Chop>) {
        let Some(view) = self.view() else { return };
        let mut new = (*view).clone();
        new.set_mine(&self.edits_for(&view.key));
        if let Some(chop) = chop {
            let mut sel = self.selection.locked();
            if sel.key == view.key {
                sel.chop = Some(new.select(new.picked(chop.start, chop.end)));
            }
        }
        self.replace_view(&view, new);
        self.refresh_pads();
    }

    /// Bars start at `frame` from there on (`None`: as detected again).
    /// The song is analysed again in the background.
    pub fn fix_bars(self: &Arc<Self>, frame: Option<usize>) {
        let Some(view) = self.view() else { return };
        self.change_edits(&view.key, |e| match frame {
            Some(frame) => {
                // It replaces a fix less than a bar away: that one was meant.
                let near = (3.5 * 60.0 / view.bpm * view.sample_rate as f32) as usize;
                e.bar_fixes.retain(|f| f.abs_diff(frame) > near);
                e.bar_fixes.push(frame);
            }
            None => e.bar_fixes.clear(),
        });
        let shared = self.clone();
        crate::safety::spawn("tempo-sampler-chops", move || {
            let selection = shared.selection.locked().clone();
            if let Ok(src) = shared.source(&selection) {
                shared.analyse_if_song(&selection, &src);
            }
        });
    }

    /// Swaps in `new` for `old`, unless something else has replaced `old`.
    /// The selection's tile is found again in it.
    fn replace_view(&self, old: &Arc<SongView>, new: SongView) -> bool {
        {
            let mut current = self.song_view.locked();
            if !current.as_ref().is_some_and(|c| Arc::ptr_eq(c, old)) {
                return false;
            }
            *current = Some(Arc::new(new));
        }
        self.relink_selection();
        true
    }

    /// Points the selection at its chop's tile in the song's current list,
    /// and tells the window which tile that is.
    fn relink_selection(&self) {
        let view = self.view();
        let mut sel = self.selection.locked();
        if let Some(view) = view.filter(|v| v.key == sel.key) {
            if let Some(c) = sel.chop.as_mut() {
                *c = ChopSel { number: c.number, ..view.select(c.chop.clone()) };
            }
        }
        self.publish_tile(&sel);
        drop(sel);
        self.song_view_version.fetch_add(1, Ordering::Relaxed);
    }

    fn publish_tile(&self, sel: &Selection) {
        let tile = match &sel.chop {
            None => -1,
            Some(c) if c.index == NO_TILE => -2,
            Some(c) => c.index as i64,
        };
        self.selected_tile.store(tile, Ordering::Relaxed);
    }

    /// Brings the plugin in line with its parameters, the way the same
    /// clicks in the GUI would. Does nothing for values already in effect,
    /// so the GUI (which sets both) and the host can't fight.
    pub fn apply_params(self: &Arc<Self>, values: ParamValues) {
        let ParamValues { stem_mask, chop_length, tempo_scale, pitch, slicing } = values;
        // Transpose / Detune: everything is re-rendered at the new pitch.
        let mut rerender = self.set_pitch(pitch);
        // Stems (at least one stays on). Applied to the selection once its
        // stems are ready; until then the switches wait.
        if stem_mask != 0 && self.stem_switches.swap(stem_mask, Ordering::Relaxed) != stem_mask {
            let mut sel = self.selection.locked();
            if self.stems_for(&sel.key).is_some() && sel.stem_mask != stem_mask {
                sel.stem_mask = stem_mask;
                rerender = true;
            }
        }
        if self.chop_length.swap(chop_length, Ordering::Relaxed) != chop_length {
            self.refresh_pads();
            self.save_session();
        }
        self.set_slicing(slicing);
        // ½× / 1× / 2× for the selected file (saved per file, as in the GUI).
        let key = self.selection.locked().key.clone();
        if let Some(entry) = self.library.entry(&key) {
            if let (Some(base), true) = (entry.base_bpm, entry.scale != tempo_scale) {
                self.library.set_scale(&key, tempo_scale);
                let mut sel = self.selection.locked();
                if sel.key == key {
                    sel.bpm = base * tempo_scale;
                    sel.chop = None; // chops belong to the old tempo's analysis
                    rerender = true;
                }
            }
        }
        if rerender {
            self.render_now();
        }
    }

    /// The pitch shift applied to renders.
    pub fn pitch(&self) -> Pitch {
        Pitch {
            semitones: self.transpose.load(Ordering::Relaxed),
            cents: self.detune.load(Ordering::Relaxed),
            repitch: self.repitch.load(Ordering::Relaxed),
        }
    }

    /// Sets the pitch shift; true if it changed.
    fn set_pitch(&self, pitch: Pitch) -> bool {
        let old = self.pitch();
        self.transpose.store(pitch.semitones, Ordering::Relaxed);
        self.detune.store(pitch.cents, Ordering::Relaxed);
        self.repitch.store(pitch.repitch, Ordering::Relaxed);
        old != pitch
    }

    /// The gain that plays `key` at the common preview loudness.
    fn loudness_gain(&self, key: &str) -> f32 {
        self.loudness(key).map_or(1.0, key::matching_gain)
    }

    /// A sample's level: from the library, or what the set saved (the
    /// library only loads once the window opens, and a reopened set has to
    /// sound the same before that).
    fn loudness(&self, key: &str) -> Option<f32> {
        self.library.entry(key).and_then(|e| e.loudness).or_else(|| {
            let session = self.session.locked();
            session.loudness.filter(|_| session.key == key)
        })
    }

    /// Converts a render to the host's sample rate (high-quality windowed
    /// sinc), so the audio thread plays it sample for sample instead of
    /// interpolating, which would alias.
    fn at_host_rate(&self, mut r: RenderedLoop) -> RenderedLoop {
        let host = self.host_rate.load(Ordering::Relaxed);
        if host > 0 && host != r.sample_rate {
            r.samples = dsp::resample_stereo(&r.samples, r.sample_rate, host);
            r.sample_rate = host;
        }
        r
    }

    /// Marks the current selection as the clip the audio thread should play
    /// (not from the audio thread: it locks the selection).
    pub fn want_selection(&self) {
        {
            let sel = self.selection.locked();
            self.wanted_key.store(loops::key_hash(&sel.render_key()), Ordering::Relaxed);
            self.publish_tile(&sel);
        }
        self.save_session();
    }

    /// Copies what's selected into the state saved with the Live set.
    pub fn save_session(&self) {
        let sel = self.selection.locked().clone();
        let file_size = sel.path.as_ref().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len());
        let analysed = self.song_view.locked().as_ref().is_some_and(|v| v.key == sel.key);
        let edits = if sel.path.is_some() { self.edits_for(&sel.key) } else { SongEdits::default() };
        let loudness = self.loudness(&sel.key);
        let mut session = self.session.locked();
        let is_song = analysed || (session.is_song && session.key == sel.key);
        let mut applied = self.applied_session.locked();
        *session = SessionState {
            is_song,
            chop: sel.chop.as_ref().map(|c| (c.chop.start, c.chop.end)),
            picked: sel.chop.as_ref().is_some_and(|c| c.chop.bars == chops::MINE),
            edits,
            loudness,
            key: sel.key,
            path: sel.path,
            name: sel.name,
            bpm: sel.bpm,
            chop_length: self.chop_length.load(Ordering::Relaxed),
            stem_switches: self.stem_switches.load(Ordering::Relaxed),
            version: SESSION_VERSION,
            file_size,
        };
        *applied = session.clone();
    }

    /// Restores the session if the host loaded state that isn't in effect
    /// yet. True if it did (the selection changed, so re-render).
    fn restore_if_loaded(self: &Arc<Self>) -> bool {
        let saved = self.session.locked().clone();
        if *self.applied_session.locked() == saved {
            return false;
        }
        *self.applied_session.locked() = saved;
        self.restore_session()
    }

    /// Puts back what the Live set saved (called when the plugin starts;
    /// the audio thread then renders it once it knows the tempo, and the
    /// chop comes back after the song is analysed).
    fn restore_session(self: &Arc<Self>) -> bool {
        let mut saved = self.session.locked().clone();
        if saved.key.is_empty() || saved.bpm <= 0.0 {
            return false;
        }
        if saved.version > SESSION_VERSION {
            crate::logln!("set saved by a newer chopsuey (session v{}); restoring what this version knows", saved.version);
        }
        if let Some(old) = saved.path.clone().filter(|p| !p.exists()) {
            // Moved or renamed folder, or a set from another computer: look
            // for it in the library by name (and size).
            let Some(found) = library::find_moved(&old, saved.file_size) else {
                crate::logln!("saved sample missing: {}", old.display());
                *self.render_error.locked() = Some(format!(
                    "Can't find \u{201c}{}\u{201d}, which this set uses. It was in {}. Add the folder it's in now and reopen the set, or pick another sample.",
                    saved.name,
                    old.parent().map_or_else(String::new, |d| d.display().to_string()),
                ));
                return false;
            };
            crate::logln!("saved sample moved: {} -> {}", old.display(), found.display());
            saved.key = found.to_string_lossy().into_owned();
            saved.path = Some(found);
            // Saving the set from now on stores the new place.
            *self.session.locked() = saved.clone();
            *self.applied_session.locked() = saved.clone();
        }
        if saved.chop_length > 0 {
            self.chop_length.store(saved.chop_length, Ordering::Relaxed);
        }
        if saved.stem_switches != 0 {
            self.stem_switches.store(saved.stem_switches, Ordering::Relaxed);
        }
        *self.selection.locked() = Selection {
            key: saved.key.clone(),
            path: saved.path.clone(),
            name: saved.name.clone(),
            bpm: saved.bpm,
            chop: None,
            stem_mask: ALL_STEMS,
        };
        if let Some((start, end)) = saved.chop {
            *self.restore_chop.locked() = Some((saved.key.clone(), start, end, saved.picked));
        }
        // This set's own chops, even if they've since changed in another.
        *self.edits.locked() = (saved.key.clone(), saved.edits.clone());
        if saved.is_song {
            if let Some(path) = &saved.path {
                self.request_stems(&saved.key, path); // from the cache if split before
            }
        }
        let key = self.selection.locked().render_key();
        self.wanted_key.store(loops::key_hash(&key), Ordering::Relaxed);
        true
    }

    pub fn next_request(&self) -> u64 {
        self.latest_request.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// False while a requested render hasn't finished yet.
    pub fn is_up_to_date(&self) -> bool {
        self.rendered_request.load(Ordering::Relaxed) == self.latest_request.load(Ordering::Relaxed)
    }

    pub fn current(&self) -> Option<Arc<RenderedLoop>> {
        self.current.locked().clone()
    }

    /// The current render and its waveform.
    pub fn current_with_overview(&self) -> Option<(Arc<RenderedLoop>, Arc<Vec<(f32, f32)>>)> {
        let _guard = self.publish_lock.locked();
        Some((self.current()?, self.current_overview.locked().clone()))
    }

    /// Runs on nih-plug's background thread.
    fn render(self: &Arc<Self>, id: u64, bpm: f32) {
        if self.latest_request.load(Ordering::Relaxed) != id {
            return; // superseded while queued
        }
        while self.garbage.locked().pop().is_ok() {}

        let selection = self.selection.locked().clone();
        self.preview_gain.store(self.loudness_gain(&selection.key), Ordering::Relaxed);
        let asset = match self.load(&selection) {
            Ok(asset) => asset,
            Err(e) => {
                *self.render_error.locked() = Some(e);
                self.rendered_request.store(id, Ordering::Relaxed);
                return;
            }
        };
        *self.render_error.locked() = None;

        let span = self.span_of(&selection);
        let secs = asset.frames() as f32 / asset.sample_rate as f32;
        if !asset.is_loop && secs > LONG_RENDER_SECS {
            // Long: stretch on its own thread so a chop clicked meanwhile
            // doesn't wait behind it. The first few seconds are stretched and
            // published first so playback starts at once; the full render
            // replaces them without a jump (same tempo, same start).
            // Stale results are dropped in publish().
            let shared = self.clone();
            crate::safety::spawn("tempo-sampler-song", move || {
                let current = || shared.latest_request.load(Ordering::Relaxed) == id;
                let start_frames = (START_RENDER_SECS * asset.sample_rate as f32) as usize;
                if current() && asset.frames() > start_frames * 2 {
                    let mut start = shared.at_host_rate(asset.stretch_start(bpm, start_frames));
                    let part = start_frames as f32 / asset.frames() as f32;
                    start.span = span.map(|(a, b)| (a, a + (b - a) * part));
                    shared.publish(id, bpm, start);
                }
                // Gives up between pieces once a newer request exists, so
                // flicking through songs doesn't pile up stretches.
                if let Some(rendered) = asset.stretch_to_cancellable(bpm, &|| !current()) {
                    let mut rendered = shared.at_host_rate(rendered);
                    rendered.span = span;
                    shared.publish(id, bpm, rendered);
                }
            });
            // Find chops on another thread while it stretches (the whole
            // song plays without them), leaving this one free for the next
            // request (a chop click, say).
            if let Ok(src) = self.source(&selection) {
                let (shared, selection) = (self.clone(), selection.clone());
                crate::safety::spawn("tempo-sampler-chops", move || shared.analyse_if_song(&selection, &src));
            }
        } else {
            let mut rendered = self.at_host_rate(asset.stretch_to(bpm));
            rendered.span = span;
            self.publish(id, bpm, rendered);
        }
        // One-shots follow the stems that are on.
        self.update_one_shots(&selection);
        // Tiles show the mix of the stems that are on: work those waveforms
        // out here rather than in the GUI's next draw.
        if selection.stem_mask != ALL_STEMS {
            let _ = self.mixed_peaks(selection.stem_mask);
        }
        // Selection, tempo or stems changed: the pads follow.
        self.refresh_pads();
    }

    /// Makes a finished render current, unless a newer request exists. A
    /// partial render (a song's start) plays but doesn't count as done.
    fn publish(&self, id: u64, bpm: f32, rendered: RenderedLoop) {
        // Outside the lock: the GUI takes it to draw.
        let overview = Arc::new(min_max_overview_stereo(&rendered.samples, OVERVIEW_POINTS));
        let _guard = self.publish_lock.locked();
        if self.latest_request.load(Ordering::Relaxed) != id {
            return; // superseded while stretching
        }
        // Free buffers the audio thread handed back (song renders publish
        // from their own thread, so render() alone may not keep up).
        while self.garbage.locked().pop().is_ok() {}
        let partial = rendered.partial;
        let rendered = Arc::new(rendered);
        *self.current.locked() = Some(rendered.clone());
        *self.current_overview.locked() = overview;
        // If the queue is full the audio thread isn't running; the GUI still
        // has the render, and the next one will get through.
        let _ = self.to_audio.locked().push(rendered);
        if !partial {
            self.rendered_bpm.store(bpm, Ordering::Relaxed);
            self.rendered_request.store(id, Ordering::Relaxed);
        }
    }

    /// Where the selection sits in its file, for the playhead.
    fn span_of(&self, selection: &Selection) -> Option<(f32, f32)> {
        let view = self.song_view.locked().clone();
        let Some(view) = view.filter(|v| v.key == selection.key && v.frames > 0) else {
            // Not analysed (a loop, or a song still being analysed): the
            // whole file is playing.
            return selection.chop.is_none().then_some((0.0, 1.0));
        };
        let total = view.frames as f32;
        Some(match &selection.chop {
            Some(c) => (c.chop.start as f32 / total, c.chop.end as f32 / total),
            None => (0.0, 1.0),
        })
    }

    /// Decoded audio for a file, reusing the last one if it's the same file.
    fn source(&self, selection: &Selection) -> Result<Arc<Source>, String> {
        self.decoded(&selection.key, selection.path.as_deref(), &selection.name)
    }

    /// Decodes `path` (or the built-in loop), or returns it if it's the file
    /// decoded last. The lock is held while decoding, so the render and
    /// stems threads asking for the same file decode it once between them.
    fn decoded(&self, key: &str, path: Option<&std::path::Path>, name: &str) -> Result<Arc<Source>, String> {
        let mut cached = self.source.locked();
        if let Some((k, src)) = cached.as_ref() {
            if k == key {
                return Ok(src.clone());
            }
        }
        let (samples, sample_rate) = match path {
            None => {
                let a = LoopAsset::test_loop();
                (a.samples, a.sample_rate)
            }
            Some(path) => {
                let (s, sr) = audio_file::decode(path).map_err(|e| format!("Couldn't read {name}: {e}"))?;
                (Arc::new(s), sr)
            }
        };
        let src = Arc::new(Source { samples, sample_rate });
        *cached = Some((key.to_string(), src.clone()));
        Ok(src)
    }

    /// The selection's audio at its original tempo (whole file or a chop),
    /// reusing the last one if unchanged.
    fn load(&self, selection: &Selection) -> Result<Arc<LoopAsset>, String> {
        if let Some((sel, asset)) = self.loaded.locked().as_ref() {
            if sel == selection && asset.pitch == self.pitch() {
                return Ok(asset.clone());
            }
        }
        let src = self.source(selection)?;
        let asset = Arc::new(self.make_asset(selection, &src)?);
        *self.loaded.locked() = Some((selection.clone(), asset.clone()));
        Ok(asset)
    }

    /// The selection's audio at its original tempo, cut from `src` (the
    /// whole file or a chop) and mixed from the enabled stems.
    fn make_asset(&self, selection: &Selection, src: &Source) -> Result<LoopAsset, String> {
        // The audio range, from the original or from the enabled stems.
        let (start, end) = match &selection.chop {
            Some(c) => (c.chop.start.min(src.frames()), c.chop.end.min(src.frames())),
            None => (0, src.frames()),
        };
        let samples = if selection.stem_mask == ALL_STEMS {
            if start == 0 && end == src.frames() {
                src.samples.clone() // the whole file: share it, don't copy
            } else {
                Arc::new(src.samples[start * 2..end * 2].to_vec())
            }
        } else {
            let stems = self.stems_for(&selection.key).ok_or("Stems aren't ready yet")?;
            Arc::new(stems::mix(&stems, selection.stem_mask, start, end))
        };
        let one_shot = selection.chop.as_ref().is_some_and(|c| c.chop.bars == one_shots::ONE_SHOT);
        let (name, bpm) = match &selection.chop {
            Some(c) if one_shot => (format!("{} - one shot {}", selection.name, c.number), c.chop.bpm),
            Some(c) if c.chop.bars == chops::MINE => {
                (format!("{} - bar {} ({})", selection.name, c.chop.position(), c.chop.length()), c.chop.bpm)
            }
            Some(c) => (format!("{} - {} bar chop {}", selection.name, c.chop.bars, c.number), c.chop.bpm),
            None => (selection.name.clone(), selection.bpm),
        };
        let asset = LoopAsset::new(&selection.render_key(), &(name + &selection.stems_suffix()), bpm, src.sample_rate, samples)
            .with_pitch(self.pitch());
        Ok(match &selection.chop {
            Some(_) if one_shot => asset.into_one_shot(),
            Some(c) => asset.with_length(c.chop.beats, c.chop.loops()),
            None => asset,
        })
    }

    /// Runs chop analysis for a song (not a short loop) if it hasn't been
    /// done for this file and tempo yet.
    fn analyse_if_song(self: &Arc<Self>, selection: &Selection, src: &Source) {
        if selection.path.is_none() {
            return;
        }
        let secs = src.frames() as f32 / src.sample_rate as f32;
        if secs < SONG_MIN_SECS || bpm::is_loop(secs, selection.bpm) {
            return;
        }
        let edits = self.edits_for(&selection.key);
        if let Some(view) = self.song_view.locked().as_ref() {
            if view.key == selection.key && view.bpm == selection.bpm && view.bar_fixes == edits.bar_fixes {
                return;
            }
        }
        // One analysis per file, tempo and bars at a time (renders come in
        // bursts).
        let job = format!("{}@{} {:?}", selection.key, selection.bpm, edits.bar_fixes);
        {
            let mut running = self.analysing.locked();
            if running.as_deref() == Some(job.as_str()) {
                return;
            }
            *running = Some(job.clone());
        }
        let mono: Vec<f32> = src.samples.chunks(2).map(|f| (f[0] + f[1]) * 0.5).collect();
        let analysis = chops::analyse_song(&mono, src.sample_rate, selection.bpm, &edits.bar_fixes);
        // One-shots in the full mix for now; `update_one_shots` redoes them
        // for the stems that are on.
        let mut chops = analysis.chops;
        chops.extend(one_shots::find_one_shots(&mono, src.sample_rate, selection.bpm));
        let mut view = SongView {
            key: selection.key.clone(),
            bpm: selection.bpm,
            frames: src.frames(),
            sample_rate: src.sample_rate,
            peaks: Arc::new(peaks_of(&mono, PEAK_FRAMES)),
            beats: analysis.beats,
            bar_starts: analysis.bar_starts,
            bar_fixes: edits.bar_fixes.clone(),
            chops,
            one_shot_mask: ALL_STEMS,
        };
        view.set_mine(&edits);
        *self.song_view.locked() = Some(Arc::new(view));
        self.restore_saved_chop();
        self.relink_selection();
        let current = self.selection.locked().clone();
        self.update_one_shots(&current);
        {
            let mut running = self.analysing.locked();
            if running.as_deref() == Some(job.as_str()) {
                *running = None;
            }
        }
        self.refresh_pads(); // chops are known now
        self.save_session(); // now known to be a song (and maybe its chop)
    }

    /// A chop saved with the Live set: selects it again once a tile with
    /// its frames exists (bar chops after analysis; a one-shot maybe only
    /// once its stems are on).
    fn restore_saved_chop(&self) {
        let Some(view) = self.song_view.locked().clone() else { return };
        let mut restore = self.restore_chop.locked();
        let Some((key, start, end, picked)) = restore.clone() else { return };
        if key != view.key || self.selection.locked().chop.is_some() {
            restore.take(); // another song, or a chop picked since: too late
            return;
        }
        if picked {
            restore.take();
            let mut sel = self.selection.locked();
            if sel.key == key {
                sel.chop = Some(view.select(view.picked(start, end)));
            }
            return;
        }
        // The same frames, or (if chop detection has changed since the set
        // was saved) the chop that overlaps the saved one most, if it
        // covers at least half of it.
        let overlap = |c: &chops::Chop| c.end.min(end).saturating_sub(c.start.max(start));
        let exact = view.chops.iter().position(|c| c.start == start && c.end == end);
        let closest = || {
            (0..view.chops.len())
                .max_by_key(|&i| overlap(&view.chops[i]))
                // Half of each: a one-shot inside a long bar chop isn't it.
                .filter(|&i| {
                    let (o, c) = (overlap(&view.chops[i]), &view.chops[i]);
                    o * 2 >= end.saturating_sub(start).max(1) && o * 2 >= (c.end - c.start).max(1)
                })
        };
        let Some(index) = exact.or_else(closest) else { return };
        restore.take();
        let chop = view.chops[index].clone();
        let number = view.chops[..index].iter().filter(|c| c.bars == chop.bars).count() + 1;
        let mut sel = self.selection.locked();
        if sel.key == key {
            sel.chop = Some(ChopSel { index, number, chop });
        }
    }

    /// Finds the selected song's one-shots again in the audio that's
    /// playing (the stems that are on), if that changed. Returns whether
    /// the song view changed.
    fn update_one_shots(&self, selection: &Selection) -> bool {
        let Some(view) = self.song_view.locked().clone().filter(|v| v.key == selection.key) else {
            return false;
        };
        let mask = selection.stem_mask;
        if view.one_shot_mask == mask {
            return false;
        }
        let Ok(src) = self.source(selection) else { return false };
        let full: Vec<f32> = src.samples.chunks(2).map(|f| (f[0] + f[1]) * 0.5).collect();
        let mixed: Vec<f32>;
        let heard = if mask == ALL_STEMS {
            &full
        } else {
            let Some(stems) = self.stems_for(&view.key) else { return false };
            mixed = stems::mix(&stems, mask, 0, view.frames).chunks(2).map(|f| (f[0] + f[1]) * 0.5).collect();
            &mixed
        };
        let shots = one_shots::find_one_shots(heard, view.sample_rate, view.bpm);
        let (mine, mut chops): (Vec<_>, Vec<_>) =
            view.chops.iter().filter(|c| c.bars != one_shots::ONE_SHOT).cloned().partition(|c| c.bars == chops::MINE);
        chops.extend(shots);
        chops.extend(mine);
        // A selected one-shot keeps playing; its tile is found again if
        // it's still there.
        if !self.replace_view(&view, SongView { chops, one_shot_mask: mask, ..(*view).clone() }) {
            return false; // replaced meanwhile
        }
        self.restore_saved_chop();
        self.relink_selection();
        true
    }

    /// The selected song's stems, if they're ready.
    pub fn stems_for(&self, key: &str) -> Option<Arc<stems::Stems>> {
        self.stems.locked().as_ref().filter(|(k, _)| k == key).map(|(_, s)| s.clone())
    }

    /// Stem mask to use for `key` right now: the switches if its stems are
    /// ready, otherwise the original audio.
    pub fn effective_stem_mask(&self, key: &str) -> u8 {
        if self.stems_for(key).is_some() {
            self.stem_switches.load(Ordering::Relaxed)
        } else {
            ALL_STEMS
        }
    }

    /// Requests a render of the current selection at the host tempo.
    fn render_now(self: &Arc<Self>) {
        self.want_selection();
        let tempo = self.transport.tempo.load(Ordering::Relaxed);
        if tempo > 0.0 {
            let id = self.next_request();
            self.render(id, tempo);
        }
    }

    /// Makes sure stems for this song exist: loads them from the cache or
    /// separates them on a background thread. Cancels a split running for
    /// a different song. Called when a song is selected.
    pub fn request_stems(self: &Arc<Self>, key: &str, path: &std::path::Path) {
        if self.stems_for(key).is_some() {
            *self.stem_state.locked() = (key.to_string(), StemState::Ready);
            return;
        }
        let cancel = {
            let mut job = self.stem_job.locked();
            if let Some((running, flag)) = job.as_ref() {
                if running == key {
                    return; // already on it
                }
                flag.store(true, Ordering::Relaxed);
            }
            let flag = Arc::new(AtomicBool::new(false));
            *job = Some((key.to_string(), flag.clone()));
            flag
        };
        *self.stem_state.locked() = (key.to_string(), StemState::Loading);
        self.stem_progress.store(0.0, Ordering::Relaxed);

        let shared = self.clone();
        let (key, path) = (key.to_string(), path.to_path_buf());
        crate::safety::spawn("tempo-sampler-stems", move || {
            let set_state = |state: StemState| {
                if !cancel.load(Ordering::Relaxed) {
                    *shared.stem_state.locked() = (key.clone(), state);
                }
            };
            let result = (|| -> Result<Option<stems::Stems>, String> {
                let dir = stems::cache_dir_for(&path);
                if let Some(cached) = dir.as_deref().and_then(stems::load_cached) {
                    return Ok(Some(cached));
                }
                set_state(StemState::Splitting);
                let dir = dir.ok_or("Can't read this file to split it.")?;
                // In the helper process (see stems.rs), into the cache.
                let finished = stems::split(
                    &path,
                    &dir,
                    |p| shared.stem_progress.store(p, Ordering::Relaxed),
                    || cancel.load(Ordering::Relaxed),
                )?;
                if !finished {
                    return Ok(None);
                }
                stems::load_cached(&dir).map(Some).ok_or_else(|| "The stems were split but couldn't be read back.".to_string())
            })();
            match result {
                Ok(Some(st)) if !cancel.load(Ordering::Relaxed) => {
                    *shared.stems.locked() = Some((key.clone(), Arc::new(st)));
                    set_state(StemState::Ready);
                    // Apply the switches if this song is still selected.
                    let switches = shared.stem_switches.load(Ordering::Relaxed);
                    let rerender = {
                        let mut sel = shared.selection.locked();
                        if sel.key == key && sel.stem_mask != switches {
                            sel.stem_mask = switches;
                            true
                        } else {
                            false
                        }
                    };
                    if rerender {
                        shared.render_now();
                    }
                }
                Ok(_) => {} // cancelled
                Err(e) => set_state(StemState::Failed(e)),
            }
            let mut job = shared.stem_job.locked();
            if job.as_ref().is_some_and(|(k, _)| *k == key) {
                *job = None;
            }
        });
    }

    /// The selected song's waveform with only the stems in `mask`. Cached
    /// per song and mask; `None` if the stems aren't ready.
    pub fn mixed_peaks(&self, mask: u8) -> Option<Arc<Vec<(f32, f32)>>> {
        let view = self.song_view.locked().clone()?;
        if let Some((key, m, cached)) = self.mixed_peaks.locked().as_ref() {
            if *key == view.key && *m == mask {
                return Some(cached.clone());
            }
        }
        let peaks = Arc::new(mixed_peaks(&*self.stems_for(&view.key)?, mask));
        *self.mixed_peaks.locked() = Some((view.key.clone(), mask, peaks.clone()));
        Some(peaks)
    }

    /// Exports the current selection at the host tempo (the drag area and
    /// "Show WAV in Finder").
    pub fn export_current(&self) -> Result<PathBuf, String> {
        let selection = self.selection.locked().clone();
        self.export_for_drag(&selection, self.transport.tempo.load(Ordering::Relaxed))
    }

    /// Writes `selection` stretched to `bpm` as a WAV and returns its path,
    /// for dragging into the host. Uses the current render when it matches;
    /// otherwise stretches right here, so a drag can start the moment the
    /// mouse moves. That's only done for short audio (chops and loops take
    /// a few hundredths of a second); songs must already be rendered.
    pub fn export_for_drag(&self, selection: &Selection, bpm: f32) -> Result<PathBuf, String> {
        if bpm <= 0.0 {
            return Err("No tempo from Ableton yet".into());
        }
        if let Some(r) = self.current().filter(|r| self.is_render_of(r, selection, bpm)) {
            return self.write_export(r);
        }
        let src: Arc<Source> = match (&selection.chop, &selection.path) {
            // A chop: its song is already decoded. Never wait on a decode
            // in progress (that would freeze the window).
            (Some(_), _) => self
                .source
                .try_lock()
                .ok()
                .and_then(|g| g.as_ref().filter(|(k, _)| *k == selection.key).map(|(_, s)| s.clone()))
                .ok_or("Still loading the song, try again in a moment")?,
            (None, None) => {
                let a = LoopAsset::test_loop();
                Arc::new(Source { samples: a.samples, sample_rate: a.sample_rate })
            }
            // Already decoded for playback (don't wait if it's mid-decode).
            (None, Some(_))
                if self
                    .source
                    .try_lock()
                    .is_ok_and(|g| g.as_ref().is_some_and(|(k, _)| *k == selection.key)) =>
            {
                let src = self.source.try_lock().ok().and_then(|g| g.as_ref().map(|(_, s)| s.clone()));
                let src = src.ok_or("Still loading, try again in a moment")?;
                let secs = src.frames() as f32 / src.sample_rate as f32;
                if secs > bpm::LOOP_MAX_SECS {
                    return Err("Still stretching the song, try again in a moment".into());
                }
                src
            }
            (None, Some(path)) => {
                let (secs, _) = audio_file::probe(path)?;
                if secs > bpm::LOOP_MAX_SECS {
                    return Err("Still stretching the song, try again in a moment".into());
                }
                let (samples, sample_rate) = audio_file::decode(path)?;
                Arc::new(Source { samples: Arc::new(samples), sample_rate })
            }
        };
        let asset = self.make_asset(selection, &src)?;
        self.write_export(Arc::new(self.at_host_rate(asset.stretch_to(bpm))))
    }

    /// Writes a render to the export folder. Song renders can be tens of
    /// MB, so the same render is written at most once.
    pub fn write_export(&self, rendered: Arc<RenderedLoop>) -> Result<PathBuf, String> {
        let mut exported = self.exported.locked();
        if let Some((done, path)) = exported.as_ref() {
            if Arc::ptr_eq(done, &rendered) && path.exists() {
                return Ok(path.clone());
            }
        }
        let path = rendered.write_wav(&loops::export_dir()).map_err(|e| e.to_string())?;
        *exported = Some((rendered, path.clone()));
        Ok(path)
    }

    /// Writes every pad's clip as a WAV, in a folder of their own, and
    /// returns them in pad order: dropped on a Drum Rack pad together, they
    /// fill the pads from there up. The names start with the pad's number,
    /// so sorting them by name gives the same order.
    pub fn export_pads(&self) -> Result<Vec<PathBuf>, String> {
        let set = self.pad_set().ok_or("The pads are still being made, try again in a moment")?;
        let dir = loops::export_dir().join(set.folder_name(self.pitch()));
        let numbered: Vec<usize> = (0..set.clips.len()).collect();
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        library::parallel_map(&numbered, threads, |&k| {
            let name = format!("{:02} {}.wav", k + 1, set.names[k]);
            Some(set.clips[k].write_wav_as(&dir, &name).map_err(|e| e.to_string()))
        })
        .into_iter()
        .collect()
    }

    /// Writes a MIDI clip for the pads: what was last played on them, or
    /// (if nothing was) all of them in order. Returns it and which it was.
    pub fn export_midi(&self) -> Result<(PathBuf, bool), String> {
        let set = self.pad_set().ok_or("The pads are still being made, try again in a moment")?;
        let (clip, played) = match self.played.take() {
            Some(take) => (take, true),
            None => (set.in_order(), false),
        };
        let name = if played { "take.mid" } else { "pattern.mid" };
        let dir = loops::export_dir().join(set.folder_name(self.pitch()));
        loops::write_unique(&dir, name, &clip.to_file()).map(|p| (p, played)).map_err(|e| e.to_string())
    }
}

/// What's saved in the Live set and restored when it reopens: the selected
/// file, its chop, the bar length shown and the stem switches.
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq)]
pub struct SessionState {
    pub key: String,
    pub path: Option<PathBuf>,
    pub name: String,
    pub bpm: f32,
    pub is_song: bool,
    /// The selected chop by its frames in the song (stable across loads:
    /// the analysis is deterministic).
    pub chop: Option<(usize, usize)>,
    pub chop_length: usize,
    pub stem_switches: u8,
    /// `SESSION_VERSION` when saved; 0 for sets saved before it existed.
    /// New fields must have serde defaults so older sets still load.
    #[serde(default)]
    pub version: u32,
    /// The file's size when saved, to recognise it if it has moved.
    #[serde(default)]
    pub file_size: Option<u64>,
    /// `chop` was picked in the waveform, rather than one of the tiles.
    #[serde(default)]
    pub picked: bool,
    /// The user's own chops and bar fixes for the file.
    #[serde(default)]
    pub edits: SongEdits,
    /// The file's level, for matching its loudness before the library has
    /// loaded.
    #[serde(default)]
    pub loudness: Option<f32>,
}

/// Bump when `SessionState` changes meaning, and handle the older versions
/// in `restore_session`.
pub const SESSION_VERSION: u32 = 1;

/// Clips for MIDI pads, rendered ahead so a pad plays at once.
pub struct PadSet {
    /// The chop tiles shown, or the slices of the selected chop, in tile
    /// order: note 36 + k plays `clips[k]`. Empty for a loop or short sample
    /// (any pad plays the current clip) or while a set is being rendered.
    pub clips: Vec<Arc<RenderedLoop>>,
    /// Any pad plays whatever is selected.
    pub play_current: bool,
    /// Loudness-matching gain for these clips (see `Shared::preview_gain`).
    pub gain: f32,
    /// The clips are slices.
    pub slices: Option<SliceInfo>,
    /// Waveforms of the slices, for their tiles.
    pub overviews: Vec<Vec<(f32, f32)>>,
    /// What to call them all, and each, when they're dragged out.
    folder: String,
    names: Vec<String>,
    tempo: f32,
}

/// Where a set of slices was cut.
pub struct SliceInfo {
    /// Frames in the stretched chop where they start, and its length.
    pub starts: Vec<usize>,
    pub frames: usize,
    pub beats: f32,
}

impl Default for PadSet {
    /// Silent pads.
    fn default() -> Self {
        Self {
            clips: Vec::new(),
            play_current: false,
            gain: 1.0,
            slices: None,
            overviews: Vec::new(),
            folder: String::new(),
            names: Vec::new(),
            tempo: 0.0,
        }
    }
}

impl PadSet {
    fn folder_name(&self, pitch: Pitch) -> String {
        format!("{} - {}{}", self.folder, loops::bpm_label(self.tempo), pitch.suffix())
    }

    /// Every pad once, in order: slices where they were in the chop, so it
    /// plays as it was; chops one after the other.
    fn in_order(&self) -> midi::Clip {
        let mut at = 0.0;
        let mut notes = Vec::new();
        for (k, clip) in self.clips.iter().enumerate().take(128 - FIRST_PAD_NOTE as usize) {
            let length = match (&self.slices, clip.one_shot) {
                (Some(_), _) => clip.beats as f64,
                // One-shots start on a beat.
                (None, true) => ((clip.duration_secs() * self.tempo / 60.0) as f64).ceil().max(1.0),
                (None, false) => clip.beats as f64,
            };
            notes.push(midi::Note { start: at, length, note: FIRST_PAD_NOTE + k as u8, velocity: 100 });
            at += length;
        }
        midi::Clip { notes, beats: ((at - 1e-3) / 4.0).ceil().max(1.0) * 4.0 }
    }
}

/// First pad note (C1 in Live / most pad controllers).
const FIRST_PAD_NOTE: u8 = 36;

pub enum Task {
    Render { id: u64, bpm: f32 },
    /// Parameters changed (automation, MIDI mapping or the GUI): apply them.
    ApplyParams(ParamValues),
}

/// The parameters `Shared::apply_params` acts on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParamValues {
    pub stem_mask: u8,
    pub chop_length: usize,
    pub tempo_scale: f32,
    pub pitch: Pitch,
    pub slicing: Slicing,
}

pub struct TempoSampler {
    params: Arc<TempoSamplerParams>,
    shared: Arc<Shared>,

    // Audio-thread-only state.
    from_render: rtrb::Consumer<Arc<RenderedLoop>>,
    to_garbage: rtrb::Producer<Arc<RenderedLoop>>,
    playing_loop: Option<Arc<RenderedLoop>>,
    sample_rate: f32,
    requested_bpm: f32,
    pending_bpm: f32,
    pending_samples: usize,
    /// Transport state last block, to detect Ableton's stop button.
    was_playing: bool,
    /// Play position in frames of the rendered buffer. Every press starts
    /// the clip from its first sample (loops then repeat), rather than
    /// joining in wherever the bar grid is.
    play_pos: f64,
    /// Preview state last block, to restart the clip when a press starts.
    was_preview_on: bool,
    /// Smoothed preview on/off level, 0.0..=1.0.
    preview_level: f32,
    preview_fade_coef: f32,
    /// Like `preview_fade_coef`, for the start of a pad hit.
    pad_attack_coef: f32,
    /// Beats elapsed since the plugin started, at whatever the tempo was:
    /// the clock pad hits are remembered by. Never jumps with the host.
    clock_beats: f64,
    /// Counts of the last press and release in the window acted on.
    gui_pressed: u64,
    gui_released: u64,
    // MIDI pads.
    from_pads: rtrb::Consumer<Arc<PadSet>>,
    to_pad_garbage: rtrb::Producer<Arc<PadSet>>,
    pads: Option<Arc<PadSet>>,
    voices: [Option<Voice>; MAX_VOICES],
    /// Slot of the most recent hit, for the playhead.
    last_voice: usize,
    /// `process` panicked: output silence until the next `initialize`.
    faulted: bool,
    /// Parameter values last handed to `apply_params`.
    applied_params: ParamValues,
}

#[derive(Params)]
pub struct TempoSamplerParams {
    /// Window size, saved with the Ableton set.
    #[persist = "editor-state"]
    pub editor_state: Arc<ViziaState>,

    /// The selection etc., saved with the set (see `SessionState`).
    #[persist = "session"]
    session: Arc<Mutex<SessionState>>,

    /// Mono: a new pad cuts off the one playing (like a choke group).
    /// Poly: pads overlap, up to `MAX_VOICES`.
    #[id = "pad_mode"]
    pub pad_mode: EnumParam<PadMode>,

    // The controls, as parameters Live can automate and MIDI-map. Changes
    // from the host are applied by `Shared::apply_params`; the GUI sets
    // them too, so automation lanes follow clicks.
    #[id = "drums"]
    pub drums: BoolParam,
    #[id = "bass"]
    pub bass: BoolParam,
    #[id = "other"]
    pub other: BoolParam,
    #[id = "vocals"]
    pub vocals: BoolParam,
    #[id = "chop_len"]
    pub chop_length: EnumParam<ChopLength>,
    #[id = "tempo_x"]
    pub tempo_scale: EnumParam<TempoScale>,
    /// Play previews and pads at a matched loudness (exports unchanged).
    #[id = "match_loud"]
    pub match_loudness: BoolParam,
    /// Pitch shift for everything (previews, pads, dragged files), like
    /// Ableton's clip Transpose and Detune. Tempo is unaffected.
    #[id = "transpose"]
    pub transpose: IntParam,
    #[id = "detune"]
    pub detune: IntParam,
    /// Flipped by the GUI whenever a file or chop is picked. It does nothing
    /// itself: the pick lives in `session`, which Live doesn't watch, so
    /// without a parameter change Live wouldn't know the set changed and
    /// could quit without offering to save it.
    #[id = "picked"]
    pub picked: BoolParam,
    /// Loop previews follow the host's beat position while it plays.
    #[id = "sync"]
    pub sync_preview: BoolParam,
    /// Match the tempo like a record, by speed (the pitch follows), instead
    /// of stretching.
    #[id = "repitch"]
    pub repitch: BoolParam,
    /// Cut the selected chop into slices across the pads.
    #[id = "slice"]
    pub slice: EnumParam<SliceBy>,
    /// The set's key, to show what fits it (see `key::project_key_name`).
    #[id = "project_key"]
    pub project_key: IntParam,
}

/// "+3", "-12", "0": how Ableton shows Transpose and Detune.
pub fn signed(v: i32) -> String {
    if v == 0 { "0".into() } else { format!("{v:+}") }
}

impl TempoSamplerParams {
    /// Stem switches as a mask (bit i = `stems::STEM_NAMES[i]`).
    pub fn stem_mask(&self) -> u8 {
        [&self.drums, &self.bass, &self.other, &self.vocals]
            .iter()
            .enumerate()
            .fold(0, |m, (i, p)| if p.value() { m | 1 << i } else { m })
    }

    pub fn pitch(&self) -> Pitch {
        Pitch { semitones: self.transpose.value(), cents: self.detune.value(), repitch: self.repitch.value() }
    }
}

#[derive(Enum, Debug, PartialEq, Clone, Copy)]
pub enum SliceBy {
    #[name = "Off"]
    Off,
    #[name = "1/4"]
    Quarter,
    #[name = "1/8"]
    Eighth,
    #[name = "1/16"]
    Sixteenth,
    #[name = "Hits"]
    Hits,
}

impl SliceBy {
    pub fn slicing(self) -> Slicing {
        Slicing::from_index(self.to_index())
    }

    pub fn from_slicing(slicing: Slicing) -> Self {
        Self::from_index(slicing.index())
    }
}

#[derive(Enum, Debug, PartialEq, Clone, Copy)]
pub enum ChopLength {
    #[name = "1 bar"]
    One,
    #[name = "2 bars"]
    Two,
    #[name = "4 bars"]
    Four,
    /// Single sounds instead of bar-aligned loops (see `one_shots`).
    #[name = "One shots"]
    OneShots,
    /// The chops the user picked and kept (see `chops::MINE`).
    #[name = "Mine"]
    Mine,
}

impl ChopLength {
    pub fn bars(self) -> usize {
        match self {
            ChopLength::One => 1,
            ChopLength::Two => 2,
            ChopLength::Four => 4,
            ChopLength::OneShots => one_shots::ONE_SHOT,
            ChopLength::Mine => chops::MINE,
        }
    }

    pub fn from_bars(bars: usize) -> Self {
        match bars {
            1 => ChopLength::One,
            4 => ChopLength::Four,
            one_shots::ONE_SHOT => ChopLength::OneShots,
            chops::MINE => ChopLength::Mine,
            _ => ChopLength::Two,
        }
    }
}

#[derive(Enum, Debug, PartialEq, Clone, Copy)]
pub enum TempoScale {
    #[name = "½×"]
    Half,
    #[name = "1×"]
    One,
    #[name = "2×"]
    Double,
}

impl TempoScale {
    pub fn factor(self) -> f32 {
        match self {
            TempoScale::Half => 0.5,
            TempoScale::One => 1.0,
            TempoScale::Double => 2.0,
        }
    }

    pub fn from_factor(f: f32) -> Self {
        if f < 0.75 {
            TempoScale::Half
        } else if f > 1.5 {
            TempoScale::Double
        } else {
            TempoScale::One
        }
    }
}

#[derive(Enum, Debug, PartialEq, Clone, Copy)]
pub enum PadMode {
    #[name = "Mono (choke)"]
    Mono,
    #[name = "Poly"]
    Poly,
}

/// Pad voices that can sound at once in Poly mode.
const MAX_VOICES: usize = 8;

/// One pad playing a clip from its start.
struct Voice {
    note: u8,
    clip: Arc<RenderedLoop>,
    /// The tile it plays, unless it's the current clip.
    pad: Option<usize>,
    pos: f64,
    /// Smoothed on/off level (fades in on the hit, out on release).
    level: f32,
    /// From the note's velocity.
    gain: f32,
    held: bool,
}

impl Default for TempoSampler {
    fn default() -> Self {
        crate::safety::install_panic_hook();
        let (to_audio, from_render) = rtrb::RingBuffer::new(8);
        let (to_garbage, garbage) = rtrb::RingBuffer::new(16);
        let (to_audio_pads, from_pads) = rtrb::RingBuffer::new(4);
        let session = Arc::new(Mutex::new(SessionState::default()));
        let (to_pad_garbage, pad_garbage) = rtrb::RingBuffer::new(8);
        let shared = Shared {
            transport: HostTransport::default(),
            library: Arc::new(Library::default()),
            selection: Mutex::new(Selection::builtin()),
            source: Mutex::new(None),
            loaded: Mutex::new(None),
            song_view: Mutex::new(None),
            song_view_version: AtomicU64::new(0),
            analysing: Mutex::new(None),
            wanted_key: AtomicU64::new(0),
            pads_sig: Mutex::new(String::new()),
            to_audio_pads: Mutex::new(to_audio_pads),
            pad_garbage: Mutex::new(pad_garbage),
            pads_down: AtomicU64::new(0),
            pad_set: Mutex::new(None),
            slice_tiles: AtomicUsize::new(0),
            wave_range: Mutex::default(),
            pads_version: AtomicU64::new(0),
            pads_meaning: Mutex::new(String::new()),
            slicing: AtomicUsize::new(0),
            played: midi::Played::default(),
            gui_press: AtomicU64::new(0),
            gui_release: AtomicU64::new(0),
            audio_fault: AtomicBool::new(false),
            host_rate: std::sync::atomic::AtomicU32::new(0),
            transpose: AtomicI32::new(0),
            detune: AtomicI32::new(0),
            repitch: AtomicBool::new(false),
            preview_gain: AtomicF32::new(1.0),
            session: session.clone(),
            applied_session: Mutex::new(SessionState::default()),
            restore_chop: Mutex::new(None),
            edits: Mutex::default(),
            selected_tile: std::sync::atomic::AtomicI64::new(-1),
            playhead: AtomicF32::new(-1.0),
            chop_length: AtomicUsize::new(2),
            stem_switches: AtomicU8::new(ALL_STEMS),
            stems: Mutex::new(None),
            mixed_peaks: Mutex::new(None),
            stem_state: Mutex::new((String::new(), StemState::Idle)),
            stem_progress: AtomicF32::new(0.0),
            stem_job: Mutex::new(None),
            publish_lock: Mutex::new(()),
            latest_request: AtomicU64::new(0),
            rendered_request: AtomicU64::new(0),
            rendered_bpm: AtomicF32::new(0.0),
            render_error: Mutex::new(None),
            preview: AtomicBool::new(false),
            current: Mutex::new(None),
            current_overview: Mutex::new(Arc::new(Vec::new())),
            exported: Mutex::new(None),
            to_audio: Mutex::new(to_audio),
            garbage: Mutex::new(garbage),
        };
        Self {
            params: Arc::new(TempoSamplerParams {
                editor_state: editor::default_state(),
                session,
                pad_mode: EnumParam::new("Pad mode", PadMode::Mono),
                drums: BoolParam::new("Drums", true),
                bass: BoolParam::new("Bass", true),
                other: BoolParam::new("Other", true),
                vocals: BoolParam::new("Vocals", true),
                chop_length: EnumParam::new("Chop length", ChopLength::Two),
                tempo_scale: EnumParam::new("Tempo", TempoScale::One),
                match_loudness: BoolParam::new("Match loudness", true),
                transpose: IntParam::new("Transpose", 0, IntRange::Linear { min: -48, max: 48 })
                    .with_unit(" st")
                    .with_value_to_string(Arc::new(signed)),
                detune: IntParam::new("Detune", 0, IntRange::Linear { min: -50, max: 50 })
                    .with_unit(" ct")
                    .with_value_to_string(Arc::new(signed)),
                picked: BoolParam::new("Sample pick", false),
                sync_preview: BoolParam::new("Sync preview", true),
                repitch: BoolParam::new("Repitch", false),
                slice: EnumParam::new("Slice", SliceBy::Off),
                project_key: IntParam::new("Project key", 0, IntRange::Linear { min: 0, max: key::PROJECT_KEYS })
                    .with_value_to_string(Arc::new(|v| key::project_key_name(v).unwrap_or_else(|| "None".into()))),
            }),
            shared: Arc::new(shared),
            from_render,
            to_garbage,
            playing_loop: None,
            sample_rate: 48_000.0,
            requested_bpm: 0.0,
            pending_bpm: 0.0,
            pending_samples: 0,
            was_playing: false,
            play_pos: 0.0,
            was_preview_on: false,
            preview_level: 0.0,
            preview_fade_coef: 1.0,
            pad_attack_coef: 1.0,
            clock_beats: 0.0,
            gui_pressed: 0,
            gui_released: 0,
            from_pads,
            to_pad_garbage,
            pads: None,
            voices: std::array::from_fn(|_| None),
            last_voice: 0,
            faulted: false,
            applied_params: ParamValues {
                stem_mask: ALL_STEMS,
                chop_length: 2,
                tempo_scale: 1.0,
                pitch: Pitch::NONE,
                slicing: Slicing::Off,
            },
        }
    }
}

impl TempoSampler {
    fn param_values(&self) -> ParamValues {
        let p = &self.params;
        ParamValues {
            stem_mask: p.stem_mask(),
            chop_length: p.chop_length.value().bars(),
            tempo_scale: p.tempo_scale.value().factor(),
            pitch: p.pitch(),
            slicing: p.slice.value().slicing(),
        }
    }

    /// A pad was hit: start its clip from the top at `velocity` (0..1).
    /// Song pads play their chop tile; otherwise the current clip. In Mono
    /// mode the pads already playing are released (choked).
    fn pad_on(&mut self, note: u8, velocity: f32) {
        let (clip, pad) = match self.pads.as_deref() {
            Some(set) if !set.play_current => {
                let k = note.checked_sub(FIRST_PAD_NOTE).map(usize::from);
                match k.and_then(|k| Some((set.clips.get(k)?.clone(), k))) {
                    Some((clip, k)) => (clip, Some(k)),
                    None => return, // no tile for this pad (or still rendering)
                }
            }
            _ => match self.playing_loop.clone() {
                Some(clip) => (clip, None),
                None => return,
            },
        };
        if self.params.pad_mode.value() == PadMode::Mono {
            for v in self.voices.iter_mut().flatten() {
                v.held = false;
            }
        }
        // A free slot, else the quietest voice (released ones first).
        let slot = self.voices.iter().position(|v| v.is_none()).unwrap_or_else(|| {
            (0..MAX_VOICES)
                .min_by(|&a, &b| {
                    let key = |i: usize| self.voices[i].as_ref().map_or((false, 0.0), |v| (v.held, v.level));
                    let (ka, kb) = (key(a), key(b));
                    (ka.0, ka.1).partial_cmp(&(kb.0, kb.1)).unwrap_or(std::cmp::Ordering::Equal)
                })
                .unwrap_or(0)
        });
        let loudness = if !self.params.match_loudness.value() {
            1.0
        } else if pad.is_some() {
            self.pads.as_deref().map_or(1.0, |set| set.gain)
        } else {
            self.shared.preview_gain.load(Ordering::Relaxed)
        };
        let voice = Voice { note, clip, pad, pos: 0.0, level: 0.0, gain: velocity.clamp(0.0, 1.0) * loudness, held: true };
        if let Some(old) = self.voices[slot].replace(voice) {
            let _ = self.to_garbage.push(old.clip); // freed off the audio thread
        }
        self.last_voice = slot;
        self.publish_pads_down();
    }

    /// A pad was released: its voices fade out. One-shots play to their end
    /// (like a Drum Rack's one-shot samples), unless choked in Mono mode.
    fn pad_off(&mut self, note: u8) {
        for v in self.voices.iter_mut().flatten() {
            if v.note == note && !v.clip.one_shot {
                v.held = false;
            }
        }
        self.publish_pads_down();
    }

    /// Tells the GUI which tiles have their pad held.
    fn publish_pads_down(&self) {
        let mask = self
            .voices
            .iter()
            .flatten()
            .filter(|v| v.held)
            .filter_map(|v| v.pad.filter(|&k| k < 64))
            .fold(0u64, |m, k| m | 1 << k);
        self.shared.pads_down.store(mask, Ordering::Relaxed);
    }
}

impl Plugin for TempoSampler {
    const NAME: &'static str = "chopsuey";
    const VENDOR: &'static str = "Toronto Audio Company";
    // Release blocker: the company site and support address go here.
    const URL: &'static str = "";
    const EMAIL: &'static str = "";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    // An instrument: stereo out, no audio in. Previews (mouse or MIDI pad)
    // are its output.
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[AudioIOLayout {
        main_input_channels: None,
        main_output_channels: NonZeroU32::new(2),
        ..AudioIOLayout::const_default()
    }];
    // Pads: note 36 (C1) plays the first chop tile, 37 the second, ...
    const MIDI_INPUT: MidiConfig = MidiConfig::Basic;

    type SysExMessage = ();
    type BackgroundTask = Task;

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    fn task_executor(&mut self) -> TaskExecutor<Self> {
        let shared = self.shared.clone();
        Box::new(move |task| {
            crate::safety::guard("background task", || match task {
                Task::Render { id, bpm } => shared.render(id, bpm),
                Task::ApplyParams(values) => shared.apply_params(values),
            });
        })
    }

    fn editor(&mut self, async_executor: AsyncExecutor<Self>) -> Option<Box<dyn Editor>> {
        editor::create(
            self.shared.clone(),
            async_executor,
            self.params.clone(),
            self.params.editor_state.clone(),
        )
    }

    fn initialize(
        &mut self,
        _layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        _context: &mut impl InitContext<Self>,
    ) -> bool {
        self.sample_rate = buffer_config.sample_rate;
        self.preview_fade_coef = 1.0 - (-1.0 / (PREVIEW_FADE_SECS * self.sample_rate)).exp();
        self.pad_attack_coef = 1.0 - (-1.0 / (PAD_ATTACK_SECS * self.sample_rate)).exp();
        // Renders are made at the host's rate: if that changed, re-render
        // (the audio thread asks once it sees a tempo).
        let rate = self.sample_rate.round() as u32;
        if self.shared.host_rate.swap(rate, Ordering::Relaxed) != rate {
            self.requested_bpm = 0.0;
        }
        // Put back the Live set's saved state if the host has loaded some
        // since the last call. Live activates the plugin (one initialize)
        // before loading the set's state (another initialize), so this can't
        // be a first-call-only check. Sample-rate changes etc. find nothing new.
        if self.shared.restore_if_loaded() {
            self.requested_bpm = 0.0; // render the restored selection
        }
        // Parameter values as loaded are what's in effect (the session state
        // saved with them agrees); only later changes need applying. The
        // pitch lives only in its parameters: take it from them, and
        // re-render if it differs from what was playing.
        self.applied_params = self.param_values();
        // Recover from an audio-thread panic: start again with no voices.
        if self.faulted {
            self.faulted = false;
            self.shared.audio_fault.store(false, Ordering::Relaxed);
            for v in self.voices.iter_mut() {
                if let Some(v) = v.take() {
                    let _ = self.to_garbage.push(v.clip);
                }
            }
        }
        if self.shared.set_pitch(self.applied_params.pitch) {
            self.requested_bpm = 0.0;
        }
        // So does the slicing; the pads are made after the next render.
        self.shared.slicing.store(self.applied_params.slicing.index(), Ordering::Relaxed);
        true
    }

    fn process(
        &mut self,
        buffer: &mut Buffer,
        _aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        // A panic unwinding into the host would abort it (Live quits, the
        // set is lost). Catch it, go silent, and stay silent until the host
        // re-initialises the plugin. Costs nothing unless something panics.
        if !self.faulted {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.process_block(buffer, context)));
            match result {
                Ok(status) => return status,
                Err(_) => {
                    self.faulted = true;
                    self.shared.audio_fault.store(true, Ordering::Relaxed);
                }
            }
        }
        for channel in buffer.as_slice() {
            channel.fill(0.0);
        }
        ProcessStatus::Normal
    }
}

impl TempoSampler {
    /// One block of audio: what `process` runs, inside its panic guard.
    fn process_block(&mut self, buffer: &mut Buffer, context: &mut impl ProcessContext<Self>) -> ProcessStatus {
        // An instrument: the output starts silent and previews are added.
        for channel in buffer.as_slice() {
            channel.fill(0.0);
        }

        // 0. MIDI pads: take the newest pad set, then this block's notes.
        while let Ok(set) = self.from_pads.pop() {
            if let Some(old) = self.pads.replace(set) {
                let _ = self.to_pad_garbage.push(old); // freed off the audio thread
            }
        }
        // Notes are applied at their exact sample in step 4b. A fixed-size
        // list: no allocation on the audio thread (extra notes are dropped).
        let mut notes = [(0u32, 0u8, 0.0f32, false); 128];
        let mut note_count = 0;
        while let Some(event) = context.next_event() {
            let note = match event {
                NoteEvent::NoteOn { timing, note, velocity, .. } => (timing, note, velocity, true),
                NoteEvent::NoteOff { timing, note, .. } => (timing, note, 0.0, false),
                _ => continue,
            };
            if note_count < notes.len() {
                notes[note_count] = note;
                note_count += 1;
            }
        }

        // Parameters changed (automation, MIDI mapping, the GUI): apply them
        // off the audio thread.
        let values = self.param_values();
        if values != self.applied_params {
            self.applied_params = values;
            context.execute_background(Task::ApplyParams(values));
        }

        let t = context.transport();
        let shared = &self.shared;
        let out = &shared.transport;

        // 1. Publish transport info for the GUI. Ableton reports tempo even while stopped.
        if let Some(tempo) = t.tempo {
            out.tempo.store(tempo as f32, Ordering::Relaxed);
        }
        out.playing.store(t.playing, Ordering::Relaxed);
        if let Some(pos) = t.pos_beats() {
            out.pos_beats.store(pos, Ordering::Relaxed);
        }
        if let (Some(num), Some(den)) = (t.time_sig_numerator, t.time_sig_denominator) {
            out.time_sig_numerator.store(num, Ordering::Relaxed);
            out.time_sig_denominator.store(den, Ordering::Relaxed);
        }

        // 2. Ask for a re-stretch once the tempo has been stable for a moment.
        if let Some(tempo) = t.tempo {
            let tempo = tempo as f32;
            if tempo != self.requested_bpm {
                if tempo != self.pending_bpm {
                    self.pending_bpm = tempo;
                    self.pending_samples = 0;
                }
                self.pending_samples += buffer.samples();
                if self.pending_samples as f32 >= RENDER_DEBOUNCE_SECS * self.sample_rate {
                    self.requested_bpm = tempo;
                    let id = shared.next_request();
                    context.execute_background(Task::Render { id, bpm: tempo });
                }
            }
        }

        // 3. Pick up finished renders (keep only the newest).
        while let Ok(new_loop) = self.from_render.pop() {
            // Same song re-stretched (a new tempo, or the full render taking
            // over from its start): keep our place in it, scaled by tempo.
            // A different file: start from the top.
            self.play_pos = match self.playing_loop.as_deref() {
                Some(old) if old.key == new_loop.key && new_loop.bpm > 0.0 => {
                    self.play_pos * old.bpm as f64 / new_loop.bpm as f64
                }
                _ => 0.0,
            };
            if let Some(old) = self.playing_loop.replace(new_loop) {
                // Hand the old buffer back so it's freed off the audio thread.
                // If that queue is somehow full, dropping here is the fallback.
                let _ = self.to_garbage.push(old);
            }
        }

        // 4. Mix the preview: from the clip's start, looping, at its
        // stretched tempo.
        // Ableton's stop button stops the preview too. Starting the preview
        // while stopped still works (it free-runs) for auditioning.
        if self.was_playing && !t.playing {
            shared.preview.store(false, Ordering::Relaxed);
        }
        self.was_playing = t.playing;
        // For step 4b, which can't borrow the transport.
        let t_tempo = t.tempo.unwrap_or(120.0);
        let host_beats = t.pos_beats().filter(|_| t.playing);
        let preview_on = shared.preview.load(Ordering::Relaxed);
        if preview_on && !self.was_preview_on {
            self.play_pos = 0.0; // each press starts at the top
        }
        self.was_preview_on = preview_on;
        // Only play the clip that was asked for: right after a press the
        // previous clip is still loaded until the new render arrives.
        let wanted = shared.wanted_key.load(Ordering::Relaxed);
        let ready = self
            .playing_loop
            .as_deref()
            .is_some_and(|lp| lp.frames() > 0 && (wanted == 0 || lp.key_hash == wanted));
        if !ready {
            self.preview_level = 0.0; // fade in once it arrives
        }

        // 4a. While the host plays, a loop's preview follows the host's beat
        // position (like a clip launched in Live), so it's in time with the
        // set from the first note. It re-locks only if it's off by more than
        // 10 ms: at the press, or after the host jumps (a loop brace, a
        // click in the arrangement). Stopped, it free-runs from the top.
        if ready && t.playing && self.params.sync_preview.value() {
            if let (Some(beats_now), Some(lp)) = (t.pos_beats(), self.playing_loop.as_deref()) {
                if lp.is_loop && !lp.one_shot {
                    if let Some(pos) = synced_position(beats_now, lp.beats as f64, lp.frames(), self.play_pos, lp.sample_rate) {
                        self.play_pos = pos;
                    }
                }
            }
        }

        let preview_gain =
            if self.params.match_loudness.value() { shared.preview_gain.load(Ordering::Relaxed) } else { 1.0 };
        for mut frame in buffer.iter_samples() {
            if !ready {
                break;
            }
            let target = if preview_on { 1.0 } else { 0.0 };
            self.preview_level += (target - self.preview_level) * self.preview_fade_coef;
            if self.preview_level < 1e-5 {
                self.preview_level = 0.0;
                continue;
            }
            let Some(lp) = self.playing_loop.as_deref() else { break };
            let frames = lp.frames();
            let pos = self.play_pos;
            let step = lp.sample_rate as f64 / self.sample_rate as f64;
            if lp.one_shot && pos >= (frames - 1) as f64 {
                continue; // a one-shot plays once
            }
            self.play_pos = if lp.one_shot { pos + step } else { (pos + step) % frames as f64 };
            let i0 = (pos as usize).min(frames - 1);
            let i1 = if lp.one_shot { (i0 + 1).min(frames - 1) } else { (i0 + 1) % frames };
            let frac = (pos - i0 as f64) as f32;
            // Unity gain, or loudness-matched: the level of what lands in the
            // set is up to the track.
            let level = self.preview_level * preview_gain;
            for ch in 0..2 {
                let s = lp.samples[i0 * 2 + ch] * (1.0 - frac) + lp.samples[i1 * 2 + ch] * frac;
                if let Some(o) = frame.get_mut(ch) {
                    *o += s * level;
                }
            }
        }

        // Slice tiles pressed and let go of in the window play like pads.
        let press = shared.gui_press.load(Ordering::Relaxed);
        let release = shared.gui_release.load(Ordering::Relaxed);
        let pressed_note = FIRST_PAD_NOTE.saturating_add((press & 0x7f) as u8);
        if press >> 8 != self.gui_pressed {
            self.gui_pressed = press >> 8;
            self.pad_on(pressed_note, 1.0);
        }
        if release != self.gui_released && release == self.gui_pressed {
            self.gui_released = release;
            self.pad_off(pressed_note);
        }

        // Pad hits are remembered in beats, so what was played can be
        // dragged out as MIDI.
        let beats_per_sample = t_tempo / 60.0 / self.sample_rate as f64;
        let clock = self.clock_beats;
        self.clock_beats += buffer.samples() as f64 * beats_per_sample;

        // 4b. Pad voices: each plays its clip from the start while its pad
        // is held and fades out on release. Notes start on their own sample.
        let mut next_note = 0;
        for (i, mut frame) in buffer.iter_samples().enumerate() {
            while next_note < note_count && notes[next_note].0 as usize <= i {
                let (_, note, velocity, on) = notes[next_note];
                if on {
                    self.pad_on(note, velocity);
                } else {
                    self.pad_off(note);
                }
                let into = i as f64 * beats_per_sample;
                self.shared.played.push(clock + into, host_beats.map(|b| b + into), note, on.then_some(velocity));
                next_note += 1;
            }
            for slot in 0..MAX_VOICES {
                let Some(v) = self.voices[slot].as_mut() else { continue };
                let (target, coef) = if v.held { (1.0, self.pad_attack_coef) } else { (0.0, self.preview_fade_coef) };
                v.level += (target - v.level) * coef;
                let frames = v.clip.frames();
                let one_shot = v.clip.one_shot;
                let played_out = one_shot && v.pos >= (frames.max(1) - 1) as f64;
                if frames == 0 || (!v.held && v.level < 1e-4) || played_out {
                    if let Some(done) = self.voices[slot].take() {
                        let _ = self.to_garbage.push(done.clip);
                    }
                    if played_out {
                        self.publish_pads_down(); // its tile goes dark
                    }
                    continue;
                }
                let pos = v.pos;
                let step = v.clip.sample_rate as f64 / self.sample_rate as f64;
                v.pos = if one_shot { pos + step } else { (pos + step) % frames as f64 };
                let i0 = (pos as usize).min(frames - 1);
                let i1 = if one_shot { (i0 + 1).min(frames - 1) } else { (i0 + 1) % frames };
                let frac = (pos - i0 as f64) as f32;
                let g = v.level * v.gain;
                for ch in 0..2 {
                    let s = v.clip.samples[i0 * 2 + ch] * (1.0 - frac) + v.clip.samples[i1 * 2 + ch] * frac;
                    if let Some(o) = frame.get_mut(ch) {
                        *o += s * g;
                    }
                }
            }
        }
        // Notes past the end of the block (shouldn't happen) still count.
        while next_note < note_count {
            let (_, note, velocity, on) = notes[next_note];
            if on { self.pad_on(note, velocity) } else { self.pad_off(note) }
            next_note += 1;
        }
        let shared = &self.shared;

        // 5. Report where the preview is within the selected song (the
        // latest pad's clip first).
        if let Some(v) = self.voices[self.last_voice].as_ref() {
            if let (Some((a, b)), true) = (v.clip.span, v.clip.frames() > 0) {
                let p = a + (v.pos / v.clip.frames() as f64) as f32 * (b - a);
                shared.playhead.store(p, Ordering::Relaxed);
                return ProcessStatus::Normal;
            }
        }
        let playhead = match self.playing_loop.as_deref() {
            Some(lp) if ready && self.preview_level > 1e-3 => match lp.span {
                Some((a, b)) => a + (self.play_pos / lp.frames() as f64) as f32 * (b - a),
                None => -1.0,
            },
            _ => -1.0,
        };
        shared.playhead.store(playhead, Ordering::Relaxed);

        ProcessStatus::Normal
    }
}

/// Where a loop of `loop_beats` beats and `frames` frames should be when
/// the host is at `host_beats`, if that's more than 10 ms from `current`
/// (measured around the loop, so the wrap point isn't a jump).
fn synced_position(host_beats: f64, loop_beats: f64, frames: usize, current: f64, sample_rate: u32) -> Option<f64> {
    if loop_beats <= 0.0 || frames == 0 {
        return None;
    }
    let frames = frames as f64;
    let target = host_beats.rem_euclid(loop_beats) / loop_beats * frames;
    let off = (target - current + frames * 1.5).rem_euclid(frames) - frames * 0.5;
    (off.abs() > 0.010 * sample_rate as f64).then_some(target)
}

impl ClapPlugin for TempoSampler {
    // Hosts identify the plugin by this: never change it after release.
    const CLAP_ID: &'static str = "com.torontoaudiocompany.chopsuey";
    const CLAP_DESCRIPTION: Option<&'static str> =
        Some("Browse, chop and stretch samples to your set's tempo");
    const CLAP_MANUAL_URL: Option<&'static str> = None;
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = &[
        ClapFeature::Instrument,
        ClapFeature::Sampler,
        ClapFeature::Stereo,
    ];
}

impl Vst3Plugin for TempoSampler {
    // Must be exactly 16 bytes and never change once people use the plugin,
    // or Ableton will treat it as a different plugin. It keeps the old name
    // on purpose so sets made before the rename still find it.
    const VST3_CLASS_ID: [u8; 16] = *b"TempoSamplerV001";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] =
        &[Vst3SubCategory::Instrument, Vst3SubCategory::Sampler, Vst3SubCategory::Stereo];
}

nih_export_clap!(TempoSampler);
nih_export_vst3!(TempoSampler);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_follows_host_beats() {
        // A 4-beat loop of 48 000 frames: 12 000 frames a beat.
        let at = |beats, current| synced_position(beats, 4.0, 48_000, current, 48_000);
        assert_eq!(at(0.0, 0.0), None, "already in place");
        assert_eq!(at(1.0, 0.0), Some(12_000.0), "pressed on beat 2: starts a beat in");
        assert_eq!(at(9.5, 0.0), Some(18_000.0), "bar 3, beat 2.5");
        assert_eq!(at(1.0, 12_100.0), None, "within 10 ms: left alone");
        assert_eq!(at(0.001, 47_990.0), None, "across the wrap is close, not a jump");
        assert_eq!(at(-1.0, 0.0), Some(36_000.0), "count-in before bar 1");
        assert_eq!(at(1.0, 0.0).is_some(), synced_position(1.0, 0.0, 48_000, 0.0, 48_000).is_none());
    }

    /// Sets saved before the session had a version still load.
    #[test]
    fn old_session_state_loads() {
        let old = r#"{"key":"/x/a.wav","path":"/x/a.wav","name":"a","bpm":120.0,"is_song":false,"chop":[10,20],"chop_length":2,"stem_switches":15}"#;
        let s: SessionState = serde_json::from_str(old).unwrap();
        assert_eq!((s.version, s.file_size, s.chop), (0, None, Some((10, 20))));
    }
    use std::time::{Duration, Instant};

    fn wait_rendered(shared: &Shared, id: u64) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while shared.rendered_request.load(Ordering::Relaxed) != id {
            assert!(Instant::now() < deadline, "render {id} did not finish");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn one_shots_are_found_and_play_at_their_own_speed() {
        // A 70 s "song": the test loop (bar chops), then shouts with pauses.
        let sr = 48_000usize;
        let looped = LoopAsset::test_loop().stretch_to(97.0).samples;
        let mut samples = Vec::new();
        while samples.len() < 2 * sr * 50 {
            samples.extend_from_slice(&looped);
        }
        for k in 0..8 {
            samples.extend(std::iter::repeat(0.0).take(2 * sr)); // 1 s pause
            let len = sr * (5 + k) / 10; // 0.5 .. 1.2 s
            samples.extend((0..len).flat_map(|i| {
                let v = 0.4 * (std::f32::consts::TAU * 300.0 * i as f32 / sr as f32).sin();
                [v, v]
            }));
        }
        samples.extend(std::iter::repeat(0.0).take(2 * sr * 4));
        let dir = std::env::temp_dir().join(format!("tempo-sampler-shots-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shouts.wav");
        let spec = hound::WavSpec { channels: 2, sample_rate: 48_000, bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        samples.iter().for_each(|s| w.write_sample(*s).unwrap());
        w.finalize().unwrap();

        let plugin = TempoSampler::default();
        let shared = plugin.shared.clone();
        *shared.selection.locked() = Selection {
            key: path.to_string_lossy().into(),
            path: Some(path.clone()),
            name: "shouts".into(),
            bpm: 97.0,
            chop: None,
            stem_mask: ALL_STEMS,
        };
        let src = shared.source(&shared.selection.locked().clone()).unwrap();
        let selection = shared.selection.locked().clone();
        shared.analyse_if_song(&selection, &src);
        let view = shared.song_view.locked().clone().expect("analysed");
        let shots: Vec<usize> = (0..view.chops.len()).filter(|&i| view.chops[i].bars == one_shots::ONE_SHOT).collect();
        assert!(shots.len() >= 8, "{} one-shots", shots.len());
        assert!(view.chops.iter().any(|c| c.bars == 2), "bar chops too");
        // Bar chops first, one-shots after.
        assert!(shots.iter().all(|&i| i >= view.chops.len() - shots.len()));

        // The last shout (1.2 s), at 140 BPM: its own length, plays once.
        let i = *shots.last().unwrap();
        let chop = view.chops[i].clone();
        shared.selection.locked().chop = Some(ChopSel { index: i, number: shots.len(), chop: chop.clone() });
        let id = shared.next_request();
        shared.render(id, 140.0);
        let r = shared.current().unwrap();
        assert!(r.one_shot && !r.is_loop);
        assert_eq!(r.frames(), chop.end - chop.start);
        let secs = r.frames() as f32 / sr as f32;
        assert!((secs - 1.2).abs() < 0.1, "{secs} s");
        assert_eq!(r.file_name(), format!("shouts - one shot {}.wav", shots.len()));
        // Same stems: nothing to redo.
        assert!(!shared.update_one_shots(&shared.selection.locked().clone()));
    }

    #[test]
    fn transpose_param_rerenders_at_the_new_pitch() {
        let plugin = TempoSampler::default();
        let shared = plugin.shared.clone();
        shared.transport.tempo.store(100.0, Ordering::Relaxed);
        let mut values = plugin.param_values();
        let id = shared.next_request();
        shared.render(id, 100.0);
        assert_eq!(shared.current().unwrap().pitch, Pitch::NONE);
        let plain = shared.current().unwrap();

        values.pitch = Pitch { semitones: 3, cents: -20, repitch: false };
        shared.apply_params(values);
        let pitched = shared.current().unwrap();
        assert_eq!(pitched.pitch, values.pitch);
        assert_eq!(pitched.frames(), plain.frames(), "tempo unchanged");
        assert!(pitched.samples != plain.samples);
        assert!(pitched.file_name().ends_with("100 BPM +3st -20ct.wav"), "{}", pitched.file_name());

        // Applying the same values again does nothing.
        shared.apply_params(values);
        assert!(Arc::ptr_eq(&pitched, &shared.current().unwrap()));
    }

    #[test]
    fn song_select_analyse_and_render_chop() {
        // A 40 s "song": the test loop at 97 BPM repeated, after a short intro.
        let looped = LoopAsset::test_loop().stretch_to(97.0).samples;
        let mut samples = vec![0.0f32; 2 * 24_000];
        while samples.len() < 2 * 48_000 * 40 {
            samples.extend_from_slice(&looped);
        }
        let dir = std::env::temp_dir().join(format!("tempo-sampler-engine-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        samples.iter().for_each(|s| w.write_sample(*s).unwrap());
        w.finalize().unwrap();

        let plugin = TempoSampler::default();
        let shared = plugin.shared.clone();
        *shared.selection.locked() = Selection {
            key: path.to_string_lossy().into(),
            path: Some(path.clone()),
            name: "song".into(),
            bpm: 97.0,
            chop: None,
            stem_mask: ALL_STEMS,
        };

        // Whole song at 120 BPM: analysed, then stretched on its own thread.
        let id = shared.next_request();
        shared.render(id, 120.0);
        let deadline = Instant::now() + Duration::from_secs(30);
        while shared.song_view.locked().is_none() {
            assert!(Instant::now() < deadline, "song not analysed");
            std::thread::sleep(Duration::from_millis(5));
        }
        let view = shared.song_view.locked().clone().expect("song analysed");
        assert!(view.chops.len() >= chops::MIN_CHOPS);
        assert_eq!(view.peaks.len(), view.frames.div_ceil(PEAK_FRAMES));
        wait_rendered(&shared, id);
        let whole = shared.current().unwrap();
        assert!(!whole.is_loop);
        assert_eq!(whole.span, Some((0.0, 1.0)));
        let expected = (samples.len() / 2) as f64 * 97.0 / 120.0;
        assert!((whole.frames() as f64 - expected).abs() < 2.0);

        // Pick the first chop: rendered as an exact loop at 120 BPM.
        let chop = view.chops[0].clone();
        shared.selection.locked().chop = Some(ChopSel { index: 0, number: 1, chop: chop.clone() });
        let id = shared.next_request();
        shared.render(id, 120.0);
        wait_rendered(&shared, id);
        let r = shared.current().unwrap();
        assert!(r.is_loop);
        assert_eq!(r.key, shared.selection.locked().render_key());
        assert_eq!(r.name, format!("song - {} bar chop 1", chop.bars));
        let bar_frames = 4.0 * 60.0 / 120.0 * 48_000.0;
        let bars = r.frames() as f32 / bar_frames;
        assert!((bars - chop.bars as f32).abs() < 0.001, "{bars} bars, want {}", chop.bars);
        let (a, b) = r.span.unwrap();
        assert!(a < b && b <= 1.0);

        // Dragging a chop that hasn't been rendered stretches it on the spot.
        std::env::set_var("TEMPO_SAMPLER_EXPORT_DIR", dir.join("export"));
        let other = view.chops.iter().position(|c| c.bars != chop.bars || c.start != chop.start).unwrap();
        let mut sel = shared.selection.locked().clone();
        sel.chop = Some(ChopSel { index: other, number: 2, chop: view.chops[other].clone() });
        let t = Instant::now();
        let path = shared.export_for_drag(&sel, 120.0).unwrap();
        assert!(t.elapsed() < Duration::from_millis(500), "took {:?}", t.elapsed());
        let reader = hound::WavReader::open(&path).unwrap();
        let bars = reader.duration() as f32 / bar_frames;
        assert!((bars - view.chops[other].bars as f32).abs() < 0.001, "{bars} bars");
        assert!(path.starts_with(dir.join("export")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The waveform drawn with some stems off is that of their mix.
    #[test]
    fn stem_peaks_match_their_mix() {
        let x: Vec<f32> = (0..1_200_002).map(|i| ((i as f32) * 0.37).sin() * (i % 7) as f32 * 0.1).collect();
        let st = stems::Stems { sample_rate: 48_000, stems: [x.clone(), x.clone(), vec![0.0; x.len()], x.clone()] };
        let mixed = stems::mix(&st, 0b1011, 0, x.len() / 2);
        let mono: Vec<f32> = mixed.chunks(2).map(|f| (f[0] + f[1]) * 0.5).collect();
        let (got, want) = (mixed_peaks(&st, 0b1011), peaks_of(&mono, PEAK_FRAMES));
        assert_eq!(got.len(), want.len());
        let close = |a: f32, b: f32| (a - b).abs() < 1e-5;
        assert!(got.iter().zip(&want).all(|(g, w)| close(g.0, w.0) && close(g.1, w.1)));
    }

    /// MIDI pads: a song's chop tiles of the shown length are rendered ahead
    /// in tile order, and note 36 + k starts tile k from its first sample.
    #[test]
    fn midi_pads_play_chop_tiles() {
        let looped = LoopAsset::test_loop().stretch_to(97.0).samples;
        let mut samples = vec![0.0f32; 2 * 24_000];
        while samples.len() < 2 * 48_000 * 40 {
            samples.extend_from_slice(&looped);
        }
        let dir = std::env::temp_dir().join(format!("tempo-sampler-pads-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.wav");
        let spec = hound::WavSpec { channels: 2, sample_rate: 48_000, bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        samples.iter().for_each(|s| w.write_sample(*s).unwrap());
        w.finalize().unwrap();

        let mut plugin = TempoSampler::default();
        let shared = plugin.shared.clone();
        shared.transport.tempo.store(120.0, Ordering::Relaxed);
        *shared.selection.locked() = Selection {
            key: path.to_string_lossy().into(),
            path: Some(path.clone()),
            name: "song".into(),
            bpm: 97.0,
            chop: None,
            stem_mask: ALL_STEMS,
        };
        let id = shared.next_request();
        shared.render(id, 120.0);

        // The full set arrives after an empty "rendering" one.
        let deadline = Instant::now() + Duration::from_secs(30);
        let set = loop {
            assert!(Instant::now() < deadline, "no pad set");
            match plugin.from_pads.pop() {
                Ok(set) if !set.clips.is_empty() => break set,
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        };
        let view = shared.song_view.locked().clone().unwrap();
        let length = shared.chop_length.load(Ordering::Relaxed);
        let tiles: Vec<usize> = (0..view.chops.len()).filter(|&i| view.chops[i].bars == length).collect();
        assert_eq!(set.clips.len(), tiles.len());
        let frames = view.frames as f32;
        for (clip, &i) in set.clips.iter().zip(&tiles) {
            assert_eq!(clip.span.unwrap().0, view.chops[i].start as f32 / frames, "pads follow tile order");
        }
        let bar_frames = 4.0 * 60.0 / 120.0 * 48_000.0;
        for clip in &set.clips {
            assert!(clip.is_loop);
            assert!((clip.frames() as f32 / bar_frames - length as f32).abs() < 0.001);
        }

        // Note 36 plays the first tile from the top; 35 does nothing.
        plugin.pads = Some(set.clone());
        plugin.pad_on(35, 1.0);
        assert!(plugin.voices.iter().all(|v| v.is_none()));
        plugin.pad_on(36, 0.5);
        let v = plugin.voices[plugin.last_voice].as_ref().unwrap();
        assert_eq!((v.note, v.pad, v.pos, v.gain), (36, Some(0), 0.0, 0.5));
        assert!(Arc::ptr_eq(&v.clip, &set.clips[0]));
        assert_eq!(shared.pads_down.load(Ordering::Relaxed), 0b01);

        // Mono (the default): the next pad chokes the first. Poly: both play.
        plugin.pad_on(37, 1.0);
        assert_eq!(plugin.voices.iter().flatten().filter(|v| v.held).count(), 1);
        assert_eq!(shared.pads_down.load(Ordering::Relaxed), 0b10);
        plugin.pad_off(37);
        assert_eq!(shared.pads_down.load(Ordering::Relaxed), 0);
        assert!(plugin.voices.iter().flatten().all(|v| !v.held), "released voices fade out");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What a Live set saves comes back when it's reopened: the song, its
    /// chop (after analysis), the bar length and the stem switches.
    #[test]
    fn session_saved_with_the_set_is_restored() {
        let looped = LoopAsset::test_loop().stretch_to(97.0).samples;
        let mut samples = vec![0.0f32; 2 * 24_000];
        while samples.len() < 2 * 48_000 * 40 {
            samples.extend_from_slice(&looped);
        }
        let dir = std::env::temp_dir().join(format!("tempo-sampler-session-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.wav");
        let spec = hound::WavSpec { channels: 2, sample_rate: 48_000, bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        samples.iter().for_each(|s| w.write_sample(*s).unwrap());
        w.finalize().unwrap();
        let wait_view = |shared: &Shared| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while shared.song_view.locked().is_none() {
                assert!(Instant::now() < deadline, "not analysed");
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        // Session 1: pick the song, its third chop, 4 bars, drums off.
        let first = TempoSampler::default();
        let shared = first.shared.clone();
        *shared.selection.locked() = Selection {
            key: path.to_string_lossy().into(),
            path: Some(path.clone()),
            name: "song".into(),
            bpm: 97.0,
            chop: None,
            stem_mask: ALL_STEMS,
        };
        let id = shared.next_request();
        shared.render(id, 120.0);
        wait_view(&shared);
        let view = shared.song_view.locked().clone().unwrap();
        let chop = view.chops[2].clone();
        shared.selection.locked().chop = Some(ChopSel { index: 2, number: 3, chop: chop.clone() });
        shared.chop_length.store(4, Ordering::Relaxed);
        shared.stem_switches.store(0b1110, Ordering::Relaxed);
        shared.want_selection();
        // What Live stores: the persisted field, serialised.
        let saved = serde_json::to_string(&*first.params.session.locked()).unwrap();

        // Session 2: a fresh plugin, in Live's order: activated (initialize
        // with nothing loaded yet), then given the set's state (initialize
        // again).
        let second = TempoSampler::default();
        let shared2 = second.shared.clone();
        assert!(!shared2.restore_if_loaded(), "nothing loaded yet");
        let mut state: SessionState = serde_json::from_str(&saved).unwrap();
        assert!(state.is_song);
        // Don't start a stem split here: it would share the GPU with the
        // stems test running alongside (the plugin only ever runs one).
        state.is_song = false;
        *second.params.session.locked() = state;
        assert!(shared2.restore_if_loaded(), "state loaded after activation");
        assert!(!shared2.restore_if_loaded(), "a later initialize changes nothing");
        assert_eq!(shared2.selection.locked().key, path.to_string_lossy());
        assert_eq!(shared2.chop_length.load(Ordering::Relaxed), 4);
        assert_eq!(shared2.stem_switches.load(Ordering::Relaxed), 0b1110);
        let id = shared2.next_request();
        shared2.render(id, 120.0);
        wait_view(&shared2);
        let deadline = Instant::now() + Duration::from_secs(10);
        while shared2.selection.locked().chop.is_none() {
            assert!(Instant::now() < deadline, "chop not restored");
            std::thread::sleep(Duration::from_millis(5));
        }
        let restored = shared2.selection.locked().chop.clone().unwrap();
        assert_eq!((restored.index, restored.chop.start, restored.chop.end), (2, chop.start, chop.end));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A 40 s "song" (the test loop at 97 BPM after a short intro) in a
    /// folder of its own, selected in a new plugin and analysed.
    fn analysed_song(test: &str) -> (TempoSampler, Arc<Shared>, PathBuf) {
        let looped = LoopAsset::test_loop().stretch_to(97.0).samples;
        let mut samples = vec![0.0f32; 2 * 24_000];
        while samples.len() < 2 * 48_000 * 40 {
            samples.extend_from_slice(&looped);
        }
        let dir = std::env::temp_dir().join(format!("tempo-sampler-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.wav");
        let spec = hound::WavSpec { channels: 2, sample_rate: 48_000, bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        samples.iter().for_each(|s| w.write_sample(*s).unwrap());
        w.finalize().unwrap();
        let plugin = TempoSampler::default();
        let shared = plugin.shared.clone();
        shared.transport.tempo.store(120.0, Ordering::Relaxed);
        *shared.selection.locked() = Selection {
            key: path.to_string_lossy().into(),
            path: Some(path),
            name: "song".into(),
            bpm: 97.0,
            chop: None,
            stem_mask: ALL_STEMS,
        };
        let selection = shared.selection.locked().clone();
        let src = shared.source(&selection).unwrap();
        shared.analyse_if_song(&selection, &src);
        assert!(shared.view().is_some());
        (plugin, shared, dir)
    }

    fn render_now(shared: &Arc<Shared>, bpm: f32) -> Arc<RenderedLoop> {
        let id = shared.next_request();
        shared.render(id, bpm);
        wait_rendered(shared, id);
        shared.current().unwrap()
    }

    /// The pads' set, once it's made (and `ok` says it's the one meant).
    fn wait_pads(shared: &Shared, ok: impl Fn(&PadSet) -> bool) -> Arc<PadSet> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(set) = shared.pad_set().filter(|s| ok(s)) {
                return set;
            }
            assert!(Instant::now() < deadline, "no such pad set");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn dragging_across_the_waveform_picks_whole_beats() {
        let (_plugin, shared, dir) = analysed_song("ranges");
        let v = shared.view().unwrap();
        let b = &v.beats;
        let near = |i: usize| b[i] + 3_000; // a bit off beat i
        assert_eq!(v.range(b[8], near(11), false), (b[8], b[11]));
        assert_eq!(v.range(b[8], near(5), false), (b[5], b[8]), "backwards");
        assert_eq!(v.range(b[8], near(8), false), (b[8], b[9]), "never less than a beat");
        assert_eq!(v.range(b[8], b[8] - 3_000, false), (b[7], b[8]));
        assert_eq!(v.range(b[8], near(11), true), (b[8], near(11)), "free of the beats");
        assert_eq!(v.range(b[8], b[8] + 10, true), (b[8], b[8] + 2_400), "at least 50 ms");
        assert_eq!(v.range(b[8], usize::MAX, false).1, *b.last().unwrap());

        // Moving keeps the length in beats, and stays inside the song.
        assert_eq!(v.moved((b[8], b[11]), near(20), false), (b[20], b[23]));
        let n = b.len();
        assert_eq!(v.moved((b[8], b[11]), v.frames, false), (b[n - 4], b[n - 1]));
        assert_eq!(v.moved((b[8], b[11]), 0, false).0, b[0]);
        assert_eq!(v.moved((100, 5_100), 777, true), (777, 5_777));

        // Pressing gives the bars there: the suggested chop, if one starts
        // on that bar.
        let c = v.chops.iter().find(|c| c.bars == 2).unwrap();
        assert_eq!(v.bars_at(c.start + 1_000, 2).unwrap(), *c);
        let four = v.bars_at(v.bar_starts[3] + 1_000, 4).unwrap();
        assert_eq!((four.start, four.beats), (v.bar_starts[3], 16.0));

        // The zoom stays inside the song and follows what's selected.
        assert_eq!(shared.visible(&v), (0.0, v.frames as f64));
        shared.show_range(&v, -50_000.0, 100_000.0);
        assert_eq!(shared.visible(&v), (0.0, 150_000.0));
        shared.reveal(&v, 10_000, 20_000);
        assert_eq!(shared.visible(&v), (0.0, 150_000.0), "already in view");
        shared.reveal(&v, 400_000, 420_000);
        assert_eq!(shared.visible(&v), (335_000.0, 485_000.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pick three beats by hand, keep them, and find them again in a
    /// reopened set and in a new one.
    #[test]
    fn own_chops_are_kept() {
        let (plugin, shared, dir) = analysed_song("mine");
        let v = shared.view().unwrap();
        let (start, end) = (v.beats[9], v.beats[12]);
        assert!(shared.pick(start, end));
        assert!(!shared.pick(start, end), "the same again");
        assert!(!shared.is_kept());
        let r = render_now(&shared, 120.0);
        assert_eq!(shared.selected_tile.load(Ordering::Relaxed), -2, "no tile yet");
        assert!(r.is_loop, "whole beats repeat");
        assert_eq!((r.beats, r.frames()), (3.0, 72_000));
        assert!(r.name.starts_with("song - bar ") && r.name.ends_with("(3 beats)"), "{}", r.name);

        shared.keep_chop(None);
        let v = shared.view().unwrap();
        let mine = v.group(chops::MINE);
        assert_eq!(mine, v.chops.len() - 1..v.chops.len(), "last in the list");
        assert!(shared.is_kept());
        assert_eq!(shared.selected_tile.load(Ordering::Relaxed), mine.start as i64);
        assert_eq!(shared.chop_length.load(Ordering::Relaxed), chops::MINE);
        // A second one, then the first is stretched by a beat.
        shared.pick(v.beats[20], v.beats[24]);
        shared.keep_chop(None);
        shared.pick(start, v.beats[13]);
        shared.keep_chop(Some((start, end)));
        let v = shared.view().unwrap();
        let mine: Vec<_> = v.chops[v.group(chops::MINE)].iter().map(|c| (c.start, c.end)).collect();
        assert_eq!(mine, [(start, v.beats[13]), (v.beats[20], v.beats[24])]);
        // They're on the pads.
        let set = wait_pads(&shared, |s| s.clips.len() == 2);
        assert_eq!((set.clips[0].beats, set.clips[1].beats), (4.0, 4.0));

        // Reopened: the same chop is selected, and both are there.
        shared.want_selection();
        let mut state: SessionState =
            serde_json::from_str(&serde_json::to_string(&*plugin.params.session.locked()).unwrap()).unwrap();
        assert!(state.picked && state.edits.chops == mine);
        state.is_song = false; // no stem split in tests
        let reopened = TempoSampler::default();
        *reopened.params.session.locked() = state;
        let shared2 = reopened.shared.clone();
        assert!(shared2.restore_if_loaded());
        let selection = shared2.selection.locked().clone();
        let src = shared2.source(&selection).unwrap();
        shared2.analyse_if_song(&selection, &src);
        let (_, c) = shared2.selected_chop().expect("chop restored");
        assert_eq!((c.start, c.end), mine[0]);
        assert!(shared2.is_kept());
        // Forgetting one leaves the other.
        shared2.forget_chop();
        let v2 = shared2.view().unwrap();
        assert_eq!(v2.group(chops::MINE).len(), 1);
        assert!(!shared2.is_kept());
        // The first set still has its own two.
        assert_eq!(shared.edits_for(&v.key).chops.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bar_can_be_moved_and_put_back() {
        let (_plugin, shared, dir) = analysed_song("barfix");
        let before = shared.view().unwrap();
        // Two beats into bar 5.
        let at = before.beats.iter().position(|&b| b == before.bar_starts[4]).unwrap() + 2;
        let wait = |ok: &dyn Fn(&SongView) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let v = shared.view().unwrap();
                if ok(&v) {
                    return v;
                }
                assert!(Instant::now() < deadline, "bars not updated");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        shared.fix_bars(Some(before.beats[at]));
        let v = wait(&|v| !v.bar_fixes.is_empty());
        assert!(v.bar_starts.contains(&before.beats[at]));
        assert!(v.bar_starts.contains(&before.beats[at + 4]), "and every bar after it");
        assert_eq!(v.bar_starts[..5], before.bar_starts[..5], "bars before it stay");
        assert!(v.chops.iter().filter(|c| c.bars == 1).all(|c| v.bar_starts.contains(&c.start)));
        shared.fix_bars(None);
        let v = wait(&|v| v.bar_fixes.is_empty());
        assert_eq!(v.bar_starts, before.bar_starts);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A chop sliced across the pads, dragged out as a set and as MIDI.
    #[test]
    fn slices_fill_the_pads_and_export_in_order() {
        let (mut plugin, shared, dir) = analysed_song("slices");
        let v = shared.view().unwrap();
        shared.select_chop(v.chops[v.group(2)][0].clone());
        let whole = render_now(&shared, 120.0);
        shared.set_slicing(Slicing::Eighths);
        let set = wait_pads(&shared, |s| s.slices.is_some());
        assert_eq!((set.clips.len(), shared.slice_tiles.load(Ordering::Relaxed)), (16, 16));
        assert_eq!(set.clips.iter().map(|c| c.frames()).sum::<usize>(), whole.frames(), "nothing lost");
        assert!(set.clips.iter().all(|c| c.one_shot));

        // Files: numbered like the pads.
        std::env::set_var("TEMPO_SAMPLER_EXPORT_DIR", std::env::temp_dir().join("tempo-sampler-test-export"));
        let files = shared.export_pads().unwrap();
        let names: Vec<String> = files.iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert!(names[0].starts_with("01 ") && names[15].starts_with("16 "), "{names:?}");
        assert!(names.is_sorted());
        for (file, clip) in files.iter().zip(&set.clips) {
            assert_eq!(hound::WavReader::open(file).unwrap().duration() as usize, clip.frames());
        }
        // Dragged again: the same files, not more of them.
        assert_eq!(shared.export_pads().unwrap(), files);

        // MIDI: the chop as it was, until something is played.
        let (file, played) = shared.export_midi().unwrap();
        assert!(!played && std::fs::read(&file).unwrap().starts_with(b"MThd"));
        let pattern = set.in_order();
        assert_eq!((pattern.beats, pattern.notes.len()), (8.0, 16));
        assert!((pattern.notes[4].start - 2.0).abs() < 0.07, "slice 5 is on beat 3");
        shared.played.push(10.0, None, 40, Some(1.0));
        assert!(shared.export_midi().unwrap().1);

        // A slice pressed in the window plays its pad, and lets go of it.
        plugin.pads = Some(set.clone());
        shared.press_pad(3);
        assert_eq!(shared.gui_press.load(Ordering::Relaxed), 1 << 8 | 3);
        shared.release_pad();
        assert_eq!(shared.gui_release.load(Ordering::Relaxed), 1);

        // Another chop: sliced again, and what was played is forgotten.
        shared.select_chop(v.chops[v.group(2)][1].clone());
        render_now(&shared, 120.0);
        wait_pads(&shared, |s| s.slices.is_some() && !Arc::ptr_eq(&s.clips[0], &set.clips[0]));
        assert_eq!(shared.played.count(), 0);
        // Off: the chops are back.
        shared.set_slicing(Slicing::Off);
        let set = wait_pads(&shared, |s| s.slices.is_none());
        assert_eq!(set.clips.len(), v.group(2).len());
        assert_eq!(shared.slice_tiles.load(Ordering::Relaxed), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repitch_param_rerenders_like_a_record() {
        let plugin = TempoSampler::default();
        let shared = plugin.shared.clone();
        shared.transport.tempo.store(100.0, Ordering::Relaxed);
        let stretched = render_now(&shared, 100.0);
        let mut values = plugin.param_values();
        values.pitch.repitch = true;
        shared.apply_params(values);
        let r = shared.current().unwrap();
        assert!(r.pitch.repitch && r.samples != stretched.samples);
        assert_eq!((r.frames(), r.bpm), (stretched.frames(), 100.0));
        assert!(r.file_name().ends_with("100 BPM repitched.wav"), "{}", r.file_name());
    }

    /// Times every main path on real files. Not part of the normal run:
    ///   TEMPO_SAMPLER_BENCH_FILES="loop.aif;song.wav;..." \
    ///   cargo test --release --lib bench_paths -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_paths() {
        let ms = |t: Instant| format!("{:7.1} ms", t.elapsed().as_secs_f64() * 1000.0);
        let files = std::env::var("TEMPO_SAMPLER_BENCH_FILES").expect("TEMPO_SAMPLER_BENCH_FILES");
        let export = std::env::temp_dir().join(format!("tempo-sampler-bench-{}", std::process::id()));
        std::env::set_var("TEMPO_SAMPLER_EXPORT_DIR", &export);

        let t = Instant::now();
        let plugin = TempoSampler::default();
        eprintln!("plugin instance               {}", ms(t));
        let shared = plugin.shared.clone();
        shared.transport.tempo.store(120.0, Ordering::Relaxed);

        for file in files.split(';').filter(|f| !f.is_empty()) {
            let path = std::path::PathBuf::from(file);
            let name = path.file_stem().unwrap().to_string_lossy().into_owned();
            eprintln!("\n== {name}");
            let t = Instant::now();
            let (stereo, sr) = audio_file::decode(&path).unwrap();
            eprintln!("decode                        {}  ({:.1} s at {sr} Hz)", ms(t), stereo.len() as f32 / 2.0 / sr as f32);
            let mono: Vec<f32> = stereo.chunks(2).map(|f| (f[0] + f[1]) * 0.5).collect();
            let t = Instant::now();
            let bpm = bpm::detect_bpm(&mono, sr).unwrap_or(120.0);
            eprintln!("detect tempo                  {}  ({bpm:.2} BPM)", ms(t));
            let t = Instant::now();
            let (window, wsr, wsecs) = audio_file::decode_mono_window(&path).unwrap();
            let wbpm = bpm::detect_bpm_window(&window, wsr, wsecs).unwrap_or(120.0);
            eprintln!("library tempo (window decode) {}  ({wbpm:.2} BPM)", ms(t));
            let (s0, l0) = bpm::analysis_window(mono.len(), sr);
            eprintln!("  window same as full decode: {}", window == mono[s0..s0 + l0]);
            let secs = stereo.len() as f32 / 2.0 / sr as f32;
            let is_song = !bpm::is_loop(secs, bpm) && secs >= SONG_MIN_SECS;
            if is_song {
                let t = Instant::now();
                let a = chops::analyse_song(&mono, sr, bpm, &[]);
                eprintln!("analyse song (chops)          {}  ({} chops)", ms(t), a.chops.len());
            }
            drop((stereo, mono));

            *shared.source.locked() = None;
            *shared.song_view.locked() = None;
            *shared.selection.locked() = Selection {
                key: path.to_string_lossy().into(),
                path: Some(path.clone()),
                name: name.clone(),
                bpm,
                chop: None,
                stem_mask: ALL_STEMS,
            };
            let t = Instant::now();
            let id = shared.next_request();
            shared.render(id, 120.0);
            eprintln!("select: render call returns   {}", ms(t));
            let want = shared.selection.locked().render_key();
            while !shared.current().is_some_and(|r| r.key == want && r.bpm == 120.0) {
                std::thread::sleep(Duration::from_millis(1));
            }
            eprintln!("select: first sound           {}", ms(t));
            wait_rendered(&shared, id);
            eprintln!("select: full render ready     {}", ms(t));
            let t = Instant::now();
            let id = shared.next_request();
            shared.render(id, 121.0);
            wait_rendered(&shared, id);
            eprintln!("re-render (tempo change)      {}", ms(t));
            let sel = shared.selection.locked().clone();
            let t = Instant::now();
            let exported = shared.export_for_drag(&sel, 121.0);
            eprintln!("drag whole file (export)      {}  ({})", ms(t), if exported.is_ok() { "ok" } else { "failed" });

            if is_song {
                while shared.song_view.locked().is_none() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let view = shared.song_view.locked().clone().unwrap();
                for (n, i) in [(1, 0usize), (2, 1)] {
                    let chop = view.chops[i].clone();
                    shared.selection.locked().chop = Some(ChopSel { index: i, number: n, chop });
                    let t = Instant::now();
                    let id = shared.next_request();
                    shared.render(id, 120.0);
                    wait_rendered(&shared, id);
                    eprintln!("click chop {n}: until audible   {}", ms(t));
                }
                let t = Instant::now();
                shared.export_current().unwrap();
                eprintln!("drag current chop (export)    {}", ms(t));
                let mut sel = shared.selection.locked().clone();
                sel.chop = Some(ChopSel { index: 5, number: 6, chop: view.chops[5].clone() });
                let t = Instant::now();
                shared.export_for_drag(&sel, 120.0).unwrap();
                eprintln!("drag unrendered chop          {}", ms(t));
                if let Some(dir) = stems::cache_dir_for(&path) {
                    let t = Instant::now();
                    if let Some(st) = stems::load_cached(&dir) {
                        eprintln!("load cached stems             {}", ms(t));
                        let t = Instant::now();
                        let mixed = stems::mix(&st, 0b0101, 0, st.stems[0].len() / 2);
                        eprintln!("mix 2 of 4 stems (whole song) {}  ({} samples)", ms(t), mixed.len());
                        *shared.stems.locked() = Some((sel.key.clone(), Arc::new(st)));
                        let t = Instant::now();
                        let o = shared.mixed_peaks(0b0101);
                        eprintln!("mixed waveform                {}  ({:?})", ms(t), o.map(|o| o.len()));
                    } else {
                        eprintln!("(no cached stems)");
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&export);
    }

    /// Needs models/htdemucs_fp16weights.onnx (not in git); skipped otherwise.
    #[test]
    fn stems_split_cache_and_mask_a_chop() {
        let model = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("models/htdemucs_fp16weights.onnx");
        if !model.exists() {
            eprintln!("skipping: model not present");
            return;
        }
        let dir = std::env::temp_dir().join(format!("tempo-sampler-stemflow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("TEMPO_SAMPLER_MODEL", &model);
        std::env::set_var("TEMPO_SAMPLER_STEM_CACHE", dir.join("cache"));

        // 24 s "song": the drum + pluck loop at 97 BPM.
        let looped = LoopAsset::test_loop().stretch_to(97.0).samples;
        let mut samples = Vec::new();
        while samples.len() < 2 * 48_000 * 24 {
            samples.extend_from_slice(&looped);
        }
        // Not a whole number of bars, so it's treated as a song, not a loop.
        samples.truncate(2 * 48_000 * 24);
        let path = dir.join("song.wav");
        let spec = hound::WavSpec { channels: 2, sample_rate: 48_000, bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        samples.iter().for_each(|s| w.write_sample(*s).unwrap());
        w.finalize().unwrap();

        let plugin = TempoSampler::default();
        let shared = plugin.shared.clone();
        shared.transport.tempo.store(120.0, Ordering::Relaxed);
        let key = path.to_string_lossy().to_string();
        *shared.selection.locked() = Selection {
            key: key.clone(),
            path: Some(path.clone()),
            name: "song".into(),
            bpm: 97.0,
            chop: None,
            stem_mask: ALL_STEMS,
        };
        let id = shared.next_request();
        shared.render(id, 120.0);
        shared.request_stems(&key, &path);
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let state = shared.stem_state.locked().1.clone();
            match state {
                StemState::Ready => break,
                StemState::Failed(e) => panic!("split failed: {e}"),
                _ => {}
            }
            assert!(Instant::now() < deadline, "split did not finish");
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(stems::cache_dir_for(&path).unwrap().join("drums.wav").exists(), "stems cached");

        // Drums only, on the first chop.
        let view = shared.song_view.locked().clone().unwrap();
        let chop = view.chops[0].clone();
        shared.stem_switches.store(0b0001, Ordering::Relaxed);
        {
            let mut sel = shared.selection.locked();
            sel.chop = Some(ChopSel { index: 0, number: 1, chop: chop.clone() });
            sel.stem_mask = shared.effective_stem_mask(&key);
            assert_eq!(sel.stem_mask, 0b0001);
        }
        let id = shared.next_request();
        shared.render(id, 120.0);
        wait_rendered(&shared, id);
        let drums = shared.current().unwrap();
        assert!(drums.key.ends_with("|stems0001"), "{}", drums.key);
        assert!(drums.name.ends_with("(drums)"), "{}", drums.name);

        // Same chop, all stems: louder than drums alone (the pluck is back).
        shared.selection.locked().stem_mask = ALL_STEMS;
        let id = shared.next_request();
        shared.render(id, 120.0);
        wait_rendered(&shared, id);
        let full = shared.current().unwrap();
        let energy = |v: &[f32]| v.iter().map(|s| (*s as f64).powi(2)).sum::<f64>();
        assert_eq!(full.frames(), drums.frames());
        assert!(energy(&full.samples) > energy(&drums.samples) * 1.05);

        // Switching stems never touched the source file.
        assert_eq!(hound::WavReader::open(&path).unwrap().duration() as usize, samples.len() / 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
