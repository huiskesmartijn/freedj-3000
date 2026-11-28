//! Keeping GROOVE's beat clock on the room's beat.
//!
//! The engine free-runs its own beat counter (`engine.rs`).  Once a frame the
//! UI works out where that counter *should* be and asks for a fraction of
//! the difference, a phase-locked loop whose reference is, in order:
//!
//! 1. **LINK** — the Pro DJ Link tempo master (another player): its beat
//!    packets carry the tempo and the beat within the bar, so loops and rolls
//!    land on the master's downbeats.
//! 2. **DECK** — this deck, playing, with a beat grid: the beat at the
//!    audible position.  Synced to the master, that is the master's beat too.
//! 3. **LINK** again for a player that is playing with no master on the
//!    network.
//! 4. **INTERNAL** — nobody to follow: the clock runs on at the last tempo
//!    (or one set by hand / TAP), from the phase it had.
//!
//! The comparison is made modulo one bar, so only the bar phase is locked.

use super::engine::Shared;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Which reference the DJ asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Pick { #[default] Auto, Link, Deck, Internal }

impl Pick {
    pub fn next(self) -> Self {
        match self { Pick::Auto => Pick::Link, Pick::Link => Pick::Deck, Pick::Deck => Pick::Internal, Pick::Internal => Pick::Auto }
    }
    pub fn label(self) -> &'static str {
        match self { Pick::Auto => "AUTO", Pick::Link => "LINK", Pick::Deck => "DECK", Pick::Internal => "INT" }
    }
}

/// Which reference is in use this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source { Link(u8), Deck, Internal }

impl Source {
    pub fn label(self) -> String {
        match self { Source::Link(p) => format!("LINK P{p}"), Source::Deck => "DECK".into(), Source::Internal => "INTERNAL".into() }
    }
}

/// The last beat packet of the deck the phase meter follows (the master, or
/// whoever plays when there is none).
#[derive(Clone, Copy, Debug)]
pub struct LinkBeat {
    pub player:    u8,
    pub bpm:       f32,
    /// When the packet arrived.
    pub at:        Instant,
    /// Its beat within the bar, 1–4 (0 = unknown).
    pub bib:       u8,
    pub playing:   bool,
    /// That player is the tempo master.
    pub master:    bool,
}

/// This deck, playing on a grid.
#[derive(Clone, Copy, Debug)]
pub struct DeckBeat {
    /// Effective tempo (grid BPM × speed).
    pub bpm:  f64,
    /// Bar-aligned beat number at the audible position now (beat 0 of a bar
    /// is a multiple of 4).
    pub beat: f64,
}

pub struct Inputs {
    pub now:  Instant,
    pub link: Option<LinkBeat>,
    pub deck: Option<DeckBeat>,
}

/// Bar phase error, beats, wrapped to [-2, 2).
pub fn bar_err(want: f64, have: f64) -> f64 {
    let e = (want - have).rem_euclid(4.0);
    if e >= 2.0 { e - 4.0 } else { e }
}

pub struct Follower {
    pub pick:         Pick,
    /// The INTERNAL tempo; follows whatever the clock last locked to.
    pub internal_bpm: f64,
    /// Extra output latency to allow for against LINK, ms (the interface's
    /// own buffering; nudged by ear).
    pub offset_ms:    f32,
    pub source:       Source,
    pub bpm:          f64,
    last:             Option<Source>,
    /// Consecutive frames with a large error (a real jump, not jitter).
    far:              u32,
    taps:             Vec<Instant>,
    /// How well the lock holds, logged every few seconds: (since, frames,
    /// sum of |error| in ms, worst |error| in ms, re-syncs).
    stats:            (Instant, u32, f64, f64, u32),
}

impl Follower {
    pub fn new(pick: Pick, internal_bpm: f64, offset_ms: f32) -> Self {
        Follower { pick, internal_bpm: internal_bpm.clamp(40.0, 250.0), offset_ms, source: Source::Internal,
                   bpm: internal_bpm, last: None, far: 0, taps: Vec::new(), stats: (Instant::now(), 0, 0.0, 0.0, 0) }
    }

    /// Which reference to use given what is available.
    fn choose(&self, i: &Inputs) -> (Source, Option<LinkBeat>) {
        let live = i.link.filter(|l| {
            l.bpm > 0.0 && (l.playing || i.now.saturating_duration_since(l.at).as_secs_f64() < 2.0 * 60.0 / l.bpm as f64)
        });
        let link = |l: LinkBeat| (Source::Link(l.player), Some(l));
        match self.pick {
            Pick::Auto => {
                if let Some(l) = live.filter(|l| l.master) { link(l) }
                else if i.deck.is_some() { (Source::Deck, None) }
                else if let Some(l) = live { link(l) }
                else { (Source::Internal, None) }
            }
            Pick::Link => live.map(link).unwrap_or((Source::Internal, None)),
            Pick::Deck => if i.deck.is_some() { (Source::Deck, None) } else { (Source::Internal, None) },
            Pick::Internal => (Source::Internal, None),
        }
    }

    /// One frame: set the engine's tempo and nudge its phase.
    pub fn tick(&mut self, sh: &Shared, i: &Inputs) {
        let (src, link) = self.choose(i);
        let buffer_s = sh.buf_frames.load(std::sync::atomic::Ordering::Relaxed) as f64 / sh.sample_rate.max(1) as f64;
        // (tempo, beat wanted at an instant)
        let target: Option<(f64, Box<dyn Fn(Instant, f64) -> f64>)> = match (src, link, i.deck) {
            (Source::Link(_), Some(l), _) => {
                let bpm = l.bpm as f64;
                let base = l.bib.saturating_sub(1) as f64;
                let at = l.at;
                Some((bpm, Box::new(move |t: Instant, lat: f64| {
                    base + (signed_secs(t, at) + lat) * bpm / 60.0
                })))
            }
            (Source::Deck, _, Some(d)) => {
                let now = i.now;
                Some((d.bpm, Box::new(move |t: Instant, lat: f64| d.beat + (signed_secs(t, now) + lat) * d.bpm / 60.0)))
            }
            _ => None,
        };
        match target {
            Some((bpm, want_at)) if bpm.is_finite() && bpm > 20.0 => {
                self.bpm = bpm;
                self.internal_bpm = bpm.clamp(40.0, 250.0);
                Shared::set_f32(&sh.bpm, bpm as f32);
                let (t_cb, beat_cb) = sh.report();
                // The engine's buffer is heard about one buffer after it
                // starts: against an outside player, aim that far ahead.  The
                // deck goes out through the same buffer, so no lead there.
                let lead = match src { Source::Link(_) => buffer_s + self.offset_ms as f64 / 1000.0, _ => 0.0 };
                let want = want_at(t_cb, lead);
                let err = bar_err(want, beat_cb + sh.pending_correction());
                let switched = self.last != Some(src);
                if err.abs() > 0.2 { self.far += 1; } else { self.far = 0; }
                let jump = switched || self.far >= 4;
                let corr = if jump {
                    self.far = 0;
                    err
                } else {
                    (err * 0.12).clamp(-0.02, 0.02)
                };
                sh.add_correction(corr);
                if !switched {
                    let ms = err.abs() * 60_000.0 / bpm;
                    let s = &mut self.stats;
                    s.1 += 1;
                    s.2 += ms;
                    s.3 = s.3.max(ms);
                    if jump { s.4 += 1; }
                }
            }
            _ => {
                self.bpm = self.internal_bpm;
                Shared::set_f32(&sh.bpm, self.internal_bpm as f32);
            }
        }
        if self.last != Some(src) {
            log::info!("groove clock: following {} at {:.2} BPM", src.label(), self.bpm);
            self.stats = (Instant::now(), 0, 0.0, 0.0, 0);
        }
        // How far the sampler's beat sits from the reference, every 5 s.
        if self.stats.0.elapsed() >= Duration::from_secs(5) {
            let (_, n, sum, worst, jumps) = self.stats;
            if n > 0 {
                log::info!("groove clock: {} {:.2} BPM, beat error avg {:.1} ms, worst {:.1} ms, {} re-sync(s) over {} frames",
                           src.label(), self.bpm, sum / n as f64, worst, jumps, n);
            }
            self.stats = (Instant::now(), 0, 0.0, 0.0, 0);
        }
        self.source = src;
        self.last = Some(src);
    }

    /// TAP: the average of the last few taps sets the INTERNAL tempo.
    pub fn tap(&mut self, now: Instant) {
        self.taps.retain(|t| now.saturating_duration_since(*t) < Duration::from_secs(2));
        self.taps.push(now);
        if self.taps.len() > 5 { self.taps.remove(0); }
        if self.taps.len() >= 2 {
            let span = self.taps.last().unwrap().saturating_duration_since(self.taps[0]).as_secs_f64();
            let bpm = 60.0 * (self.taps.len() - 1) as f64 / span;
            if (40.0..=250.0).contains(&bpm) { self.internal_bpm = bpm; }
        }
    }

    pub fn nudge_bpm(&mut self, d: f64) { self.internal_bpm = ((self.internal_bpm + d) * 10.0).round() / 10.0; self.internal_bpm = self.internal_bpm.clamp(40.0, 250.0); }
}

/// `a − b` in seconds, negative when `a` is earlier.
fn signed_secs(a: Instant, b: Instant) -> f64 {
    if a >= b { a.duration_since(b).as_secs_f64() } else { -b.duration_since(a).as_secs_f64() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::groove::engine::{self, Cmd};

    #[test]
    fn bar_error_wraps_to_the_nearest_downbeat() {
        assert!((bar_err(0.1, 3.9) - 0.2).abs() < 1e-9);
        assert!((bar_err(3.9, 0.1) + 0.2).abs() < 1e-9);
        assert!((bar_err(6.0, 2.0)).abs() < 1e-9);
    }

    #[test]
    fn auto_prefers_the_master_then_the_deck() {
        let f = Follower::new(Pick::Auto, 120.0, 0.0);
        let now = Instant::now();
        let master = LinkBeat { player: 2, bpm: 126.0, at: now, bib: 1, playing: true, master: true };
        let deck = Some(DeckBeat { bpm: 124.0, beat: 0.0 });
        assert_eq!(f.choose(&Inputs { now, link: Some(master), deck }).0, Source::Link(2));
        let peer = LinkBeat { master: false, ..master };
        assert_eq!(f.choose(&Inputs { now, link: Some(peer), deck }).0, Source::Deck);
        assert_eq!(f.choose(&Inputs { now, link: Some(peer), deck: None }).0, Source::Link(2));
        let stale = LinkBeat { playing: false, at: now - Duration::from_secs(5), ..master };
        assert_eq!(f.choose(&Inputs { now, link: Some(stale), deck: None }).0, Source::Internal);
    }

    #[test]
    fn the_clock_locks_onto_the_deck_beat() {
        let (mut c, mut e) = engine::new(48_000, 2);
        let mut f = Follower::new(Pick::Auto, 120.0, 0.0);
        let t0 = Instant::now();
        let deck_at = |t: Instant| 1.3 + t.duration_since(t0).as_secs_f64() * 128.0 / 60.0;
        // The engine renders what wall time asks for (a real device), the
        // deck sits 1.3 beats into a bar at 128 BPM.
        let mut rendered = 0usize;
        for _ in 0..80 {
            std::thread::sleep(Duration::from_millis(4));
            let due = (t0.elapsed().as_secs_f64() * 48_000.0) as usize;
            if due > rendered {
                let mut out = vec![0f32; (due - rendered) * 2];
                e.render(&mut out, 2);
                rendered = due;
            }
            let now = Instant::now();
            f.tick(&c.shared, &Inputs { now, link: None, deck: Some(DeckBeat { bpm: 128.0, beat: deck_at(now) }) });
        }
        let have = c.beat_now();
        let want = deck_at(Instant::now());
        assert!(bar_err(want, have).abs() < 0.06, "want {want} have {have}");
        assert_eq!(f.source, Source::Deck);
        assert!((Shared::get_f32(&c.shared.bpm) - 128.0).abs() < 1e-3);
        c.send(Cmd::StopAll);
        c.collect_trash();
    }

    #[test]
    fn tap_tempo() {
        let mut f = Follower::new(Pick::Internal, 120.0, 0.0);
        let t = Instant::now();
        for k in 0..4 { f.tap(t + Duration::from_millis(500 * k)); }
        assert!((f.internal_bpm - 120.0).abs() < 0.5);
        for k in 0..4 { f.tap(t + Duration::from_millis(2600 + 469 * k)); }
        assert!((f.internal_bpm - 127.9).abs() < 1.0, "{}", f.internal_bpm);
    }
}
