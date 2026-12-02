//! Where the sampler's sounds come from, and what is remembered about them.
//!
//! - **Files**, browsed from the BROWSE panel (the Loops folder, the
//!   app's Documents, the deck's folder, USB drives), decoded and resampled
//!   to the device rate off the UI thread.  On load a file is read the way
//!   a DAW's auto-warp reads it:
//!   a BPM in its name ("drums 124bpm.wav") sets the tempo exactly; a short
//!   sound without one is a one-shot (WARP off, plays once); a long one is
//!   beat-analysed (tempo and first beat); anything else is taken as a loop
//!   of the power-of-two number of beats nearest the current tempo.
//! - **CAPTURE**: the deck's active loop, copied out of the loaded track and
//!   written to the Loops folder as a WAV (so it is still there next launch).
//! - **DEMO** patterns rendered from the X-PAD kit, so the grid plays before
//!   anything has been loaded.

use super::engine::{Launch, SCENES, TRACKS};
use anyhow::{bail, Context, Result};
use opendeck_types::{BeatAnalyzer, Decoder};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Longest file taken into a slot (memory: a slot holds the whole file).
pub const MAX_CLIP_SECS: f64 = 150.0;
/// Shorter than this, with no tempo in its name: a one-shot.
const ONE_SHOT_SECS: f64 = 1.6;
/// Longer than this, with no tempo in its name: beat-analysed.
const ANALYSE_SECS: f64 = 8.0;

pub const AUDIO_EXT: [&str; 8] = ["wav", "aif", "aiff", "mp3", "m4a", "flac", "ogg", "aac"];

pub fn is_audio(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).map_or(false, |e| AUDIO_EXT.contains(&e.to_ascii_lowercase().as_str()))
}

/// The Loops folder; created on first use so it shows in the Files app.
/// `OPENDECK_LOOPS` overrides it.
pub fn loops_dir() -> PathBuf {
    let dir = match std::env::var_os("OPENDECK_LOOPS") {
        Some(d) => PathBuf::from(d),
        None => default_loops_dir(),
    };
    if !cfg!(test) { let _ = std::fs::create_dir_all(&dir); }
    dir
}

/// iPad / Android: in the app's Documents (shown by the Files app).
#[cfg(any(target_os = "ios", target_os = "android"))]
fn default_loops_dir() -> PathBuf { crate::taglist::documents_dir().join("Loops") }

/// Desktop: beside the music, else in the app data folder.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn default_loops_dir() -> PathBuf {
    match crate::default_music_dir() {
        Some(m) => m.join("Loops"),
        None => crate::taglist::app_data_dir().join("Loops"),
    }
}

/// A tempo written in a file name: "124bpm", "124 BPM", "124_bpm".
pub fn bpm_from_name(name: &str) -> Option<f64> {
    let lower = name.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut search = 0;
    while let Some(k) = lower[search..].find("bpm") {
        let at = search + k;
        let mut end = at;
        while end > 0 && matches!(bytes[end - 1], b' ' | b'_' | b'-') { end -= 1; }
        let mut start = end;
        while start > 0 && (bytes[start - 1].is_ascii_digit() || bytes[start - 1] == b'.') { start -= 1; }
        if let Ok(v) = lower[start..end].parse::<f64>() {
            if (50.0..=220.0).contains(&v) { return Some(v); }
        }
        search = at + 3;
    }
    None
}

/// How many beats a loop of `secs` is: the power of two (1 … 128) whose
/// tempo is nearest `hint` BPM (or in 80–160 BPM with no hint).
pub fn guess_beats(secs: f64, hint: Option<f64>) -> f64 {
    if secs <= 0.0 { return 4.0; }
    let mut best = (f64::INFINITY, 4.0);
    for k in 0..=7 {
        let beats = (1u32 << k) as f64;
        let bpm = 60.0 * beats / secs;
        let cost = match hint {
            Some(h) if h > 0.0 => (bpm / h).log2().abs(),
            _ => if (80.0..160.0).contains(&bpm) { 0.0 } else { (bpm / 113.0).log2().abs() + 1.0 },
        };
        if cost < best.0 { best = (cost, beats); }
    }
    best.1
}

/// How a slot plays its sound: the clip view's settings.  Times are in
/// seconds of the file, so they survive a change of device rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Warp {
    /// Plays at its own speed, whatever the tempo (one-shots).
    Off,
    /// Locked to the tempo by playing faster or slower (pitch follows).
    Repitch,
    /// Locked to the tempo at its own pitch (time-stretched).
    #[default]
    KeyLock,
}

impl Warp {
    pub fn label(self) -> &'static str {
        match self { Warp::Off => "OFF", Warp::Repitch => "RE-PITCH", Warp::KeyLock => "KEY-LOCK" }
    }
    pub fn next(self) -> Self {
        match self { Warp::Off => Warp::Repitch, Warp::Repitch => Warp::KeyLock, Warp::KeyLock => Warp::Off }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The file's own tempo.
    pub bpm:       f64,
    /// A beat of the file (the grid's anchor), seconds.
    pub anchor_s:  f64,
    /// The region played, seconds of the file.
    pub start_s:   f64,
    pub end_s:     f64,
    pub warp:      Warp,
    pub looped:    bool,
    pub gain_db:   f32,
    /// Semitones (KEY-LOCK and OFF; RE-PITCH follows the tempo).
    pub transpose: i32,
    pub launch:    Launch,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { bpm: 120.0, anchor_s: 0.0, start_s: 0.0, end_s: 0.0, warp: Warp::KeyLock, looped: true,
                   gain_db: 0.0, transpose: 0, launch: Launch::Toggle }
    }
}

impl Settings {
    /// A loop of `beats` over a whole file of `secs`.
    pub fn looped(secs: f64, beats: f64) -> Self {
        Settings { bpm: 60.0 * beats / secs.max(1e-3), end_s: secs, ..Settings::default() }
    }

    /// A one-shot: unwarped, plays once, restarts on every press.
    pub fn one_shot(secs: f64, tempo: f64) -> Self {
        Settings { bpm: tempo, end_s: secs, warp: Warp::Off, looped: false, launch: Launch::Trigger, ..Settings::default() }
    }
}

/// A decoded file, read for its tempo.
pub struct Loaded {
    pub name:     String,
    /// Stereo, interleaved, at the device rate.
    pub audio:    Vec<f32>,
    pub settings: Settings,
}

fn decode(path: &Path, device_sr: u32, max_secs: f64) -> Result<Vec<f32>> {
    let mut dec = opendeck_decode::SymphoniaDecoder::open(path).with_context(|| format!("open {}", path.display()))?;
    let header_sr = dec.sample_rate();
    let ch = dec.channels().max(1) as usize;
    let cap = (header_sr as f64 * max_secs) as usize * ch;
    let mut samples: Vec<f32> = Vec::new();
    let mut buf = vec![0f32; 4096 * ch];
    loop {
        match dec.decode(&mut buf)? {
            0 => break,
            n => samples.extend_from_slice(&buf[..n * ch]),
        }
        if samples.len() >= cap { samples.truncate(cap); break; }
    }
    let sr = crate::audio::pick_rate(header_sr, dec.decoded_rate());
    let (stereo, _) = crate::audio::to_stereo(samples, ch);
    crate::audio::resample_interleaved(&stereo, 2, sr, device_sr).context("resample")
}

/// The first `max_secs` of a file, for the browser's preview.
pub fn decode_head(path: &Path, device_sr: u32, max_secs: f64) -> Result<Vec<f32>> {
    decode(path, device_sr, max_secs)
}

/// A file, ready for a slot, read as a DAW's auto-warp would.
pub fn load_file(path: &Path, device_sr: u32, hint_bpm: Option<f64>) -> Result<Loaded> {
    let audio = decode(path, device_sr, MAX_CLIP_SECS + 1.0)?;
    let secs = audio.len() as f64 / 2.0 / device_sr.max(1) as f64;
    if secs < 0.02 { bail!("{} is empty", path.display()); }
    if secs > MAX_CLIP_SECS { bail!("{} is longer than {:.0} s", path.display(), MAX_CLIP_SECS); }
    let name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "SAMPLE".into());
    let tempo = hint_bpm.unwrap_or(120.0);
    let settings = if let Some(bpm) = bpm_from_name(&name) {
        // A loop cut to whole beats: round its length so it loops exactly.
        let beats = (secs * bpm / 60.0).round().max(1.0);
        Settings::looped(secs, beats)
    } else if secs < ONE_SHOT_SECS {
        Settings::one_shot(secs, tempo)
    } else if secs >= ANALYSE_SECS {
        analysed(&audio, device_sr, secs).unwrap_or_else(|| Settings::looped(secs, guess_beats(secs, hint_bpm)))
    } else {
        Settings::looped(secs, guess_beats(secs, hint_bpm))
    };
    Ok(Loaded { name, audio, settings })
}

/// A long sample's tempo and first beat from the deck's beat analysis; the
/// region starts on that beat and runs for whole bars.
fn analysed(audio: &[f32], sr: u32, secs: f64) -> Option<Settings> {
    let mut a = opendeck_analysis::BeatAnalyzerImpl::new(sr);
    a.push(audio, sr);
    let g = a.beat_grid()?;
    if !(60.0..=200.0).contains(&g.bpm) { return None; }
    let spb = 60.0 / g.bpm;
    let anchor = (g.anchor_sample as f64 / sr as f64).rem_euclid(spb * 4.0).min(secs);
    let bars = ((secs - anchor) / (spb * 4.0)).floor().max(1.0);
    Some(Settings { bpm: g.bpm, anchor_s: anchor, start_s: anchor, end_s: (anchor + bars * 4.0 * spb).min(secs),
                    ..Settings::default() })
}

/// The deck's loop `[start, end)` (interleaved indices into `track`,
/// `ch` channels) as stereo.
pub fn capture(track: &[f32], ch: usize, start: usize, end: usize) -> Option<Vec<f32>> {
    let ch = ch.max(1);
    let (start, end) = ((start / ch) * ch, (end.min(track.len()) / ch) * ch);
    if end <= start + ch * 64 { return None; }
    let region = &track[start..end];
    Some(match ch {
        1 => region.iter().flat_map(|&x| [x, x]).collect(),
        2 => region.to_vec(),
        n => region.chunks_exact(n).flat_map(|f| [f[0], f[1]]).collect(),
    })
}

/// 16-bit PCM WAV, stereo.
pub fn write_wav(path: &Path, stereo: &[f32], sr: u32) -> Result<()> {
    use std::io::Write;
    let data_len = (stereo.len() * 2) as u32;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?);
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data_len).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;          // PCM
    f.write_all(&2u16.to_le_bytes())?;          // stereo
    f.write_all(&sr.to_le_bytes())?;
    f.write_all(&(sr * 4).to_le_bytes())?;      // byte rate
    f.write_all(&4u16.to_le_bytes())?;          // block align
    f.write_all(&16u16.to_le_bytes())?;         // bits
    f.write_all(b"data")?;
    f.write_all(&data_len.to_le_bytes())?;
    for s in stereo {
        let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        f.write_all(&v.to_le_bytes())?;
    }
    f.flush()?;
    Ok(())
}

// ── Demo patterns ─────────────────────────────────────────────────────────────

/// (name, steps of one bar in 16ths: (step, pad, velocity)).
type Pattern = (&'static str, &'static [(u8, u8, f32)]);

/// Demo loops, all one bar at [`DEMO_BPM`].
pub const DEMOS: [Pattern; 6] = [
    ("KICK 4/4",   &[(0, 0, 1.0), (4, 0, 1.0), (8, 0, 1.0), (12, 0, 1.0)]),
    ("BREAK",      &[(0, 0, 1.0), (4, 1, 0.9), (7, 0, 0.8), (10, 0, 0.9), (12, 1, 0.9), (15, 1, 0.35)]),
    ("HATS OFF",   &[(2, 3, 0.9), (6, 3, 0.9), (10, 3, 0.9), (14, 3, 0.9)]),
    ("HATS 16",    &[(0, 3, 0.8), (1, 3, 0.35), (2, 3, 0.6), (3, 3, 0.35), (4, 3, 0.8), (5, 3, 0.35), (6, 3, 0.6), (7, 3, 0.35),
                     (8, 3, 0.8), (9, 3, 0.35), (10, 3, 0.6), (11, 3, 0.35), (12, 3, 0.8), (13, 3, 0.35), (14, 3, 0.6), (15, 3, 0.45)]),
    ("CLAP 2+4",   &[(4, 2, 1.0), (12, 2, 1.0)]),
    ("SNARE FILL", &[(0, 1, 0.3), (2, 1, 0.35), (4, 1, 0.4), (6, 1, 0.45), (8, 1, 0.5), (9, 1, 0.55), (10, 1, 0.6), (11, 1, 0.65),
                     (12, 1, 0.75), (13, 1, 0.8), (14, 1, 0.9), (15, 1, 1.0)]),
];
pub const DEMO_BPM: f64 = 124.0;

/// Where the demos sit on a fresh grid: (track, scene, demo index).
pub const DEMO_LAYOUT: [(usize, usize, usize); 6] = [(0, 0, 0), (0, 1, 1), (1, 0, 2), (1, 1, 3), (2, 0, 4), (2, 1, 5)];

/// Render demo `idx` from the kit at `sr`: (name, stereo audio, settings).
pub fn demo(idx: usize, kit: &[Vec<f32>; 4], sr: u32) -> Option<(String, Vec<f32>, Settings)> {
    let (name, steps) = DEMOS.get(idx)?;
    let frames = (sr as f64 * 60.0 / DEMO_BPM * 4.0).round() as usize;
    let mut out = vec![0f32; frames * 2];
    let step = frames as f64 / 16.0;
    for &(s, pad, vel) in steps.iter() {
        let at = (s as f64 * step).round() as usize;
        for (i, x) in kit[pad as usize].iter().enumerate() {
            // A loop: what rings past the bar wraps to its start.
            let j = (at + i) % frames;
            out[j * 2] += x * vel * 0.9;
            out[j * 2 + 1] += x * vel * 0.9;
        }
    }
    let secs = frames as f64 / sr as f64;
    Some((name.to_string(), out, Settings::looped(secs, 4.0)))
}

// ── The saved session ─────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Source {
    File(PathBuf),
    Demo(usize),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedSlot {
    pub track:    usize,
    pub scene:    usize,
    pub source:   Source,
    /// Older sessions: the clip's length in beats (no `settings`).
    #[serde(default)]
    pub beats:    f64,
    #[serde(default)]
    pub settings: Option<Settings>,
}

/// groove.json in the app data folder.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub slots:        Vec<SavedSlot>,
    pub track_gain:   [f32; TRACKS],
    pub track_mute:   [bool; TRACKS],
    pub quantize:     f32,
    pub route34:      bool,
    pub xpad_gain:    f32,
    pub sampler_gain: f32,
    pub preview_gain: f32,
    pub preview_on:   bool,
    pub hit_quant:    f32,
    pub pick:         super::clock::Pick,
    pub internal_bpm: f64,
    pub offset_ms:    f32,
    /// LINK page: seconds across a waveform strip, and TRACK DATA.
    pub link_span_s:  f32,
    pub link_fetch:   bool,
}

impl Default for Session {
    fn default() -> Self {
        Session {
            slots: DEMO_LAYOUT.iter().map(|&(t, s, d)| SavedSlot { track: t, scene: s, source: Source::Demo(d), beats: 4.0, settings: None }).collect(),
            track_gain: [0.8; TRACKS], track_mute: [false; TRACKS],
            quantize: 4.0, route34: false, xpad_gain: 0.8, sampler_gain: 0.8, preview_gain: 0.7, preview_on: true, hit_quant: 0.0,
            pick: super::clock::Pick::Auto, internal_bpm: 124.0, offset_ms: 0.0, link_span_s: 8.0, link_fetch: true,
        }
    }
}

impl Session {
    pub fn path() -> PathBuf { crate::taglist::app_data_dir().join("groove.json") }

    pub fn load() -> Self {
        let p = Self::path();
        match std::fs::read(&p) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| { log::warn!("groove: {} unreadable ({e}); starting fresh", p.display()); Session::default() }),
            Err(_) => Session::default(),
        }
    }

    pub fn save(&self) {
        let p = Self::path();
        if let Some(d) = p.parent() { let _ = std::fs::create_dir_all(d); }
        match serde_json::to_vec_pretty(self) {
            Ok(b) => if let Err(e) = std::fs::write(&p, b) { log::warn!("groove: save {}: {e}", p.display()); },
            Err(e) => log::warn!("groove: {e}"),
        }
    }

    pub fn valid(s: &SavedSlot) -> bool { s.track < TRACKS && s.scene < SCENES }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tempo_in_a_name() {
        assert_eq!(bpm_from_name("drums 124bpm"), Some(124.0));
        assert_eq!(bpm_from_name("Bass_128_BPM_Am"), Some(128.0));
        assert_eq!(bpm_from_name("vox-92.5 bpm"), Some(92.5));
        assert_eq!(bpm_from_name("loop 4 bars"), None);
        assert_eq!(bpm_from_name("bpm"), None);
    }

    #[test]
    fn beats_from_length() {
        // 4 bars at 128 BPM = 7.5 s.
        assert_eq!(guess_beats(7.5, None), 16.0);
        assert_eq!(guess_beats(7.5, Some(126.0)), 16.0);
        // One bar at 90: 2.667 s; next to a 180 master it reads as 8 beats.
        assert_eq!(guess_beats(60.0 / 90.0 * 4.0, None), 4.0);
        assert_eq!(guess_beats(60.0 / 90.0 * 4.0, Some(180.0)), 8.0);
    }

    #[test]
    fn demos_are_one_bar_and_audible() {
        let kit = super::super::drums::kit(48_000);
        for i in 0..DEMOS.len() {
            let (name, audio, s) = demo(i, &kit, 48_000).unwrap();
            assert!((s.bpm - DEMO_BPM).abs() < 0.01, "{name} at {}", s.bpm);
            assert!(audio.iter().any(|x| x.abs() > 0.1), "{name} silent");
        }
    }

    fn tone(secs: f64, sr: u32) -> Vec<f32> {
        (0..(secs * sr as f64) as usize).flat_map(|i| { let v = ((i / 2) as f32 * 0.01).sin() * 0.5; [v, v] }).collect()
    }

    #[test]
    fn a_short_sound_loads_as_a_one_shot_and_a_named_loop_as_a_loop() {
        let dir = tempfile::tempdir().unwrap();
        let shot = dir.path().join("vox hey.wav");
        write_wav(&shot, &tone(0.5, 48_000), 48_000).unwrap();
        let l = load_file(&shot, 48_000, Some(126.0)).unwrap();
        assert_eq!((l.settings.warp, l.settings.looped, l.settings.launch), (Warp::Off, false, Launch::Trigger));
        let lp = dir.path().join("cap 120bpm.wav");
        write_wav(&lp, &tone(2.0, 48_000), 48_000).unwrap();
        let l = load_file(&lp, 48_000, None).unwrap();
        assert_eq!(l.name, "cap 120bpm");
        assert_eq!((l.settings.warp, l.settings.looped), (Warp::KeyLock, true));
        assert!((l.settings.bpm - 120.0).abs() < 0.01);
        assert_eq!(l.audio.len(), 96_000 * 2);
    }

    #[test]
    fn a_captured_loop_round_trips_through_wav() {
        let dir = tempfile::tempdir().unwrap();
        let track = tone(1.0, 48_000);
        let c = capture(&track, 2, 4_800, 4_800 + 48_000).unwrap();
        assert_eq!(c.len(), 48_000);
        let p = dir.path().join("x.wav");
        write_wav(&p, &c, 48_000).unwrap();
        assert_eq!(decode_head(&p, 48_000, 10.0).unwrap().len(), 48_000);
        assert_eq!(decode_head(&p, 48_000, 0.25).unwrap().len(), 24_000);
    }
}
