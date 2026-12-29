//! Loop assets and pitch-preserving tempo stretching.
//!
//! Nothing in here is realtime-safe (it allocates and does FFTs), so it only
//! ever runs on the background thread or in the GUI, never in `process()`.

use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A loop or song as stored on disk, at its original tempo. Always stereo.
pub struct LoopAsset {
    /// Library key (file path, or the built-in key).
    pub key: String,
    pub name: String,
    /// Tempo the loop was recorded at.
    pub bpm: f32,
    /// Length in quarter-note beats (whole beats for loops).
    pub beats: f32,
    /// Whole bars that should repeat seamlessly; otherwise a song or chop.
    pub is_loop: bool,
    pub sample_rate: u32,
    /// Interleaved stereo samples (L, R, L, R, ...). Shared with the decoded
    /// file when this is a whole file, so selecting a song doesn't copy it.
    pub samples: Arc<Vec<f32>>,
    /// Pitch shift applied while stretching (tempo unchanged).
    pub pitch: Pitch,
    /// A single sound (see `one_shots`): plays at its own speed, once.
    pub one_shot: bool,
}

/// A pitch shift like Ableton's clip Transpose and Detune: whole semitones
/// (−48..48) plus cents (−50..50). Tempo is unaffected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Pitch {
    pub semitones: i32,
    pub cents: i32,
    /// Match the tempo by playing faster or slower, like a record, so the
    /// pitch moves with it (Live's Re-Pitch warp mode), instead of
    /// stretching. The semitones and cents come on top.
    pub repitch: bool,
}

/// Semitones the pitch moves when something at `from` BPM is played at `to`
/// BPM by changing its speed.
pub fn repitch_semitones(from: f32, to: f32) -> f32 {
    if from > 0.0 && to > 0.0 { 12.0 * (to / from).log2() } else { 0.0 }
}

impl Pitch {
    pub const NONE: Pitch = Pitch { semitones: 0, cents: 0, repitch: false };

    /// The nearest whole semitones and cents to `semitones`.
    pub fn from_semitones(semitones: f32, repitch: bool) -> Pitch {
        let whole = semitones.round();
        Pitch { semitones: whole as i32, cents: ((semitones - whole) * 100.0).round() as i32, repitch }
    }

    pub fn total_semitones(self) -> f32 {
        self.semitones as f32 + self.cents as f32 / 100.0
    }

    /// No shift of its own (repitching may still move the pitch).
    pub fn is_none(self) -> bool {
        self.semitones == 0 && self.cents == 0
    }

    /// " +3st", " -2st +15ct", " repitched +20ct", or "" for no shift (file
    /// names).
    pub fn suffix(self) -> String {
        let mut s = String::new();
        if self.repitch {
            s += " repitched";
        }
        if self.semitones != 0 {
            s += &format!(" {:+}st", self.semitones);
        }
        if self.cents != 0 {
            s += &format!(" {:+}ct", self.cents);
        }
        s
    }

    /// A stretcher for stereo audio at `sample_rate`, transposing by this.
    fn stretcher(self, sample_rate: u32) -> signalsmith_stretch::Stretch {
        let mut st = signalsmith_stretch::Stretch::preset_default(2, sample_rate);
        if !self.is_none() {
            st.set_transpose_factor_semitones(self.total_semitones(), None);
        }
        st
    }
}

/// A loop stretched to a particular project tempo. Same sample rate and beat
/// length as its source, just a different number of frames.
pub struct RenderedLoop {
    pub key: String,
    pub name: String,
    pub bpm: f32,
    pub beats: f32,
    pub is_loop: bool,
    /// Where this audio sits in the selected song, as fractions (0..1) of
    /// the song's length: the whole song, or one chop. For the playhead.
    pub span: Option<(f32, f32)>,
    pub sample_rate: u32,
    /// Interleaved stereo samples.
    pub samples: Vec<f32>,
    /// Only the start of a song, published so it can play while the rest is
    /// still stretching. Never exported.
    pub partial: bool,
    /// `key_hash(key)`, so the audio thread can check it's the wanted clip.
    pub key_hash: u64,
    pub pitch: Pitch,
    /// Plays once at its own speed; exported without tempo or loop data.
    pub one_shot: bool,
}

/// A non-zero hash of a render key (0 means "any clip" to the audio thread).
pub fn key_hash(key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    h.finish() | 1
}

impl LoopAsset {
    pub fn frames(&self) -> usize {
        self.samples.len() / 2
    }

    /// The built-in test loop, compiled into the plugin binary.
    pub fn test_loop() -> Self {
        let bytes = include_bytes!("../assets/test_loop_120bpm.wav");
        let (samples, sample_rate) = decode_wav(hound::WavReader::new(Cursor::new(&bytes[..])).unwrap())
            .expect("embedded test loop is valid");
        Self::new(crate::library::BUILTIN_KEY, "Test Loop", 120.0, sample_rate, samples)
    }

    /// Decodes an audio file (any supported format) from disk.
    pub fn from_file(path: &Path, key: &str, name: &str, bpm: f32) -> Result<Self, String> {
        let (samples, sample_rate) = crate::audio_file::decode(path)?;
        Ok(Self::new(key, name, bpm, sample_rate, samples))
    }

    pub fn new(key: &str, name: &str, bpm: f32, sample_rate: u32, samples: impl Into<Arc<Vec<f32>>>) -> Self {
        let samples = samples.into();
        let secs = (samples.len() / 2) as f32 / sample_rate as f32;
        let is_loop = crate::bpm::is_loop(secs, bpm);
        let beats = secs * bpm / 60.0;
        Self {
            key: key.to_string(),
            name: name.to_string(),
            bpm,
            // Loops are whole beats; round off small trimming errors.
            beats: if is_loop { beats.round().max(1.0) } else { beats },
            is_loop,
            sample_rate,
            samples,
            pitch: Pitch::NONE,
            one_shot: false,
        }
    }

    /// Marks this as a one-shot: never stretched to a tempo or looped, and
    /// faded in and out over a few milliseconds so a cut never clicks.
    pub fn into_one_shot(mut self) -> Self {
        self.one_shot = true;
        self.is_loop = false;
        let (fade_in, fade_out) = (self.sample_rate as usize / 200, self.sample_rate as usize / 50);
        let samples = Arc::make_mut(&mut self.samples);
        let frames = samples.len() / 2;
        for i in 0..fade_in.min(frames) {
            let g = i as f32 / fade_in as f32;
            samples[i * 2] *= g;
            samples[i * 2 + 1] *= g;
        }
        for i in 0..fade_out.min(frames) {
            let g = i as f32 / fade_out as f32;
            let f = frames - 1 - i;
            samples[f * 2] *= g;
            samples[f * 2 + 1] *= g;
        }
        self
    }

    /// Input frames per output frame to play at `target_bpm` (one-shots
    /// keep their own speed).
    fn ratio(&self, target_bpm: f32) -> f64 {
        if self.one_shot {
            1.0
        } else {
            self.bpm as f64 / target_bpm as f64
        }
    }

    /// Nothing to do to it at `target_bpm`: no shift, and already at that
    /// tempo (or played at its own speed).
    fn is_as_is(&self, target_bpm: f32) -> bool {
        self.pitch.is_none() && (self.one_shot || self.bpm == target_bpm)
    }

    /// When repitching: this at `target_bpm` by changing its speed, leaving
    /// only the semitones and cents to do. Quick even for a whole song.
    fn respeeded(&self, target_bpm: f32) -> Option<LoopAsset> {
        if !self.pitch.repitch {
            return None;
        }
        let samples = if self.one_shot || self.bpm == target_bpm {
            self.samples.clone()
        } else {
            let out_frames = (self.frames() as f64 * self.ratio(target_bpm)).round() as usize;
            Arc::new(crate::dsp::respeed_stereo(&self.samples, out_frames, self.is_loop))
        };
        Some(LoopAsset {
            key: self.key.clone(),
            name: self.name.clone(),
            bpm: target_bpm,
            samples,
            pitch: Pitch { repitch: false, ..self.pitch },
            ..*self
        })
    }

    /// Exactly `beats` beats long, and whether it repeats: for chops, whose
    /// length is known rather than worked out from the tempo.
    pub fn with_length(mut self, beats: f32, is_loop: bool) -> Self {
        self.beats = beats;
        self.is_loop = is_loop;
        self
    }

    /// The same audio (shared, not copied), transposed by `pitch`.
    pub fn with_pitch(mut self, pitch: Pitch) -> Self {
        self.pitch = pitch;
        self
    }
}

/// Decodes a WAV held in memory (read in one go, which is much faster than
/// hound's per-sample reader): the header via hound, then the sample bytes
/// converted in bulk with the same arithmetic as `decode_wav`. Falls back
/// to `decode_wav` for packings it doesn't handle.
pub fn decode_wav_bytes(bytes: &[u8]) -> Result<(Vec<f32>, u32), hound::Error> {
    let reader = hound::WavReader::new(Cursor::new(bytes))?;
    let spec = reader.spec();
    let count = reader.len() as usize;
    let start = reader.into_inner().position() as usize;
    // The data chunk's size is the 4 bytes just before its samples.
    let data_len = (start >= 4).then(|| u32::from_le_bytes(bytes[start - 4..start].try_into().unwrap()) as usize);
    let width = match data_len {
        Some(len) if count > 0 => len / count,
        _ => 0,
    };
    let data = &bytes[start.min(bytes.len())..(start + count * width).min(bytes.len())];
    let raw: Vec<f32> = match (spec.sample_format, width, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 4, 32) => {
            data.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect()
        }
        (hound::SampleFormat::Int, w, bits @ (8 | 16 | 24 | 32)) if matches!((w, bits), (1, 8) | (2, 16) | (3, 24) | (4, 24) | (4, 32)) => {
            let scale = 1.0 / (1i64 << (bits - 1)) as f32;
            match (w, bits) {
                (1, _) => data.iter().map(|&x| ((x as i16 - 128) as i8) as i32 as f32 * scale).collect(),
                (2, _) => data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as i32 as f32 * scale).collect(),
                (3, _) => data
                    .chunks_exact(3)
                    .map(|b| {
                        let x = u32::from_le_bytes([b[0], b[1], b[2], 0]);
                        let v = if x & (1 << 23) == 0 { x as i32 } else { (x | 0xff00_0000) as i32 };
                        v as f32 * scale
                    })
                    .collect(),
                (4, 24) => data
                    .chunks_exact(4)
                    .map(|b| {
                        let x = u32::from_le_bytes(b.try_into().unwrap());
                        let v = if x & (1 << 23) == 0 { (x & 0x00ff_ffff) as i32 } else { (x | 0xff00_0000) as i32 };
                        v as f32 * scale
                    })
                    .collect(),
                _ => data.chunks_exact(4).map(|b| i32::from_le_bytes(b.try_into().unwrap()) as f32 * scale).collect(),
            }
        }
        _ => return decode_wav(hound::WavReader::new(Cursor::new(bytes))?),
    };
    if raw.len() != count {
        return decode_wav(hound::WavReader::new(Cursor::new(bytes))?); // truncated file: let hound decide
    }
    Ok((to_stereo(raw, spec.channels), spec.sample_rate))
}

/// Interleaved frames of `channels` channels to interleaved stereo (mono
/// duplicated, channels beyond two dropped).
fn to_stereo(raw: Vec<f32>, channels: u16) -> Vec<f32> {
    let ch = (channels as usize).max(1);
    if ch == 2 {
        return raw;
    }
    let mut samples = Vec::with_capacity(raw.len() / ch * 2);
    for f in raw.chunks_exact(ch) {
        samples.extend_from_slice(&[f[0], if ch > 1 { f[1] } else { f[0] }]);
    }
    samples
}

/// Decodes any PCM/float WAV to interleaved stereo f32 (mono is duplicated,
/// channels beyond two are dropped). Returns (samples, sample rate).
pub fn decode_wav<R: std::io::Read>(
    reader: hound::WavReader<R>,
) -> Result<(Vec<f32>, u32), hound::Error> {
    let spec = reader.spec();
    let raw: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.into_samples::<f32>().collect::<Result<_, _>>()?,
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1i64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .into_samples::<i32>()
                .map(|s| s.map(|s| s as f32 * scale))
                .collect::<Result<_, _>>()?
        }
    };
    Ok((to_stereo(raw, spec.channels), spec.sample_rate))
}

impl LoopAsset {

    /// Stretches to `target_bpm` without changing pitch (other than by
    /// `self.pitch`).
    ///
    /// Loops come out seamless: the loop is stretched with a short
    /// wrap-around pad on each side (its own end before it, its own start
    /// after it), and the pads are cut off. The stretcher's start-up and tail
    /// land in the pads, and the seam is processed like any other point.
    /// Songs are stretched once, start to end.
    pub fn stretch_to(&self, target_bpm: f32) -> RenderedLoop {
        let in_frames = self.frames();
        let ratio = self.ratio(target_bpm);
        let out_frames = (in_frames as f64 * ratio).round() as usize;
        if let Some(asset) = self.respeeded(target_bpm) {
            return RenderedLoop { pitch: self.pitch, ..asset.stretch_to(target_bpm) };
        }
        let mut stretch = self.pitch.stretcher(self.sample_rate);

        let samples = if self.is_as_is(target_bpm) {
            self.samples.to_vec() // played as it is
        } else if self.is_loop {
            // Half a second of context each side: several times the
            // stretcher's ~0.12 s window. A loop shorter than that wraps once.
            let pad = (self.sample_rate as usize / 2).min(in_frames);
            let mut padded = Vec::with_capacity((in_frames + 2 * pad) * 2);
            padded.extend_from_slice(&self.samples[(in_frames - pad) * 2..]);
            padded.extend_from_slice(&self.samples);
            padded.extend_from_slice(&self.samples[..pad * 2]);
            let pad_out = (pad as f64 * ratio).round() as usize;
            let mut out = vec![0.0f32; (out_frames + 2 * pad_out) * 2];
            stretch.exact(&padded, &mut out);
            out.copy_within(pad_out * 2..(pad_out + out_frames) * 2, 0);
            out.truncate(out_frames * 2);
            out
        } else {
            self.stretch_stream(out_frames, None, &|| false).expect("not cancelled")
        };
        self.rendered(target_bpm, samples, false)
    }

    /// `stretch_to` for songs, giving up (None) as soon as `cancelled()`
    /// says the result is no longer wanted.
    pub fn stretch_to_cancellable(&self, target_bpm: f32, cancelled: &dyn Fn() -> bool) -> Option<RenderedLoop> {
        if let Some(asset) = self.respeeded(target_bpm) {
            return Some(RenderedLoop { pitch: self.pitch, ..asset.stretch_to_cancellable(target_bpm, cancelled)? });
        }
        if self.is_loop || self.is_as_is(target_bpm) {
            return Some(self.stretch_to(target_bpm));
        }
        let out_frames = (self.frames() as f64 * self.ratio(target_bpm)).round() as usize;
        let samples = self.stretch_stream(out_frames, None, cancelled)?;
        Some(self.rendered(target_bpm, samples, false))
    }

    /// The first `in_frames` of a song stretched to `target_bpm`, to start
    /// playing while the whole song stretches. Stretches a little more than
    /// asked and keeps the start, so it matches the full render (the
    /// stretcher only looks a short way ahead).
    pub fn stretch_start(&self, target_bpm: f32, in_frames: usize) -> RenderedLoop {
        if let Some(asset) = self.respeeded(target_bpm) {
            let in_frames = (in_frames as f64 * self.ratio(target_bpm)) as usize;
            return RenderedLoop { pitch: self.pitch, ..asset.stretch_start(target_bpm, in_frames) };
        }
        if self.is_as_is(target_bpm) {
            let keep = in_frames.min(self.frames());
            return self.rendered(target_bpm, self.samples[..keep * 2].to_vec(), true);
        }
        let ratio = self.ratio(target_bpm);
        let out_frames = (self.frames() as f64 * ratio).round() as usize;
        let keep = ((in_frames as f64 * ratio).round() as usize).min(out_frames);
        let samples = self.stretch_stream(out_frames, Some(keep), &|| false).expect("not cancelled");
        self.rendered(target_bpm, samples, true)
    }

    /// What `Stretch::exact` does (prime with the first input, process it
    /// all, undo the output latency, flush the tail), but processing in
    /// fixed-size pieces whose input positions depend only on the rate.
    /// So the first pieces are the same whatever happens later: `keep`
    /// stops early and returns just the first `keep` frames, bit-identical
    /// to the start of the full render, and `cancelled` is checked between
    /// pieces.
    fn stretch_stream(&self, out_frames: usize, keep: Option<usize>, cancelled: &dyn Fn() -> bool) -> Option<Vec<f32>> {
        const PIECE: usize = 16_384;
        let in_frames = self.frames();
        let mut st = self.pitch.stretcher(self.sample_rate);
        let (lat_in, lat_out) = (st.input_latency(), st.output_latency());
        if out_frames < lat_out * 2 || in_frames <= lat_in {
            // Too short to split up (never a song): one go.
            let mut out = vec![0.0f32; out_frames * 2];
            st.exact(&self.samples[..], &mut out);
            out.truncate(keep.unwrap_or(out_frames) * 2);
            return Some(out);
        }
        let rate = in_frames as f64 / out_frames as f64;
        st.seek(&self.samples[..lat_in * 2], rate);

        // The input after the priming part, then silence, `in_frames` long.
        let real = in_frames - lat_in;
        let mut pad = Vec::new();

        // Output frames to produce before undoing the latency.
        let need = match keep {
            Some(k) => (lat_out + k).min(out_frames),
            None => out_frames,
        };
        let produced = (need.div_ceil(PIECE) * PIECE).min(out_frames);
        let mut out = vec![0.0f32; produced * 2];
        let (mut o, mut i) = (0, 0);
        while o < produced {
            if cancelled() {
                return None;
            }
            let o1 = (o + PIECE).min(out_frames);
            let i1 = ((o1 as f64 * rate).round() as usize).min(in_frames);
            if i1 <= real {
                st.process(&self.samples[(lat_in + i) * 2..(lat_in + i1) * 2], &mut out[o * 2..o1 * 2]);
            } else {
                pad.clear();
                pad.extend_from_slice(&self.samples[(lat_in + i.min(real)) * 2..]);
                pad.resize((i1 - i) * 2, 0.0);
                st.process(&pad, &mut out[o * 2..o1 * 2]);
            }
            (o, i) = (o1, i1);
        }

        // Fold the first output back onto itself, then shift by the latency.
        for k in 0..(out_frames - lat_out).min(lat_out) {
            for c in 0..2 {
                out[(k + lat_out) * 2 + c] -= out[(lat_out - 1 - k) * 2 + c];
            }
        }
        out.copy_within(lat_out * 2.., 0);
        match keep {
            Some(k) => {
                out.truncate(k * 2);
            }
            None => {
                // The last `lat_out` frames come from flushing.
                st.flush(&mut out[(out_frames - lat_out) * 2..]);
            }
        }
        Some(out)
    }

    fn rendered(&self, target_bpm: f32, samples: Vec<f32>, partial: bool) -> RenderedLoop {
        RenderedLoop {
            key: self.key.clone(),
            name: self.name.clone(),
            bpm: target_bpm,
            beats: self.beats,
            is_loop: self.is_loop,
            span: None,
            sample_rate: self.sample_rate,
            samples,
            partial,
            key_hash: key_hash(&self.key),
            pitch: self.pitch,
            one_shot: self.one_shot,
        }
    }
}

/// "71 BPM", "92.5 BPM": how a tempo is written in file names.
pub fn bpm_label(bpm: f32) -> String {
    let bpm = format!("{bpm:.2}");
    format!("{} BPM", bpm.trim_end_matches('0').trim_end_matches('.'))
}

impl RenderedLoop {
    pub fn frames(&self) -> usize {
        self.samples.len() / 2
    }

    pub fn duration_secs(&self) -> f32 {
        self.frames() as f32 / self.sample_rate as f32
    }

    /// File name like "Test Loop - 71 BPM.wav", "Test Loop - 92.5 BPM.wav"
    /// or, pitched, "Test Loop - 71 BPM +3st.wav". One-shots have no tempo:
    /// "Song - one shot 3.wav".
    pub fn file_name(&self) -> String {
        if self.one_shot {
            return format!("{}{}.wav", self.name, self.pitch.suffix());
        }
        format!("{} - {}{}.wav", self.name, bpm_label(self.bpm), self.pitch.suffix())
    }

    /// Frames `start..end` of this render as a clip of its own, named
    /// `name`: it plays once, and is faded over a few milliseconds at both
    /// ends so the cuts don't click.
    pub fn slice(&self, start: usize, end: usize, name: &str) -> RenderedLoop {
        let end = end.min(self.frames());
        let start = start.min(end);
        let mut samples = self.samples[start * 2..end * 2].to_vec();
        let frames = end - start;
        // Quick in, so a hit keeps its attack.
        let (fade_in, fade_out) = (self.sample_rate as usize / 1000, self.sample_rate as usize / 200);
        for (i, g) in (0..fade_in.min(frames)).map(|i| (i, i as f32 / fade_in as f32)) {
            samples[i * 2] *= g;
            samples[i * 2 + 1] *= g;
        }
        for (i, g) in (0..fade_out.min(frames)).map(|i| (frames - 1 - i, i as f32 / fade_out as f32)) {
            samples[i * 2] *= g;
            samples[i * 2 + 1] *= g;
        }
        let at = |f: usize| f as f32 / self.frames().max(1) as f32;
        let key = format!("{}/{start}-{end}", self.key);
        RenderedLoop {
            key_hash: key_hash(&key),
            key,
            name: name.to_string(),
            bpm: self.bpm,
            beats: self.beats * (at(end) - at(start)),
            is_loop: false,
            span: self.span.map(|(a, b)| (a + (b - a) * at(start), a + (b - a) * at(end))),
            sample_rate: self.sample_rate,
            samples,
            partial: false,
            pitch: self.pitch,
            one_shot: true,
        }
    }

    /// Writes a 24-bit stereo WAV into `dir` and returns its path. A file
    /// of the same name with other audio in it is left alone (see
    /// `write_unique`).
    pub fn write_wav(&self, dir: &Path) -> std::io::Result<PathBuf> {
        self.write_wav_as(dir, &self.file_name())
    }

    /// `write_wav` under a given file name.
    pub fn write_wav_as(&self, dir: &Path, file_name: &str) -> std::io::Result<PathBuf> {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: self.sample_rate,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        };
        // Samples packed to 24-bit in one buffer and written in one go
        // (same values hound's `write_sample` would write, ~10× faster).
        let max = ((1 << 23) - 1) as f32;
        let mut data = Vec::with_capacity(self.samples.len() * 3);
        for s in &self.samples {
            let v = (s.clamp(-1.0, 1.0) * max) as i32;
            data.extend_from_slice(&v.to_le_bytes()[..3]);
        }
        write_unique(dir, file_name, &wav_pcm(spec, &data, &self.tempo_chunks()))
    }

    /// The chunks that tell a DAW what this file is, as sample packs carry:
    /// `acid` (tempo, length in beats, 4/4; how Ableton, FL and others know
    /// the tempo of a dropped file) and, for loops, `smpl` with a loop over
    /// the whole file.
    pub fn tempo_chunks(&self) -> Vec<([u8; 4], Vec<u8>)> {
        if self.one_shot {
            return Vec::new(); // no tempo, so Live doesn't warp it
        }
        let mut acid = Vec::with_capacity(24);
        // Flags: root note set (0x02), stretch (0x04); one-shot (0x01) off.
        acid.extend_from_slice(&(0x02u32 | 0x04).to_le_bytes());
        acid.extend_from_slice(&60u16.to_le_bytes()); // root note C4
        acid.extend_from_slice(&0x8000u16.to_le_bytes()); // unknown, as written by ACID
        acid.extend_from_slice(&0f32.to_le_bytes()); // unknown
        acid.extend_from_slice(&(self.beats.round().max(1.0) as u32).to_le_bytes());
        acid.extend_from_slice(&4u16.to_le_bytes()); // meter denominator
        acid.extend_from_slice(&4u16.to_le_bytes()); // meter numerator
        acid.extend_from_slice(&self.bpm.to_le_bytes());
        let mut chunks = vec![(*b"acid", acid)];
        if self.is_loop {
            let mut smpl = Vec::with_capacity(60);
            for v in [
                0u32,                                     // manufacturer
                0,                                        // product
                (1e9 / self.sample_rate as f64) as u32,   // sample period (ns)
                60,                                       // MIDI unity note
                0,                                        // pitch fraction
                0,                                        // SMPTE format
                0,                                        // SMPTE offset
                1,                                        // loops
                0,                                        // sampler data
                0,                                        // loop: cue id
                0,                                        // forward
                0,                                        // start frame
                self.frames().saturating_sub(1) as u32,   // end frame (inclusive)
                0,                                        // fraction
                0,                                        // play count (forever)
            ] {
                smpl.extend_from_slice(&v.to_le_bytes());
            }
            chunks.push((*b"smpl", smpl));
        }
        chunks
    }
}

/// Writes `bytes` into `dir` as `file_name`, or as "name (2).ext", "(3)"...
/// if that name is taken by a file with other contents. Live sets point at
/// the files dragged into them, so an existing file is never changed; the
/// same contents again reuse the file that has them.
pub fn write_unique(dir: &Path, file_name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((stem, ext)) => (stem, format!(".{ext}")),
        None => (file_name, String::new()),
    };
    for n in 1u32.. {
        let path = if n == 1 { dir.join(file_name) } else { dir.join(format!("{stem} ({n}){ext}")) };
        // `create_new` fails if the file exists, so two plugin instances
        // exporting at once can't write over each other either.
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(bytes) {
                    let _ = std::fs::remove_file(&path); // half a file is no use
                    return Err(e);
                }
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let same_size = std::fs::metadata(&path).is_ok_and(|m| m.len() == bytes.len() as u64);
                if same_size && std::fs::read(&path).is_ok_and(|old| old == bytes) {
                    return Ok(path);
                }
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("there are more names than files")
}

/// Writes a plain integer PCM WAV, replacing what's there (the stem cache).
pub fn write_wav_pcm(path: &Path, spec: hound::WavSpec, data: &[u8], extra: &[([u8; 4], Vec<u8>)]) -> std::io::Result<()> {
    std::fs::write(path, wav_pcm(spec, data, extra))
}

/// A plain integer PCM WAV (`spec.bits_per_sample`, packed): RIFF header,
/// `fmt ` chunk, any `extra` chunks, then `data` (already little-endian
/// samples).
fn wav_pcm(spec: hound::WavSpec, data: &[u8], extra: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let ch = spec.channels as u32;
    let bytes = spec.bits_per_sample as u32 / 8;
    let block = ch * bytes;
    let extra_len: u32 = extra.iter().map(|(_, c)| 8 + c.len() as u32 + (c.len() as u32 & 1)).sum();
    let mut f = Vec::with_capacity(44 + extra_len as usize + data.len());
    f.extend_from_slice(b"RIFF");
    f.extend_from_slice(&(36 + extra_len + data.len() as u32).to_le_bytes());
    f.extend_from_slice(b"WAVEfmt ");
    f.extend_from_slice(&16u32.to_le_bytes());
    f.extend_from_slice(&1u16.to_le_bytes()); // PCM
    f.extend_from_slice(&(ch as u16).to_le_bytes());
    f.extend_from_slice(&spec.sample_rate.to_le_bytes());
    f.extend_from_slice(&(spec.sample_rate * block).to_le_bytes());
    f.extend_from_slice(&(block as u16).to_le_bytes());
    f.extend_from_slice(&spec.bits_per_sample.to_le_bytes());
    for (id, chunk) in extra {
        f.extend_from_slice(id);
        f.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        f.extend_from_slice(chunk);
        if chunk.len() % 2 == 1 {
            f.push(0); // chunks are word-aligned
        }
    }
    f.extend_from_slice(b"data");
    f.extend_from_slice(&(data.len() as u32).to_le_bytes());
    f.extend_from_slice(data);
    f
}

/// Where exported WAVs go. Persistent (not a cache folder), because Ableton
/// keeps referencing the file after you drop it into a set.
pub fn export_dir() -> PathBuf {
    // Tests write somewhere temporary instead.
    if let Some(p) = std::env::var_os("TEMPO_SAMPLER_EXPORT_DIR") {
        return p.into();
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    // New exports only: files already in the old "Tempo Sampler" folder
    // stay there, because Ableton sets point at them.
    home.join("Music").join(crate::library::APP_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    #[test]
    fn test_loop_is_two_bars_at_120() {
        let a = LoopAsset::test_loop();
        assert_eq!(a.bpm, 120.0);
        assert_eq!(a.beats, 8.0);
        assert_eq!(a.frames(), 4 * 48_000);
    }

    #[test]
    fn stretched_length_matches_target_tempo() {
        let a = LoopAsset::test_loop();
        for bpm in [71.0, 90.0, 120.0, 140.0, 174.0] {
            let r = a.stretch_to(bpm);
            let expected_secs = a.beats * 60.0 / bpm;
            assert!(
                (r.duration_secs() - expected_secs).abs() < 1.0 / 48_000.0,
                "{bpm} BPM: got {}s, want {expected_secs}s",
                r.duration_secs()
            );
        }
    }

    #[test]
    fn stretch_keeps_pitch() {
        // 4 beats of a 440 Hz sine at 120 BPM, slowed to 80 BPM.
        let sr = 48_000;
        let samples: Vec<f32> = (0..2 * sr)
            .flat_map(|i| {
                let s = (TAU * 440.0 * i as f32 / sr as f32).sin() * 0.5;
                [s, s]
            })
            .collect();
        let a = LoopAsset::new("sine", "sine", 120.0, sr as u32, samples);
        assert!(a.is_loop);
        let r = a.stretch_to(80.0);
        assert_eq!(r.frames(), 3 * sr);

        // Count rising zero crossings on the left channel over the middle second.
        let left: Vec<f32> = r.samples.iter().step_by(2).copied().collect();
        let mid = &left[sr..2 * sr];
        let crossings = mid.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        assert!((crossings as f32 - 440.0).abs() < 5.0, "measured {crossings} Hz, want 440");
    }

    #[test]
    fn one_shots_keep_their_speed() {
        let sr = 48_000;
        let tone: Vec<f32> = (0..sr * 2).flat_map(|i| {
            let s = (TAU * 440.0 * i as f32 / sr as f32).sin() * 0.5;
            [s, s]
        }).collect();
        let shot = LoopAsset::new("k", "shot", 97.0, sr as u32, tone.clone()).into_one_shot();
        assert!(!shot.is_loop);
        // Untouched at any tempo, apart from the edge fades.
        let r = shot.stretch_to(140.0);
        assert!(r.one_shot);
        assert_eq!(r.frames(), 2 * sr);
        assert_eq!(r.samples[2000..4 * sr - 8000], tone[2000..4 * sr - 8000]);
        assert_eq!(r.samples[0], 0.0, "faded in");
        assert!(r.samples[r.samples.len() - 1].abs() < 1e-3, "faded out");
        // Pitched: same length.
        let up = LoopAsset::new("k", "shot", 97.0, sr as u32, tone).into_one_shot().with_pitch(Pitch { semitones: 12, cents: 0, repitch: false });
        assert_eq!(up.stretch_to(140.0).frames(), 2 * sr);
    }

    #[test]
    fn transpose_changes_pitch_not_length() {
        // A 440 Hz sine, as a loop and as a song, shifted while stretched.
        let sr = 48_000;
        let sine = |secs: usize| -> Vec<f32> {
            (0..secs * sr)
                .flat_map(|i| {
                    let s = (TAU * 440.0 * i as f32 / sr as f32).sin() * 0.5;
                    [s, s]
                })
                .collect()
        };
        let hz = |r: &RenderedLoop| {
            let left: Vec<f32> = r.samples.iter().step_by(2).copied().collect();
            let mid = &left[sr..2 * sr];
            mid.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count() as f32
        };
        for (secs, bpm) in [(2, 120.0), (5, 120.0)] {
            let a = LoopAsset::new("sine", "sine", bpm, sr as u32, sine(secs));
            for (pitch, want) in [
                (Pitch { semitones: 12, cents: 0, repitch: false }, 880.0),
                (Pitch { semitones: -12, cents: 0, repitch: false }, 220.0),
                (Pitch { semitones: 3, cents: 0, repitch: false }, 440.0 * 2f32.powf(3.0 / 12.0)),
                (Pitch { semitones: 0, cents: 50, repitch: false }, 440.0 * 2f32.powf(0.5 / 12.0)),
            ] {
                let a = LoopAsset::new("sine", "sine", bpm, sr as u32, a.samples.clone()).with_pitch(pitch);
                let r = a.stretch_to(80.0);
                assert_eq!(r.frames(), (secs * sr) * 3 / 2, "length follows tempo only");
                assert!((hz(&r) - want).abs() < want * 0.015, "{pitch:?} ({secs}s): {} Hz, want {want}", hz(&r));
                assert_eq!(r.pitch, pitch);
            }
        }
    }

    #[test]
    fn songs_stretch_start_to_end() {
        // 2.5 bars isn't a loop: stretched once, length scales with tempo.
        let base = LoopAsset::test_loop();
        let five_secs: Vec<f32> = base.samples.iter().chain(base.samples.iter()).take(5 * 48_000 * 2).copied().collect();
        let a = LoopAsset::new("chop", "chop", 120.0, 48_000, five_secs);
        assert!(!a.is_loop);
        assert_eq!(a.beats, 10.0);
        let r = a.stretch_to(100.0);
        assert!(!r.is_loop);
        assert_eq!(r.frames(), 6 * 48_000);
    }

    #[test]
    fn stretched_loop_is_not_silent() {
        let r = LoopAsset::test_loop().stretch_to(71.0);
        let rms = (r.samples.iter().map(|s| s * s).sum::<f32>() / r.samples.len() as f32).sqrt();
        assert!(rms > 0.01, "rms {rms}");
    }

    /// Writes stretched versions to target/stretch-preview/ so you can listen.
    /// Run with: cargo test --release -- --ignored write_previews
    #[test]
    #[ignore]
    fn write_previews() {
        let a = LoopAsset::test_loop();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/stretch-preview");
        for bpm in [71.0, 90.0, 140.0] {
            println!("{}", a.stretch_to(bpm).write_wav(&dir).unwrap().display());
        }
    }

    /// A song's quick start render is bit-identical to the start of its full
    /// render, so swapping one for the other mid-playback is seamless.
    #[test]
    fn start_render_matches_full_render() {
        let base = LoopAsset::test_loop();
        let long: Vec<f32> = (0..10).flat_map(|_| base.samples.iter().copied()).collect(); // 40 s
        let song = LoopAsset::new("k", "song", 97.0, base.sample_rate, long);
        assert!(!song.is_loop || song.frames() > 0);
        let full = song.stretch_to(120.0);
        let start = song.stretch_start(120.0, 10 * 48_000);
        assert!(start.partial && !full.partial);
        let n = start.samples.len();
        assert_eq!(n, ((10.0 * 48_000.0 * 97.0 / 120.0) as f64).round() as usize * 2);
        let first = start.samples.iter().zip(&full.samples[..n]).position(|(a, b)| a != b);
        assert_eq!(first, None, "start render differs from frame {:?} of {}", first.map(|i| i / 2), n / 2);

        // And the piecewise full render sounds like a one-go `exact` render.
        let mut one_go = vec![0.0f32; full.samples.len()];
        signalsmith_stretch::Stretch::preset_default(2, 48_000).exact(&song.samples[..], &mut one_go);
        let energy = |x: &[f32]| x.iter().map(|v| v * v).sum::<f32>();
        let (e1, e2) = (energy(&full.samples), energy(&one_go));
        assert!((e1 / e2 - 1.0).abs() < 0.02, "energy {e1} vs {e2}");
    }

    /// Exports read back as the same 24-bit values hound would have written.
    #[test]
    fn wav_export_reads_back() {
        let r = LoopAsset::test_loop().stretch_to(100.0);
        let dir = std::env::temp_dir().join(format!("tempo-sampler-wav-{}", std::process::id()));
        let path = r.write_wav(&dir).unwrap();
        let reader = hound::WavReader::open(&path).unwrap();
        assert_eq!(reader.spec().bits_per_sample, 24);
        assert_eq!(reader.spec().sample_rate, r.sample_rate);
        let max = ((1 << 23) - 1) as f32;
        let read: Vec<i32> = reader.into_samples::<i32>().map(|s| s.unwrap()).collect();
        assert_eq!(read.len(), r.samples.len());
        assert!(read.iter().zip(&r.samples).all(|(&v, s)| v == (s.clamp(-1.0, 1.0) * max) as i32));

        // And carries its tempo and loop for the DAW.
        let bytes = std::fs::read(&path).unwrap();
        let find = |id: &[u8]| bytes.windows(4).position(|w| w == id).map(|i| &bytes[i + 8..]);
        let acid = find(b"acid").expect("acid chunk");
        assert_eq!(u32::from_le_bytes(acid[12..16].try_into().unwrap()), 8, "beats");
        assert_eq!(f32::from_le_bytes(acid[20..24].try_into().unwrap()), 100.0, "tempo");
        let smpl = find(b"smpl").expect("smpl chunk");
        assert_eq!(u32::from_le_bytes(smpl[28..32].try_into().unwrap()), 1, "one loop");
        assert_eq!(u32::from_le_bytes(smpl[48..52].try_into().unwrap()) as usize, r.frames() - 1, "loop end");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live sets point at dragged files, so a different clip that happens to
    /// have the same name (the song at 2×, say, where "chop 3" is other
    /// audio) must never replace one. The same clip again reuses its file.
    #[test]
    fn exports_never_replace_a_different_clip() {
        let dir = std::env::temp_dir().join(format!("tempo-sampler-unique-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = LoopAsset::test_loop().stretch_to(100.0);
        let mut other = LoopAsset::test_loop().stretch_to(100.0);
        other.samples.iter_mut().for_each(|s| *s *= 0.5);
        let a = first.write_wav(&dir).unwrap();
        let original = std::fs::read(&a).unwrap();
        let b = other.write_wav(&dir).unwrap();
        assert!(std::fs::read(&a).unwrap() == original, "the first file is untouched");
        assert_eq!(b.file_name().unwrap(), "Test Loop - 100 BPM (2).wav");
        assert_eq!(first.write_wav(&dir).unwrap(), a, "same clip, same file");
        assert_eq!(other.write_wav(&dir).unwrap(), b);
        // Stretching the same thing again gives the same bytes.
        assert_eq!(LoopAsset::test_loop().stretch_to(100.0).write_wav(&dir).unwrap(), a);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The in-memory WAV decoder gives exactly what hound's reader gives.
    #[test]
    fn fast_wav_decode_matches_hound() {
        let a = LoopAsset::test_loop();
        let cases = [
            (1u16, 16u16, hound::SampleFormat::Int),
            (2, 16, hound::SampleFormat::Int),
            (2, 24, hound::SampleFormat::Int),
            (2, 32, hound::SampleFormat::Int),
            (2, 32, hound::SampleFormat::Float),
            (2, 8, hound::SampleFormat::Int),
        ];
        for (channels, bits, format) in cases {
            let spec = hound::WavSpec { channels, sample_rate: 44_100, bits_per_sample: bits, sample_format: format };
            let mut bytes = Cursor::new(Vec::new());
            let mut w = hound::WavWriter::new(&mut bytes, spec).unwrap();
            let max = ((1i64 << (bits - 1)) - 1) as f32;
            for f in a.samples.chunks(2).take(20_000) {
                for c in 0..channels as usize {
                    match format {
                        hound::SampleFormat::Float => w.write_sample(f[c]).unwrap(),
                        hound::SampleFormat::Int => w.write_sample((f[c] * max) as i32).unwrap(),
                    }
                }
            }
            w.finalize().unwrap();
            let bytes = bytes.into_inner();
            let slow = decode_wav(hound::WavReader::new(Cursor::new(&bytes[..])).unwrap()).unwrap();
            let fast = decode_wav_bytes(&bytes).unwrap();
            assert_eq!(fast.1, slow.1);
            assert!(fast.0 == slow.0, "{channels} ch {bits}-bit {format:?} differs");
        }
    }

    #[test]
    fn file_names() {
        let mk = |bpm| RenderedLoop {
            key: "k".into(),
            name: "Test Loop".into(),
            bpm,
            beats: 8.0,
            is_loop: true,
            span: None,
            sample_rate: 48_000,
            samples: vec![],
            partial: false,
            key_hash: 0,
            pitch: Pitch::NONE,
            one_shot: false,
        };
        assert_eq!(mk(71.0).file_name(), "Test Loop - 71 BPM.wav");
        assert_eq!(mk(92.5).file_name(), "Test Loop - 92.5 BPM.wav");
        let pitched = |semitones, cents| RenderedLoop { pitch: Pitch { semitones, cents, repitch: false }, ..mk(120.0) };
        let repitched = RenderedLoop { pitch: Pitch { semitones: 1, cents: 0, repitch: true }, ..mk(120.0) };
        assert_eq!(repitched.file_name(), "Test Loop - 120 BPM repitched +1st.wav");
        assert_eq!(pitched(3, 0).file_name(), "Test Loop - 120 BPM +3st.wav");
        assert_eq!(pitched(-12, 25).file_name(), "Test Loop - 120 BPM -12st +25ct.wav");
        assert_eq!(pitched(0, -50).file_name(), "Test Loop - 120 BPM -50ct.wav");
        let shot = |semitones| RenderedLoop {
            name: "Song - one shot 3".into(),
            one_shot: true,
            pitch: Pitch { semitones, ..Pitch::NONE },
            ..mk(120.0)
        };
        assert_eq!(shot(0).file_name(), "Song - one shot 3.wav");
        assert_eq!(shot(-5).file_name(), "Song - one shot 3 -5st.wav");
        assert!(shot(0).tempo_chunks().is_empty());
    }

    /// The amplitude of `hz` in a tenth of a second from the middle of `r`
    /// (short, because a pitch shifter's phase wanders over longer ones).
    fn level_at(r: &RenderedLoop, hz: f32) -> f32 {
        let (from, n) = (r.frames() / 2, r.sample_rate as usize / 10);
        let w = std::f32::consts::TAU * hz / r.sample_rate as f32;
        let (mut re, mut im) = (0.0f32, 0.0f32);
        for i in 0..n {
            // Hann, so nearby tones don't leak in.
            let hann = 1.0 - (std::f32::consts::TAU * i as f32 / n as f32).cos();
            let v = r.samples[(from + i) * 2] * hann;
            re += v * (w * i as f32).cos();
            im += v * (w * i as f32).sin();
        }
        2.0 * re.hypot(im) / n as f32
    }

    /// Repitching matches the tempo exactly and moves the pitch with it;
    /// semitones on top move only the pitch.
    #[test]
    fn repitch_changes_speed_and_pitch_together() {
        // Two bars at 120 BPM of a 440 Hz tone (1760 cycles: it loops).
        let tone: Vec<f32> = (0..4 * 48_000)
            .flat_map(|i| {
                let v = 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin();
                [v, v]
            })
            .collect();
        let at = |bpm: f32, semitones: i32, repitch: bool| {
            LoopAsset::new("k", "tone", 120.0, 48_000, tone.clone())
                .with_pitch(Pitch { semitones, cents: 0, repitch })
                .stretch_to(bpm)
        };
        let slow = at(90.0, 0, true);
        assert_eq!(slow.frames(), at(90.0, 0, false).frames(), "same length as stretching");
        assert!(slow.is_loop && slow.beats == 8.0 && slow.bpm == 90.0 && slow.pitch.repitch);
        assert!((level_at(&slow, 330.0) - 0.5).abs() < 0.01, "440 Hz slowed to 330");
        assert!(level_at(&slow, 440.0) < 0.01);
        assert!((repitch_semitones(120.0, 90.0) + 4.98).abs() < 0.01);
        // Up an octave on top: 660 Hz, same length.
        let up = at(90.0, 12, true);
        assert_eq!(up.frames(), slow.frames());
        assert!((level_at(&up, 660.0) - 0.5).abs() < 0.05, "{}", level_at(&up, 660.0));
        assert!(level_at(&up, 330.0) < 0.02);
        // At its own tempo it isn't touched at all.
        assert_eq!(at(120.0, 0, true).samples, tone);
    }

    #[test]
    fn repitched_songs_start_the_same_as_the_full_render() {
        let looped = LoopAsset::test_loop();
        let mut samples = Vec::new();
        while samples.len() < 2 * 48_000 * 30 {
            samples.extend_from_slice(&looped.samples);
        }
        samples.truncate(2 * 48_000 * 30 + 246);
        for semitones in [0, 2] {
            let song = LoopAsset::new("song", "song", 118.7, 48_000, samples.clone())
                .with_pitch(Pitch { semitones, cents: 0, repitch: true });
            assert!(!song.is_loop);
            let full = song.stretch_to_cancellable(90.0, &|| false).unwrap();
            let start = song.stretch_start(90.0, 48_000 * 10);
            assert!(start.partial && start.pitch == song.pitch && full.pitch == song.pitch);
            assert!((start.duration_secs() - 10.0 * 118.7 / 90.0).abs() < 0.01);
            assert!(start.samples[..] == full.samples[..start.samples.len()], "{semitones} st");
        }
    }

    /// Slices played one after the other are the chop again, apart from the
    /// few milliseconds of fades at the cuts.
    #[test]
    fn slices_add_up_to_the_chop() {
        let mut chop = LoopAsset::test_loop().stretch_to(100.0);
        chop.span = Some((0.5, 0.6));
        let n = chop.frames();
        let parts = [chop.slice(0, n / 4, "a"), chop.slice(n / 4, n, "b")];
        assert_eq!(parts[0].frames() + parts[1].frames(), n);
        assert_eq!(parts[0].beats, 2.0);
        assert!((parts[1].span.unwrap().0 - 0.525).abs() < 1e-5);
        assert!(parts.iter().all(|p| p.one_shot && p.tempo_chunks().is_empty()));
        let middle = parts[1].frames() / 2;
        assert_eq!(parts[1].samples[middle * 2], chop.samples[(n / 4 + middle) * 2]);
        assert_eq!((parts[1].samples[0], *parts[1].samples.last().unwrap()), (0.0, 0.0));
        assert_ne!(parts[0].key_hash, parts[1].key_hash);
        assert_eq!(parts[0].file_name(), "a.wav");
    }
}
