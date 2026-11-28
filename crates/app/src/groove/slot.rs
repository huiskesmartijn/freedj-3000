//! A filled clip slot as the UI holds it: the whole decoded file, its clip
//! settings (`clips::Settings`), an overview for drawing, and the latest
//! KEY-LOCK render.  `clip()` turns that into what the engine plays.

use super::clips::{Settings, Source, Warp};
use super::engine::Clip;
use super::warp::Job;
use std::sync::Arc;

/// Overview columns drawn in the clip panel.
const PEAK_COLS: usize = 480;

pub struct Warped { pub key: u64, pub bpm: f64, pub audio: Arc<Vec<f32>> }

pub struct Slot {
    pub name:     String,
    /// Where it came from (what is saved); None until a capture is written.
    pub source:   Option<Source>,
    /// The whole file: stereo, interleaved, at the device rate.
    pub audio:    Arc<Vec<f32>>,
    pub sr:       u32,
    /// (min, max) of the mono mix per overview column.
    pub peaks:    Vec<(f32, f32)>,
    pub s:        Settings,
    /// Bumped whenever a setting that changes the rendered audio changes.
    pub key:      u64,
    pub warped:   Option<Warped>,
    /// (key, tempo) of the KEY-LOCK render asked for and not back yet.
    pub pending:  Option<(u64, f64)>,
    /// What the engine was last given: the tempo of the render it plays,
    /// None for the file itself (and key + gain, so an edit is noticed).
    pub sent:     Option<(Option<u64>, u64)>,
}

impl Slot {
    pub fn new(name: String, source: Option<Source>, audio: Vec<f32>, sr: u32, mut s: Settings) -> Self {
        let secs = audio.len() as f64 / 2.0 / sr.max(1) as f64;
        if s.end_s <= s.start_s || s.end_s > secs + 1e-6 { s.end_s = secs; }
        s.start_s = s.start_s.clamp(0.0, (s.end_s - 0.01).max(0.0));
        let peaks = peaks(&audio, PEAK_COLS);
        Slot { name, source, audio: Arc::new(audio), sr, peaks, s, key: 1, warped: None, pending: None, sent: None }
    }

    /// At `bpm` the file plays as it is: KEY-LOCK has nothing to stretch.
    pub fn native(&self, bpm: f64) -> bool {
        self.s.transpose == 0 && (bpm / self.s.bpm.max(1.0) - 1.0).abs() < 0.001
    }

    /// The KEY-LOCK render to play at `bpm`, if one is in and wanted.
    fn render_for(&self, bpm: f64) -> Option<&Warped> {
        if self.s.warp != Warp::KeyLock || self.native(bpm) { return None; }
        self.warped.as_ref().filter(|w| w.key == self.key)
    }

    /// KEY-LOCK is waiting for a render at `bpm` (and plays re-pitched meanwhile).
    pub fn rendering(&self, bpm: f64) -> bool {
        self.s.warp == Warp::KeyLock && !self.native(bpm) && self.render_for(bpm).is_none()
    }

    /// Which audio `clip(bpm)` would play, as (render tempo bits, key): the
    /// UI swaps the engine's clip when this changes.
    pub fn plays(&self, bpm: f64) -> (Option<u64>, u64) {
        (self.render_for(bpm).map(|w| w.bpm.to_bits()), self.key)
    }

    pub fn secs(&self) -> f64 { self.audio.len() as f64 / 2.0 / self.sr.max(1) as f64 }

    /// The region's length in beats at the file's own tempo.
    pub fn beats(&self) -> f64 { ((self.s.end_s - self.s.start_s) * self.s.bpm / 60.0).max(1.0 / 64.0) }

    fn region_frames(&self) -> (usize, usize) {
        let a = (self.s.start_s * self.sr as f64).round() as usize;
        let b = (self.s.end_s * self.sr as f64).round() as usize;
        let total = self.audio.len() / 2;
        (a.min(total), b.min(total).saturating_sub(a.min(total)))
    }

    pub fn gain(&self) -> f32 { 10f32.powf(self.s.gain_db / 20.0) }

    /// A setting that changes the KEY-LOCK render changed.
    pub fn touch(&mut self) { self.key += 1; }

    /// Snap a time to the file's 1/4-beat grid (warped clips), else leave it.
    pub fn snap(&self, secs: f64) -> f64 {
        if self.s.warp == Warp::Off { return secs.clamp(0.0, self.secs()); }
        let q = 60.0 / self.s.bpm.max(1.0) / 4.0;
        (self.s.anchor_s + ((secs - self.s.anchor_s) / q).round() * q).clamp(0.0, self.secs())
    }

    /// What the engine plays for this slot at `bpm`.
    pub fn clip(&self, bpm: f64) -> Clip {
        let (offset, frames) = self.region_frames();
        let beats = self.beats();
        let base = Clip {
            audio: Arc::clone(&self.audio), offset, frames, beats, synced: true, rate: 1.0,
            looped: self.s.looped, gain: self.gain(), launch: self.s.launch,
        };
        match self.s.warp {
            Warp::Off => Clip { synced: false, rate: 2f64.powf(self.s.transpose as f64 / 12.0), ..base },
            Warp::Repitch => base,
            // At its own tempo, or until the render is in, the file itself
            // (re-pitched while it waits).
            Warp::KeyLock => match self.render_for(bpm) {
                Some(w) => Clip { audio: Arc::clone(&w.audio), offset: 0, frames: w.audio.len() / 2, ..base },
                None => base,
            },
        }
    }

    /// Whether a KEY-LOCK render for `bpm` is wanted (none, stale, or for
    /// another tempo) and not already asked for.
    pub fn wants_render(&self, bpm: f64) -> bool {
        if self.s.warp != Warp::KeyLock || bpm <= 0.0 || self.native(bpm) { return false; }
        let close = |b: f64| (b - bpm).abs() / bpm < 0.006;
        let have = self.warped.as_ref().map_or(false, |w| w.key == self.key && close(w.bpm));
        let asked = self.pending.map_or(false, |(k, b)| k == self.key && close(b));
        !have && !asked
    }

    pub fn job(&self, track: usize, scene: usize, bpm: f64) -> Job {
        let (offset, frames) = self.region_frames();
        Job { track, scene, key: self.key, audio: Arc::clone(&self.audio), offset, frames, looped: self.s.looped,
              speed: bpm / self.s.bpm.max(1.0), semitones: self.s.transpose as f32, sr: self.sr, bpm }
    }
}

/// (min, max) of the mono mix in `cols` columns.
fn peaks(stereo: &[f32], cols: usize) -> Vec<(f32, f32)> {
    let frames = stereo.len() / 2;
    if frames == 0 { return vec![(0.0, 0.0); cols]; }
    (0..cols).map(|c| {
        let a = c * frames / cols;
        let b = ((c + 1) * frames / cols).max(a + 1).min(frames);
        let mut lo = 0f32;
        let mut hi = 0f32;
        for i in a..b {
            let m = (stereo[i * 2] + stereo[i * 2 + 1]) * 0.5;
            lo = lo.min(m);
            hi = hi.max(m);
        }
        (lo, hi)
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(secs: f64, s: Settings) -> Slot {
        Slot::new("t".into(), None, vec![0.1; (secs * 48_000.0) as usize * 2], 48_000, s)
    }

    #[test]
    fn a_region_becomes_a_clip_of_its_beats() {
        let mut s = Settings::looped(4.0, 8.0);       // 8 beats in 4 s = 120 BPM
        s.start_s = 1.0;
        s.end_s = 3.0;
        let sl = slot(4.0, s);
        let c = sl.clip(120.0);
        assert_eq!((c.offset, c.frames), (48_000, 96_000));
        assert!((c.beats - 4.0).abs() < 1e-9);
        assert!(c.synced);
    }

    #[test]
    fn warp_off_plays_free_and_transposed() {
        let mut s = Settings::one_shot(0.5, 120.0);
        s.transpose = 12;
        let c = slot(0.5, s).clip(128.0);
        assert!(!c.synced && !c.looped);
        assert!((c.rate - 2.0).abs() < 1e-9);
    }

    #[test]
    fn key_lock_asks_for_a_render_once_per_tempo() {
        let mut sl = slot(2.0, Settings::looped(2.0, 4.0));   // 120 BPM
        assert!(!sl.wants_render(120.0) && !sl.rendering(120.0), "at its own tempo it plays as it is");
        assert!(sl.wants_render(126.0));
        sl.pending = Some((sl.key, 126.0));
        assert!(!sl.wants_render(126.2), "asked already (within 0.6 %)");
        sl.warped = Some(Warped { key: sl.key, bpm: 126.0, audio: Arc::new(vec![0.0; 1000]) });
        sl.pending = None;
        assert!(!sl.wants_render(126.0));
        assert_eq!(sl.clip(126.0).frames, 500, "plays the render");
        assert_eq!(sl.clip(120.0).frames, 96_000, "back at its own tempo: the file");
        assert_ne!(sl.plays(126.0), sl.plays(120.0));
        assert!(sl.wants_render(130.0), "a new tempo");
        sl.touch();
        assert!(sl.wants_render(126.0), "a new region");
        assert_eq!(sl.clip(126.0).frames, 96_000, "re-pitched until it is in");
    }

    #[test]
    fn markers_snap_to_sixteenths_when_warped() {
        let sl = slot(4.0, Settings::looped(4.0, 8.0));   // 120 BPM: 1/16 = 0.125 s
        assert!((sl.snap(1.06) - 1.0).abs() < 1e-9);
        assert!((sl.snap(1.07) - 1.125).abs() < 1e-9);
    }
}
