# chopsuey

A VST3 instrument (Rust, nih-plug + vizia), that reads Ableton's tempo, stretches loops to match it, previews them in sync, and lets you drag the stretched WAV straight into Ableton.

![The chopsuey window: a sample browser filtered to 100–110 BPM, and a song split into drum, bass, other and vocal stems with two-bar chops](site/screenshot.webp)

## Build and install (macOS)

One command downloads the stem separation model (166 MB, first time only), runs the tests, builds the plugin and installs it where Ableton looks for VST3s:

```bash
scripts/install.sh
```

You need Rust ([rustup.rs](https://rustup.rs)). Run it again after pulling changes; the model is only downloaded once (to `models/`, which isn't in git).

In Ableton: Settings → Plug-Ins → turn on "Use VST3 Plug-in Custom Folder" or the system folder, then Rescan. Restart Live after reinstalling a changed build (Live keeps the old binary loaded).

chopsuey is an instrument: put it on a MIDI track (it appears under Plug-Ins → Instruments). Click and hold a clip to hear it from its start; let go to stop.

**MIDI pads:** arm the track and play pads like a Drum Rack. For a song, C1 (note 36) plays the first chop tile of the bar length shown, the next note the second tile, and so on; for a loop or short sample, any pad plays it. A clip plays from its start while the pad is held, starting on the exact sample of the note, at its velocity. The tiles are rendered ahead at Live's tempo, so pads start instantly. **Pad mode** chooses Mono (a new pad cuts off the last, like a choke group) or Poly (up to 8 overlap).

**One shots:** next to 1, 2 and 4 bars, **One shots** shows single sounds instead of loops: phrases, shouts, horn blasts, anything with a pause either side. They play at their own speed (not stretched to the tempo), once, and a pad plays its one-shot to the end like a Drum Rack. Dragged one-shots carry no tempo, so Live doesn't warp them. One-shots follow the stem switches: in a full song, solo **Vocals** for spoken lines or **Other** for horns.

**Your own chops:** the waveform shows the whole song. Drag across it to pick any part (it snaps to beats; hold Option to place it freely), move its ends, and **Keep chop** to add it to **Mine**. If the bars were counted from the wrong beat, select from a real downbeat and click **Bar starts here**.

**Slicing:** **1/4**, **1/8**, **1/16** or **Hits** spreads the selected chop or loop over the pads, so you can play it in a new order.

**Taking it all into Live:** drag **All pads** to drop every chop or slice, one file per pad, on a Drum Rack. Drag **MIDI** for what you last played on them.

**Saved with your set:** the selected sample, chop, slicing, bar length, project key and stem switches come back when you reopen the set, pads included.

**Automation and MIDI mapping:** the stem switches, chop length, tempo (½×/1×/2×), Transpose, Detune, Repitch, slicing, project key, pad mode and Match loudness are plugin parameters: automate them or map them in Live (Configure, or MIDI Map mode).

**Browsing:** each sample shows its tempo and key ("88 BPM · Am · 2:18"; the key from the file name if it's there, else detected). Search matches names, folders and keys (`am`, `f#m`), and a range like `90-100` filters by tempo; words combine (`90-100 am`). Star a sample with the ☆ next to its title and show only starred ones with **Favourites**. Previews play at matched loudness (turn off with the Match loudness parameter); dragged files are untouched.

**Pitch:** the **st** and **ct** boxes beside the tempo under the title are Transpose (±48 semitones) and Detune (±50 cents), like a clip's in Live: the tempo doesn't change. Drag up or down on a box, scroll over it, or double-click it to reset to 0. The shift applies to everything: previews, pads and dragged files (named with the shift, e.g. "… - 120 BPM +3st.wav").

**Repitch** moves the pitch with the speed, like a record, instead of stretching.

**Project key:** pick your set's key at the bottom left. Each sample shows how far it is from fitting ("+2 st"), one click shifts it there, and the list can hide what's more than two semitones away.

**Dragged WAVs** are 24-bit at Live's sample rate and carry their tempo (an `acid` chunk) and, for loops, loop points (`smpl`), like sample-pack loops.

## Stem model licence

The HTDemucs weights may be research-only (trained on MUSDB). Personal use only; swap the model before distributing the plugin.
