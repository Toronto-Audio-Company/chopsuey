//! The song's waveform: see all of it, zoom in, and pick any stretch of it
//! as a chop.
//!
//! From top to bottom: a ruler with bar numbers and a brace over the
//! selected chop, the waveform, and a thin strip marking where the chops
//! shown as tiles are.
//!
//!   press            plays the bars there (as long as the chosen length)
//!   press and drag   picks from there to the pointer, on the beat
//!   drag an edge     moves that end of the chop
//!   drag the brace   moves the whole chop
//!   press inside     plays the chop; dragging it takes the WAV out
//!   Option           while dragging: anywhere, not just on beats
//!   scroll           zooms (up and down) and moves (sideways)
//!   double-click     zooms in on the chop, or back out

use std::sync::atomic::Ordering;
use std::sync::Arc;

use nih_plug_vizia::vizia::prelude::*;
use nih_plug_vizia::vizia::vg;

use crate::editor::{draw_peaks, ink, AppData, AppEvent, GREY, INK, PLAYHEAD};
use crate::safety::LockExt;
use crate::{Shared, SongView, ALL_STEMS, PEAK_FRAMES};

const RULER: f32 = 20.0;
const STRIP: f32 = 8.0;
/// How near an edge of the selection the pointer has to be to grab it.
const GRAB: f32 = 5.0;
/// Bar numbers are at least this far apart.
const LABEL_GAP: f32 = 32.0;

/// A kept chop's frames, as they were when it was grabbed.
type Kept = Option<(usize, usize)>;

/// What the held mouse button is doing.
enum Drag {
    /// Pressed on the song: picks a range once the pointer moves.
    Press { x: f32, anchor: usize },
    /// Picking from `anchor` to the pointer (also: moving one edge, with the
    /// other as the anchor).
    Range { anchor: usize, kept: Kept },
    /// Moving the chop `from`, grabbed at frame `at`.
    Move { from: (usize, usize), at: f64, kept: Kept },
    /// Pressed on the selection: drags its WAV out once the pointer moves.
    Out { x: f32, y: f32 },
    /// Just playing until the button is let go.
    Hold,
}

#[derive(Clone, Copy, PartialEq)]
enum Zone {
    /// An edge of the selection; the other one is at this frame.
    Edge(usize),
    Brace,
    Inside,
    Song,
}

pub(crate) struct SongWave {
    shared: Arc<Shared>,
    drag: Option<Drag>,
}

/// Everything the drawing depends on, compared every frame.
#[derive(Clone, PartialEq)]
struct Drawn {
    playhead: i64,
    playing: (bool, u64),
    selected: Option<(usize, usize)>,
    range: (f64, f64),
    versions: (u64, u64),
    mask: u8,
    length: usize,
}

impl Data for Drawn {
    fn same(&self, other: &Self) -> bool {
        self == other
    }
}

impl SongWave {
    pub(crate) fn new(cx: &mut Context, shared: Arc<Shared>) -> Handle<'_, Self> {
        Self { shared, drag: None }.build(cx, |_| {}).bind(
            AppData::shared.map(|s| {
                let (selected, mask) = {
                    let sel = s.selection.locked();
                    (sel.chop.as_ref().map(|c| (c.chop.start, c.chop.end)), sel.stem_mask)
                };
                Drawn {
                    playhead: (s.playhead.load(Ordering::Relaxed) as f64 * 1e6) as i64,
                    playing: (s.preview.load(Ordering::Relaxed), s.pads_down.load(Ordering::Relaxed)),
                    selected,
                    range: s.view().map_or((0.0, 0.0), |v| s.visible(&v)),
                    versions: (
                        s.song_view_version.load(Ordering::Relaxed) as u64,
                        s.pads_version.load(Ordering::Relaxed),
                    ),
                    mask,
                    length: s.chop_length.load(Ordering::Relaxed),
                }
            }),
            |mut h, _| h.needs_redraw(),
        )
    }

    fn selected(&self) -> Option<(usize, usize)> {
        self.shared.selection.locked().chop.as_ref().map(|c| (c.chop.start, c.chop.end))
    }

    /// The frame under window x.
    fn frame_at(&self, view: &SongView, b: BoundingBox, x: f32) -> f64 {
        let (from, to) = self.shared.visible(view);
        from + (to - from) * ((x - b.x) / b.w.max(1.0)) as f64
    }

    fn zone(&self, view: &SongView, b: BoundingBox, scale: f32, x: f32, y: f32) -> Zone {
        let Some((start, end)) = self.selected() else { return Zone::Song };
        let at = |frame: usize| x_of(self.shared.visible(view), b, frame as f64);
        let (x0, x1) = (at(start), at(end));
        // Small on screen: leave the middle third for grabbing it whole.
        let grab = (GRAB * scale).min(((x1 - x0) / 3.0).max(2.0 * scale));
        if (x - x1).abs() <= grab {
            Zone::Edge(start)
        } else if (x - x0).abs() <= grab {
            Zone::Edge(end)
        } else if x > x0 && x < x1 {
            if y < b.y + RULER * scale { Zone::Brace } else { Zone::Inside }
        } else {
            Zone::Song
        }
    }

    fn press(&mut self, cx: &mut EventContext, view: &SongView) {
        let b = cx.bounds();
        let (x, y) = (cx.mouse().cursorx, cx.mouse().cursory);
        let frame = self.frame_at(view, b, x).clamp(0.0, view.frames as f64);
        let kept = self.selected().filter(|_| self.shared.is_kept());
        self.drag = Some(match self.zone(view, b, cx.scale_factor(), x, y) {
            Zone::Edge(other) => {
                cx.emit(AppEvent::Audition);
                Drag::Range { anchor: other, kept }
            }
            Zone::Brace => {
                cx.emit(AppEvent::Audition);
                Drag::Move { from: self.selected().unwrap_or_default(), at: frame, kept }
            }
            Zone::Inside => {
                cx.emit(AppEvent::Audition);
                Drag::Out { x, y }
            }
            Zone::Song => {
                cx.emit(AppEvent::PressSong(frame as usize));
                let free = cx.modifiers().contains(Modifiers::ALT);
                let anchor = if free { frame as usize } else { view.snap(frame as usize) };
                Drag::Press { x, anchor }
            }
        });
        cx.capture();
    }

    fn moved(&mut self, cx: &mut EventContext, view: &SongView, x: f32, y: f32) {
        let b = cx.bounds();
        let scale = cx.scale_factor();
        let free = cx.modifiers().contains(Modifiers::ALT);
        let frame = self.frame_at(view, b, x).clamp(0.0, view.frames as f64);
        let picked = match &self.drag {
            None => {
                let inside = (b.x..b.x + b.w).contains(&x) && (b.y..b.y + b.h).contains(&y);
                cx.emit(WindowEvent::SetCursor(match inside.then(|| self.zone(view, b, scale, x, y)) {
                    Some(Zone::Edge(_)) => CursorIcon::EwResize,
                    Some(Zone::Brace) => CursorIcon::Grab,
                    Some(Zone::Inside) => CursorIcon::Hand,
                    _ => CursorIcon::Default,
                }));
                return;
            }
            Some(Drag::Press { x: from, anchor }) => {
                if (x - from).abs() <= 4.0 * scale {
                    return;
                }
                let anchor = *anchor;
                self.drag = Some(Drag::Range { anchor, kept: None });
                view.range(anchor, frame as usize, free)
            }
            Some(Drag::Range { anchor, .. }) => view.range(*anchor, frame as usize, free),
            Some(Drag::Move { from, at, .. }) => {
                let start = (from.0 as f64 + frame - at).max(0.0) as usize;
                view.moved(*from, start, free)
            }
            Some(Drag::Out { x: ox, y: oy }) => {
                if (x - ox).hypot(y - oy) > 4.0 {
                    self.drag = None;
                    cx.release();
                    cx.emit(AppEvent::StartDrag);
                }
                return;
            }
            Some(Drag::Hold) => return,
        };
        if self.selected() != Some(picked) {
            cx.emit(AppEvent::Pick(picked.0, picked.1));
        }
    }

    fn release(&mut self, cx: &mut EventContext) {
        let Some(drag) = self.drag.take() else { return };
        cx.release();
        cx.emit(AppEvent::StopPreview);
        if let Drag::Range { kept, .. } | Drag::Move { kept, .. } = drag {
            cx.emit(AppEvent::Picked(kept));
        }
    }

    fn scroll(&self, cx: &EventContext, view: &SongView, dx: f32, dy: f32) {
        let b = cx.bounds();
        let (from, to) = self.shared.visible(view);
        let width = to - from;
        if dy.abs() >= dx.abs() {
            // Zoom around the pointer.
            let at = self.frame_at(view, b, cx.mouse().cursorx);
            let wider = 1.15f64.powf(-dy as f64).clamp(0.2, 5.0);
            let least = view.sample_rate as f64 * 0.5;
            let wider = wider.max(least / width).min(view.frames as f64 / width);
            self.shared.show_range(view, at - (at - from) * wider, at + (to - at) * wider);
        } else {
            let by = -dx as f64 * width * 0.05;
            self.shared.show_range(view, from + by, to + by);
        }
    }

    /// In on the selection with some room around it, or out if it's there
    /// already (or there is none).
    fn toggle_zoom(&self, view: &SongView) {
        let zoomed = self.shared.visible(view) != (0.0, view.frames as f64);
        match self.selected() {
            Some((start, end)) if !zoomed => {
                let room = (end - start) as f64 * 0.5;
                self.shared.show_range(view, start as f64 - room, end as f64 + room);
            }
            _ => self.shared.show_range(view, 0.0, view.frames as f64),
        }
    }
}

/// Window x of `frame` with frames `range` shown across `b`.
fn x_of(range: (f64, f64), b: BoundingBox, frame: f64) -> f32 {
    b.x + b.w * ((frame - range.0) / (range.1 - range.0).max(1.0)) as f32
}

impl View for SongWave {
    fn element(&self) -> Option<&'static str> {
        Some("song-wave")
    }

    fn event(&mut self, cx: &mut EventContext, event: &mut Event) {
        crate::safety::guard("ui event", || {
            event.map(|window_event, meta| {
                if let WindowEvent::MouseUp(MouseButton::Left) = window_event {
                    self.release(cx);
                    return;
                }
                let Some(view) = self.shared.view() else { return };
                match window_event {
                    WindowEvent::MouseDown(MouseButton::Left) => {
                        self.press(cx, &view);
                        meta.consume();
                    }
                    WindowEvent::MouseDoubleClick(MouseButton::Left) => {
                        self.toggle_zoom(&view);
                        // Everything moved under the pointer: don't pick.
                        self.drag = Some(Drag::Hold);
                        meta.consume();
                    }
                    WindowEvent::MouseMove(x, y) => self.moved(cx, &view, *x, *y),
                    WindowEvent::MouseLeave if self.drag.is_none() => {
                        cx.emit(WindowEvent::SetCursor(CursorIcon::Default));
                    }
                    WindowEvent::MouseScroll(x, y) => {
                        self.scroll(cx, &view, *x, *y);
                        meta.consume();
                    }
                    _ => {}
                }
            });
        });
    }

    fn draw(&self, cx: &mut DrawContext, canvas: &mut Canvas) {
        let b = cx.bounds();
        let Some(view) = self.shared.view() else { return };
        if b.w <= 1.0 || b.h <= 1.0 || view.frames == 0 {
            return;
        }
        let s = cx.scale_factor();
        let range = self.shared.visible(&view);
        let x = |frame: usize| x_of(range, b, frame as f64);
        let shown = |x0: f32, x1: f32| x1 > b.x && x0 < b.x + b.w;
        let rect = |x0: f32, y: f32, x1: f32, h: f32| {
            let (x0, x1) = (x0.max(b.x), x1.min(b.x + b.w));
            let mut path = vg::Path::new();
            path.rect(x0, y, (x1 - x0).max(0.0), h);
            path
        };
        let frame = {
            let mut path = vg::Path::new();
            path.rounded_rect(b.x, b.y, b.w, b.h, 8.0 * s);
            path
        };
        canvas.fill_path(&frame, &vg::Paint::color(vg::Color::rgb(0xf6, 0xf6, 0xf6)));
        let wave = BoundingBox { x: b.x, y: b.y + RULER * s, w: b.w, h: b.h - (RULER + STRIP) * s };

        // Bars, and beats once there's room for them.
        let width = range.1 - range.0;
        let beat_px = b.w as f64 * 60.0 / view.bpm as f64 * view.sample_rate as f64 / width;
        if beat_px > 10.0 * s as f64 {
            for &beat in view.beats.iter().filter(|&&f| f as f64 > range.0 && (f as f64) < range.1) {
                canvas.fill_path(&rect(x(beat), wave.y, x(beat) + s, wave.h), &vg::Paint::color(ink(0x0a)));
            }
        }
        // Numbers every 1, 2, 4... bars, so they don't run into each other.
        let every = (0..12).map(|n| 1usize << n).find(|&n| beat_px * 4.0 * n as f64 >= (LABEL_GAP * s) as f64).unwrap_or(4096);
        let mut label_from = b.x; // a short bar (see `bar_fixes`) has no room
        for (i, &bar) in view.bar_starts.iter().enumerate() {
            let at = x(bar);
            if !shown(at, at + LABEL_GAP * s) {
                continue;
            }
            let labelled = i % every == 0;
            if labelled || beat_px * 4.0 > 6.0 * s as f64 {
                canvas.fill_path(&rect(at, wave.y, at + s, wave.h), &vg::Paint::color(ink(0x14)));
            }
            if labelled && at >= label_from && at + 28.0 * s < b.x + b.w {
                label_from = at + LABEL_GAP * 0.75 * s;
                digits(canvas, at + 4.0 * s, b.y + 13.0 * s, 10.0 * s, &(i + 1).to_string());
            }
        }
        // Where the user said a bar starts.
        for &fix in &view.bar_fixes {
            let at = x(view.snap(fix));
            if shown(at, at) {
                let mut mark = vg::Path::new();
                mark.move_to(at - 4.0 * s, b.y);
                mark.line_to(at + 4.0 * s, b.y);
                mark.line_to(at, b.y + 6.0 * s);
                mark.close();
                canvas.fill_path(&mark, &vg::Paint::color(PLAYHEAD));
            }
        }

        // The waveform of what's playing (the stems that are on).
        let (selected, mask) = {
            let sel = self.shared.selection.locked();
            (sel.chop.as_ref().map(|c| (c.chop.start, c.chop.end)), sel.stem_mask)
        };
        let mixed = if mask != ALL_STEMS { self.shared.mixed_peaks(mask) } else { None };
        let peaks: &[(f32, f32)] = mixed.as_ref().map_or(&view.peaks[..], |m| &m[..]);
        let entries = (range.0 / PEAK_FRAMES as f64, range.1 / PEAK_FRAMES as f64);
        let loudest = peaks.iter().fold(1e-4f32, |m, &(lo, hi)| m.max(-lo).max(hi));
        draw_peaks(canvas, wave, peaks, entries, loudest, if selected.is_some() { vg::Color::rgb(0xb4, 0xb4, 0xb4) } else { GREY });

        if let Some((start, end)) = selected.filter(|&(a, z)| shown(x(a), x(z))) {
            let (x0, x1) = (x(start), x(end));
            canvas.fill_path(&rect(x0, wave.y, x1, wave.h), &vg::Paint::color(ink(0x12)));
            // Again in ink, clipped to the selection.
            let (left, right) = (x0.max(b.x), x1.min(b.x + b.w));
            let at = |px: f32| (range.0 + width * ((px - b.x) / b.w) as f64) / PEAK_FRAMES as f64;
            draw_peaks(canvas, BoundingBox { x: left, w: right - left, ..wave }, peaks, (at(left), at(right)), loudest, INK);
            // Its slices.
            if let Some(set) = self.shared.pad_set() {
                // Only with room between them, or they'd hide the waveform.
                let fits = |n: usize| (x1 - x0) / n.max(1) as f32 >= 6.0 * s;
                if let Some(slices) = set.slices.as_ref().filter(|c| fits(c.starts.len())) {
                    for &cut in slices.starts.iter().skip(1) {
                        let at = x0 + (x1 - x0) * (cut as f32 / slices.frames.max(1) as f32);
                        if shown(at, at) {
                            canvas.fill_path(&rect(at, wave.y, at + s, wave.h), &vg::Paint::color(PLAYHEAD));
                        }
                    }
                }
            }
            // Brace and edges.
            canvas.fill_path(&rect(x0, wave.y - 4.0 * s, x1, 4.0 * s), &vg::Paint::color(INK));
            for edge in [x0, x1 - 2.0 * s] {
                canvas.fill_path(&rect(edge, wave.y, edge + 2.0 * s, wave.h), &vg::Paint::color(INK));
            }
        }

        // The tiles' chops, along the bottom.
        let down = self.shared.pads_down.load(Ordering::Relaxed);
        let sliced = self.shared.slice_tiles.load(Ordering::Relaxed) > 0;
        for (k, chop) in view.chops[view.group(self.shared.chop_length.load(Ordering::Relaxed))].iter().enumerate() {
            let (x0, x1) = (x(chop.start), x(chop.end));
            if shown(x0, x1) {
                let playing = !sliced && k < 64 && down >> k & 1 == 1;
                let colour = if playing { INK } else { vg::Color::rgb(0xc4, 0xc4, 0xc4) };
                let gap = if x1 - x0 > 4.0 * s { s } else { 0.0 };
                canvas.fill_path(&rect(x0, wave.y + wave.h + 2.0 * s, x1 - gap, 4.0 * s), &vg::Paint::color(colour));
            }
        }

        // Where it's playing.
        let p = self.shared.playhead.load(Ordering::Relaxed);
        if p >= 0.0 {
            let at = x((p as f64 * view.frames as f64) as usize);
            if shown(at, at) {
                canvas.fill_path(&rect(at - s, wave.y, at + s, wave.h), &vg::Paint::color(PLAYHEAD));
            }
        }
    }
}

/// Draws `text` (Inter, `size` px, grey) with its baseline at `y`, as one
/// path: a canvas view has no labels of its own.
fn digits(canvas: &mut Canvas, x: f32, y: f32, size: f32, text: &str) {
    struct Outline<'a> {
        path: &'a mut vg::Path,
        x: f32,
        y: f32,
        k: f32,
        /// The contour's last point, and twice its signed area so far (its
        /// curves as straight lines: only the sign matters).
        last: (f32, f32),
        area: f32,
    }
    impl Outline<'_> {
        fn to(&mut self, x: f32, y: f32) {
            self.area += self.last.0 * y - x * self.last.1;
            self.last = (x, y);
        }
    }
    impl ttf_parser::OutlineBuilder for Outline<'_> {
        fn move_to(&mut self, x: f32, y: f32) {
            self.path.move_to(self.x + x * self.k, self.y - y * self.k);
            self.last = (x, y);
            self.area = 0.0;
        }
        fn line_to(&mut self, x: f32, y: f32) {
            self.path.line_to(self.x + x * self.k, self.y - y * self.k);
            self.to(x, y);
        }
        fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
            let k = self.k;
            self.path.quad_to(self.x + x1 * k, self.y - y1 * k, self.x + x * k, self.y - y * k);
            self.to(x1, y1);
            self.to(x, y);
        }
        fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
            let k = self.k;
            self.path.bezier_to(
                self.x + x1 * k,
                self.y - y1 * k,
                self.x + x2 * k,
                self.y - y2 * k,
                self.x + x * k,
                self.y - y * k,
            );
            self.to(x1, y1);
            self.to(x2, y2);
            self.to(x, y);
        }
        fn close(&mut self) {
            self.path.close();
            // TrueType outlines run clockwise, the holes in them (4, 6, 8,
            // 9, 0) the other way; the canvas has to be told.
            if self.area > 0.0 {
                self.path.solidity(vg::Solidity::Hole);
            }
        }
    }
    let face = crate::editor::inter(false);
    let k = size / face.units_per_em() as f32;
    let mut path = vg::Path::new();
    let mut at = x;
    for glyph in text.chars().filter_map(|c| face.glyph_index(c)) {
        face.outline_glyph(glyph, &mut Outline { path: &mut path, x: at, y, k, last: (0.0, 0.0), area: 0.0 });
        at += face.glyph_hor_advance(glyph).unwrap_or(0) as f32 * k;
    }
    canvas.fill_path(&path, &vg::Paint::color(GREY));
}
