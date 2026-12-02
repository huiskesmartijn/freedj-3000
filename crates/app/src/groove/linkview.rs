//! GROOVE's LINK page: the players on the Pro DJ Link network, two at a
//! time, laid out as an all-in-one DJ system's screen lays out two decks —
//! both scrolling waveforms stacked across the top on one time scale (so
//! beats that line up are in phase), each deck's track and readouts under
//! them, side by side.
//!
//! Everything comes over Link; nothing from this app's own player:
//! - **status packets**: the loaded track (source player, slot, ID), tempo,
//!   pitch, beat number, PLAY / MASTER / SYNC / ON AIR, the active loop;
//! - **beat packets**: when each beat lands (the phase meters, and the
//!   playhead between status packets);
//! - **position packets** from CDJ-3000s: the playhead itself;
//! - **the players' databases**: title, artist, key, length, beat grid and
//!   waveforms, fetched once per track, one request at a time
//!   (`remotewave`).  TRACK DATA switches that off; the page then shows
//!   what the packets alone say.
//!
//! Each deck has a CDJ-3000 style **phase meter, type 2**: the master's
//! beats on an orange line and the deck's on its own, ticks moving past a
//! white centre line, red on the first beat of a bar.
//!
//! The waveforms themselves are drawn by `wave.rs`.
//!
//! `OPENDECK_LINK_DEMO=1` shows two demo decks playing `amplificate.mp3`
//! (or `OPENDECK_LINK_DEMO=<file>`), analysed here into the waveforms a
//! player would send: deck 1 the 3-band a CDJ-3000 has, deck 2 the blue a
//! CDJ-2000nexus has.  For layout work away from a network.

use super::ui::{cols, fit, font, key, key2, panel, unit, Frame, Groove, DIM, EDGE, PANEL, TEXT};
use super::wave;
use crate::prodj::{LinkState, PeerBeat, PeerPhase};
use crate::remotewave::{bands_from_media, fetch_meta, fetch_wave, RemoteInfos, RemoteWaves, WaveData};
use egui::{pos2, vec2, Align2, Color32, Rect, Rounding, Shape, Stroke, Ui};
use opendeck_dbserver::GridBeat;
use opendeck_link::prodj::{AbsPosition, PlayState, Status};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Each deck slot's colour (badge, phase-meter line).
const DECK_RGB: [Color32; 2] = [Color32::from_rgb(56, 168, 255), Color32::from_rgb(255, 104, 72)];
const MASTER_ORANGE: Color32 = Color32::from_rgb(255, 140, 0);
/// The deck's own line in the phase meter (blue, as on a CDJ-3000).
const DECK_BLUE: Color32 = Color32::from_rgb(40, 140, 255);
const RED: Color32 = Color32::from_rgb(232, 40, 40);
/// A loop's shade, behind the waveform, and its ends.
const LOOP_SHADE: Color32 = Color32::from_rgb(66, 48, 4);
const LOOP_EDGE: Color32 = Color32::from_rgb(255, 190, 0);
/// Columns kept for a track's overview.
const OVERVIEW_COLS: usize = 1200;

/// One player as the page draws it this frame.
pub(super) struct Deck {
    player:    u8,
    device:    String,
    playing:   bool,
    master:    bool,
    sync:      bool,
    on_air:    bool,
    /// 1.0 = ±0 %.
    pitch:     f32,
    /// The track's own tempo, unpitched.
    track_bpm: Option<f32>,
    loaded:    bool,
    /// The player says it is looping (its play state).
    looping:   bool,
    /// The loop, seconds: a CDJ-3000's from its status; others' worked out
    /// from the beat numbers they cycle through (to the beat).
    looped:    Option<(f64, f64)>,
    title:     Option<String>,
    artist:    Option<String>,
    key:       Option<String>,
    length_s:  Option<f64>,
    wave:      Option<Arc<WaveData>>,
    overview:  Option<Arc<wave::Overview>>,
    /// Playhead, seconds into the track.
    pos:       Option<f64>,
    /// Phase within the current beat (0..1) and that beat's place in the bar.
    phase:     Option<(f32, u8)>,
    /// Track data asked for and not (yet) in.
    waiting:   bool,
}

impl Deck {
    fn bpm(&self) -> Option<f32> { self.track_bpm.map(|b| b * self.pitch) }
}

/// What the page knows this frame.
pub(super) struct Scene {
    decks:        [Option<Deck>; 2],
    master:       Option<u8>,
    master_phase: Option<(f32, u8)>,
    me:           u8,
    players:      Vec<u8>,
}

pub(super) struct LinkView {
    waves:      RemoteWaves,
    infos:      RemoteInfos,
    /// The player each deck slot shows (None: the next one on the network).
    pinned:     [Option<u8>; 2],
    /// Seconds of real time across a waveform strip.
    pub(super) span_s: f32,
    /// TRACK DATA: ask the players' databases for titles and waveforms.
    pub(super) fetch:  bool,
    /// Per player: the drawn playhead (free-running, pulled to the packets).
    smooth:     HashMap<u8, (f64, Instant, u32)>,
    phases:     HashMap<u8, (PeerPhase, Instant)>,
    /// Per track, with the waveform it was made from.
    overviews:  HashMap<(u8, u8, u32), (usize, Arc<wave::Overview>)>,
    /// When each loaded track was first seen (how long to say "loading").
    seen:       HashMap<(u8, u8, u32), Instant>,
    /// Per looping player without loop fields: the beats seen cycling.
    loops:      HashMap<u8, LoopSeen>,
    /// Per player without position packets: where it is, beat by beat.
    clocks:     HashMap<u8, BeatClock>,
    demo:       Option<(Instant, DemoTrack)>,
}

/// Where a player that sends no position packets (CDJ-2000nexus, NXS2,
/// XDJs) is in its track, kept beat by beat:
/// - **its beat packets** say exactly when each beat starts: each moves the
///   playhead on to the next beat (round the loop when looping);
/// - between them it runs on at the player's pitch, but never past the end
///   of the beat it is in, so a player that stops (no more beats) can't be
///   drawn running on;
/// - **its status** says which beat it is in and whether it plays: it only
///   corrects the count after a jump (CUE, hot cue, search), once it has
///   disagreed for longer than a status takes to catch up; stopped, it
///   holds the playhead where it is (or at the beat a CUE jumped to).
///
/// Taking the status's beat number every frame instead (it trails the beat
/// packets by up to a status interval) pulled the playhead back and forth
/// by up to a beat.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct BeatClock {
    track:    u32,
    /// The beat it is in (1 = the grid's first).
    beat:     u32,
    /// When that beat started, link ms; None = not known yet.
    at:       Option<u64>,
    /// The last beat packet taken.
    last_pkt: u64,
    /// Stopped: how far through the beat it stopped (0..1).
    hold:     Option<f64>,
    /// Since when the status has named another beat.
    disagree: Option<u64>,
}

impl BeatClock {
    /// The playhead, seconds into the track, at link time `now`.
    fn update(&mut self, st: &Status, pkt: Option<PeerBeat>, grid: &[GridBeat], now: u64, lp: Option<(u32, u32)>) -> Option<f64> {
        let n = st.beat.filter(|n| *n > 0 && *n < 1 << 20)?;
        if grid.is_empty() { return None; }
        let idx = |b: u32| (b as usize).saturating_sub(1).min(grid.len() - 1);
        let start = |b: u32| grid[idx(b)].time_ms as f64;
        // A beat's length, ms of track.
        let len = |b: u32| {
            let i = idx(b);
            grid.get(i + 1).map_or(60_000.0 / grid[i].bpm.max(1.0) as f64, |g| g.time_ms as f64 - grid[i].time_ms as f64).max(1.0)
        };
        let pitch = (st.pitch as f64).max(0.01);
        if self.track != st.track.id || self.beat == 0 {
            // The latest beat packet is older than this status: not a new beat.
            *self = BeatClock { track: st.track.id, beat: n, hold: Some(0.0), last_pkt: pkt.map_or(0, |p| p.at_ms), ..Default::default() };
        }
        let moving = st.playing && !matches!(st.play, PlayState::Paused | PlayState::CuedPaused | PlayState::Searching
                                                     | PlayState::Ended | PlayState::NoTrack | PlayState::Loading);
        let next = |b: u32| match lp { Some((lo, hi)) if b >= hi => lo, _ => b + 1 };

        let frac_now = |c: &BeatClock| match (c.hold, c.at) {
            (Some(h), _) => h,
            (None, Some(at)) => ((now.saturating_sub(at)) as f64 * pitch / len(c.beat)).clamp(0.0, 0.999),
            (None, None) => 0.0,
        };
        if moving {
            // Playing again from a hold: run on from where it stopped.
            if let Some(h) = self.hold.take() { self.at = Some(now.saturating_sub((h * len(self.beat) / pitch) as u64)); }
        } else if self.hold.is_none() {
            // Stopped: hold where it is.
            self.hold = Some(frac_now(self));
        }
        // A new beat packet: the next beat starts now (two, if one was lost).
        if let Some(p) = pkt.filter(|p| p.at_ms > self.last_pkt) {
            self.last_pkt = p.at_ms;
            if moving {
                match self.at {
                    Some(at) if lp.is_none() => {
                        let k = ((p.at_ms.saturating_sub(at)) as f64 * pitch / len(self.beat)).round().clamp(1.0, 4.0) as u32;
                        self.beat += k;
                    }
                    Some(_) => self.beat = next(self.beat),
                    None => self.beat = n,
                }
                self.at = Some(p.at_ms);
                self.disagree = None;
            }
        }
        // The status names another beat.  Around a beat's start it trails or
        // leads the packets by up to a status interval: wait that out.
        // Longer, the count is off by one (a lost packet, or where it
        // started): fix the count, keep the phase.  Further off is a jump
        // (CUE, hot cue, search): go there.  Stopped, take it at once.
        if n == self.beat {
            self.disagree = None;
        } else {
            let since = *self.disagree.get_or_insert(now);
            if !moving || now.saturating_sub(since) > 400 {
                let off = n as i64 - self.beat as i64;
                if off.abs() == 1 {
                    // Off by one: the count, not the place in the beat.
                    let shift = (len(self.beat.min(n)) / pitch) as u64;
                    self.at = self.at.map(|at| if off > 0 { at + shift } else { at.saturating_sub(shift) });
                } else {
                    // A jump: to the start of that beat (a CUE's beat).
                    self.at = moving.then_some(now);
                    self.hold = (!moving).then_some(0.0);
                }
                self.beat = n;
                self.disagree = None;
            }
        }
        Some((start(self.beat) + frac_now(self) * len(self.beat)) / 1000.0)
    }
}

/// The beat numbers a looping player has gone through since it started
/// looping.  Once one goes backwards the loop has wrapped, and the lowest
/// and highest are its first and last beats.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LoopSeen { track: u32, lo: u32, hi: u32, last: u32, wrapped: bool }

impl LoopSeen {
    fn start(track: u32, n: u32) -> Self { LoopSeen { track, lo: n, hi: n, last: n, wrapped: false } }

    /// Take the status's beat number `n`.
    fn see(&mut self, track: u32, n: u32) {
        // Another track, or a beat outside what the loop could be (the
        // loop was moved, or a new one set): start over.
        if track != self.track || n < self.lo || n > self.hi + 1 { *self = LoopSeen::start(track, n); return; }
        if n < self.last { self.wrapped = true; }
        self.hi = self.hi.max(n);
        self.last = n;
    }

    /// The loop on the track's grid, seconds: from its first beat to the
    /// beat after its last.
    fn bounds(&self, grid: &[GridBeat]) -> Option<(f64, f64)> {
        if !self.wrapped || grid.is_empty() { return None; }
        let at = |b: u32| grid.get((b as usize).checked_sub(1)?).map(|g| g.time_ms as f64 / 1000.0);
        let start = at(self.lo)?;
        let end = at(self.hi + 1).or_else(|| {
            let g = grid.get((self.hi as usize).checked_sub(1)?)?;
            Some(g.time_ms as f64 / 1000.0 + 60.0 / g.bpm.max(1.0) as f64)
        })?;
        (end > start).then_some((start, end))
    }
}

impl LinkView {
    pub(super) fn new(span_s: f32, fetch: bool) -> Self {
        let demo = std::env::var("OPENDECK_LINK_DEMO").ok().filter(|v| !v.is_empty() && v != "0")
            .map(|v| (Instant::now(), demo_track(if v == "1" { "amplificate.mp3" } else { &v })));
        LinkView { waves: RemoteWaves::default(), infos: RemoteInfos::default(), pinned: [None; 2],
                   span_s: span_s.clamp(2.0, 32.0), fetch, smooth: HashMap::new(), phases: HashMap::new(), clocks: HashMap::new(),
                   overviews: HashMap::new(), seen: HashMap::new(), loops: HashMap::new(), demo }
    }

    /// Everything about the network the page needs this frame.
    fn gather(&mut self, link: Option<&LinkState>) -> Scene {
        if let Some((t0, track)) = &self.demo { return demo_scene(t0.elapsed().as_secs_f64(), track); }
        let Some(link) = link else {
            return Scene { decks: [None, None], master: None, master_phase: None, me: 0, players: Vec::new() };
        };
        let me = link.player();
        let statuses: HashMap<u8, Status> = link.peer_status.lock().map(|m| m.clone()).unwrap_or_default();
        let ips: HashMap<u8, Ipv4Addr> = link.peers.lock().map(|m| m.clone()).unwrap_or_default();
        let names: HashMap<u8, String> = link.peer_names.lock().map(|m| m.clone()).unwrap_or_default();
        let positions: HashMap<u8, (AbsPosition, Instant)> = link.positions.lock().map(|m| m.clone()).unwrap_or_default();
        let beats: HashMap<u8, PeerBeat> = link.peer_beats.lock().map(|m| m.clone()).unwrap_or_default();
        let now_ms = link.now_ms();

        let mut players: Vec<u8> = statuses.keys().copied().filter(|&p| p != me).collect();
        players.sort_unstable();

        // Phases first, every player once a frame (the free-runs need it).
        let mut phase_of: HashMap<u8, (f32, u8)> = HashMap::new();
        for (&p, b) in &beats {
            if p == me || b.bpm <= 0.0 { continue; }
            let playing = statuses.get(&p).map_or(false, |s| s.playing);
            let (pp, last) = self.phases.entry(p).or_insert_with(|| (PeerPhase::new(), Instant::now()));
            let dt = last.elapsed().as_secs_f64();
            *last = Instant::now();
            phase_of.insert(p, pp.advance(now_ms, b.at_ms, b.bpm, b.bib, playing, dt));
        }
        let master = statuses.values().find(|s| s.master).map(|s| s.player);
        let master_phase = master.and_then(|m| phase_of.get(&m).copied());

        // Which players the two slots show: a pinned one while it is there,
        // else the next on the network.
        let mut chosen: [Option<u8>; 2] = [None; 2];
        for k in 0..2 { chosen[k] = self.pinned[k].filter(|p| players.contains(p)); }
        for k in 0..2 {
            if chosen[k].is_none() { chosen[k] = players.iter().copied().find(|p| !chosen.contains(&Some(*p))); }
        }
        let mut decks: [Option<Deck>; 2] = [None, None];
        for k in 0..2 {
            let Some(p) = chosen[k] else { continue };
            let Some(st) = statuses.get(&p) else { continue };
            let src_ip = ips.get(&st.track.player).copied();
            let device = names.get(&p).cloned().unwrap_or_default();
            decks[k] = Some(self.deck(me, st, src_ip, device, positions.get(&p), beats.get(&p).copied(), phase_of.get(&p).copied(), now_ms));
        }
        Scene { decks, master, master_phase, me, players }
    }

    #[allow(clippy::too_many_arguments)]
    fn deck(&mut self, me: u8, st: &Status, src_ip: Option<Ipv4Addr>, device: String, abs: Option<&(AbsPosition, Instant)>,
            beat: Option<PeerBeat>, phase: Option<(f32, u8)>, now_ms: u64) -> Deck {
        let t = st.track;
        let loaded = st.track_loaded && t.id != 0;
        let key3 = (t.player, t.slot, t.id);
        // Track data: from the player whose media holds the track, metadata
        // first, then the grid and waveforms (one request at a time).
        let ip = src_ip.filter(|_| self.fetch && loaded && t.player != me && t.player != 0);
        let info = ip.and_then(|ip| self.infos.get(ip, me, t, None, fetch_meta));
        // A player that sends no 3-band (older than a CDJ-3000): its media's
        // own 3-band file, when rekordbox wrote one; the player's waveform
        // until then.
        let wave = match (ip, &info) { (Some(ip), Some(_)) => self.waves.get_then(ip, me, t, None, fetch_wave, bands_from_media), _ => None };
        if loaded { self.seen.entry(key3).or_insert_with(Instant::now); }
        if self.seen.len() > 64 { self.seen.clear(); }
        let waiting = ip.is_some() && (info.is_none() || wave.is_none())
            && self.seen.get(&key3).map_or(true, |s| s.elapsed() < Duration::from_secs(20));
        let meta = info.as_ref().map(|i| &i.meta);
        let length_s = meta.and_then(|m| m.duration).map(|d| d as f64)
            .or_else(|| wave.as_ref().and_then(|w| wave::seconds(w)));
        // (Made again when the waveform is replaced: the 3-band arriving.)
        let overview = wave.as_ref().and_then(|w| {
            let of = Arc::as_ptr(w) as usize;
            if let Some((_, o)) = self.overviews.get(&key3).filter(|(p, _)| *p == of) { return Some(Arc::clone(o)); }
            if self.overviews.len() > 16 { self.overviews.clear(); }
            let o = Arc::new(wave::overview(w, OVERVIEW_COLS)?);
            self.overviews.insert(key3, (of, Arc::clone(&o)));
            Some(o)
        });
        let grid: &[GridBeat] = wave.as_ref().map_or(&[], |w| w.beats.as_slice());
        // The loop: exact from a CDJ-3000's status; otherwise from the beat
        // numbers a looping player cycles through.
        let looping = matches!(st.play, PlayState::Looping | PlayState::EmergencyLoop);
        let looped = match (st.active_loop, looping, st.beat) {
            (Some(l), _, _) => Some((l.start_ms / 1000.0, l.end_ms / 1000.0)),
            (None, true, Some(n)) if n > 0 => {
                let seen = self.loops.entry(st.player).or_insert_with(|| LoopSeen::start(t.id, n));
                seen.see(t.id, n);
                seen.bounds(grid)
            }
            _ => { self.loops.remove(&st.player); None }
        };
        // A CDJ-3000's position packets while it sends them (eased: they
        // come in bursts over Wi-Fi); otherwise beat by beat (BeatClock).
        let pos = match abs_position(st, abs) {
            Some(target) => {
                self.clocks.remove(&st.player);
                Some(self.smooth(st.player, t.id, target, st.pitch as f64, st.playing, looped.filter(|_| looping)))
            }
            None => {
                let lp = self.loops.get(&st.player).filter(|s| looping && s.wrapped && s.track == t.id).map(|s| (s.lo, s.hi));
                if self.clocks.len() > 16 { self.clocks.clear(); }
                self.clocks.entry(st.player).or_default().update(st, beat, grid, now_ms, lp)
            }
        };
        Deck {
            player: st.player, device, playing: st.playing, master: st.master, sync: st.sync, on_air: st.on_air,
            pitch: st.pitch, track_bpm: st.bpm.filter(|_| loaded), loaded, looping, looped,
            title: meta.and_then(|m| m.title.clone()), artist: meta.and_then(|m| m.artist.clone()),
            key: meta.and_then(|m| m.key.clone()), length_s, wave, overview, pos, phase, waiting,
        }
    }

    /// The drawn playhead: runs on at the pitch, eases toward what the
    /// packets say, jumps when that is far off (a cue, a search).  Inside a
    /// loop it wraps round it, and the error is measured round it too, so
    /// the jump back to the loop's start is not eased through.
    fn smooth(&mut self, player: u8, id: u32, target: f64, pitch: f64, playing: bool, lp: Option<(f64, f64)>) -> f64 {
        let now = Instant::now();
        let lp = lp.filter(|(a, b)| b - a > 0.05);
        match self.smooth.get_mut(&player) {
            Some((est, at, tid)) if *tid == id => {
                let dt = now.duration_since(*at).as_secs_f64().min(0.25);
                *at = now;
                if playing { *est += dt * pitch; }
                let mut err = target - *est;
                if let Some((a, b)) = lp { let len = b - a; err = (err + len / 2.0).rem_euclid(len) - len / 2.0; }
                if err.abs() > 0.6 { *est = target; } else { *est += err * (1.0 - (-dt / 0.4).exp()); }
                if let Some((a, b)) = lp { if *est >= b { *est = a + (*est - a).rem_euclid(b - a); } }
                *est
            }
            _ => { self.smooth.insert(player, (target, now, id)); target }
        }
    }
}

/// Where a CDJ-3000 is in its track, seconds, from a fresh position packet
/// (run on at its pitch since).  None for players that send none.
fn abs_position(st: &Status, abs: Option<&(AbsPosition, Instant)>) -> Option<f64> {
    let (a, at) = abs.filter(|(_, at)| at.elapsed() < Duration::from_secs(1))?;
    let run = if st.playing { at.elapsed().as_secs_f64() * a.pitch as f64 } else { 0.0 };
    Some(a.playhead_ms as f64 / 1000.0 + run)
}

fn mmss(s: f64, tenths: bool) -> String {
    let s = s.max(0.0);
    let m = (s / 60.0).floor();
    if tenths { format!("{:02}:{:04.1}", m as u32, s - m * 60.0) } else { format!("{:02}:{:02}", m as u32, (s - m * 60.0).floor() as u32) }
}

// ── Drawing ───────────────────────────────────────────────────────────────────

/// A beat tick along both edges of `r` at `x`: longer and red on the bar.
fn tick(p: &egui::Painter, r: Rect, x: f32, bar: bool, u: f32) {
    let (col, len, w) = if bar { (RED, 1.5 * u, 2.0) } else { (Color32::from_gray(200), 0.8 * u, 1.5) };
    p.rect_filled(Rect::from_min_max(pos2(x - w * 0.5, r.top()), pos2(x + w * 0.5, r.top() + len)), 0.0, col);
    p.rect_filled(Rect::from_min_max(pos2(x - w * 0.5, r.bottom() - len), pos2(x + w * 0.5, r.bottom())), 0.0, col);
}

/// One deck's scrolling waveform across `r`; the playhead at the centre.
#[allow(clippy::too_many_arguments)]
fn draw_strip(p: &egui::Painter, r: Rect, d: Option<&Deck>, slot: usize, span_s: f32, master: bool, u: f32, ppp: f32) {
    p.rect_filled(r, Rounding::same(0.6 * u), Color32::from_rgb(5, 6, 8));
    let wp = p.with_clip_rect(r);
    let cx = r.center().x;
    let Some(d) = d else {
        p.text(r.center(), Align2::CENTER_CENTER, "waiting for a player on Pro DJ Link", font(2.0 * u), DIM);
        return;
    };
    // A faint centre line, under the waveform.
    wp.line_segment([pos2(r.left(), r.center().y), pos2(r.right(), r.center().y)], Stroke::new(1.0f32, Color32::from_gray(28)));
    // Track seconds per point: real time across the strip, at its pitch.
    let per_pt = span_s as f64 / r.width() as f64 * d.pitch.max(0.01) as f64;
    let x_of = |t: f64, pos: f64| cx + ((t - pos) / per_pt) as f32;
    match (&d.wave, d.pos) {
        (Some(w), Some(pos)) => {
            // The loop, shaded behind the waveform, its ends drawn over it.
            let lp = d.looped.map(|(a, b)| (x_of(a, pos), x_of(b, pos))).filter(|(xa, xb)| *xb > r.left() && *xa < r.right());
            if let Some((xa, xb)) = lp {
                wp.rect_filled(Rect::from_min_max(pos2(xa.max(r.left()), r.top()), pos2(xb.min(r.right()), r.bottom())), 0.0, LOOP_SHADE);
            }
            wave::scrolling(&wp, r, w, pos, per_pt, ppp);
            if let Some((xa, xb)) = lp {
                for x in [xa, xb] { wp.rect_filled(Rect::from_center_size(pos2(x, r.center().y), vec2(2.0, r.height())), 0.0, LOOP_EDGE); }
            }
            // Its beat grid.
            let reach = span_s as f64 * d.pitch as f64 * 0.6;
            for g in w.beats.iter().filter(|g| (g.time_ms as f64 / 1000.0 - pos).abs() < reach) {
                tick(&wp, r, x_of(g.time_ms as f64 / 1000.0, pos), g.beat_in_bar == 1, u);
            }
        }
        _ => {
            // No waveform: the deck's live beats, so its phase still shows.
            if let (Some(bpm), Some((ph, bib))) = (d.bpm(), d.phase) {
                let spacing = r.width() / span_s * 60.0 / bpm.max(1.0);
                for i in -64..=64i32 {
                    let x = cx + (i as f32 - ph) * spacing;
                    if x < r.left() || x > r.right() { continue; }
                    tick(&wp, r, x, (i + bib as i32 - 1).rem_euclid(4) == 0, u);
                }
            }
            let why = if !d.loaded { "no track loaded" } else if d.waiting { "loading track data…" } else { "no waveform (TRACK DATA off, or none from the player)" };
            p.text(r.center(), Align2::CENTER_CENTER, why, font(1.9 * u), DIM);
        }
    }
    // The playhead: a white line with a marker at the top.
    wp.rect_filled(Rect::from_min_max(pos2(cx - 1.0, r.top()), pos2(cx + 1.0, r.bottom())), 0.0, Color32::WHITE);
    wp.add(Shape::convex_polygon(vec![pos2(cx - 0.9 * u, r.top()), pos2(cx + 0.9 * u, r.top()), pos2(cx, r.top() + 1.1 * u)],
                                 Color32::WHITE, Stroke::NONE));
    // The deck's number, its colour, and MASTER.
    let badge = Rect::from_min_size(r.min + vec2(0.6 * u, 0.6 * u), vec2(4.4 * u, 4.4 * u));
    p.rect_filled(badge, Rounding::same(0.6 * u), DECK_RGB[slot]);
    p.text(badge.center(), Align2::CENTER_CENTER, d.player.to_string(), font(3.2 * u), Color32::BLACK);
    if master {
        let t = Rect::from_min_size(pos2(badge.right() + 0.6 * u, badge.top()), vec2(9.0 * u, 2.4 * u));
        p.rect_filled(t, Rounding::same(0.4 * u), MASTER_ORANGE);
        p.text(t.center(), Align2::CENTER_CENTER, "MASTER", font(1.6 * u), Color32::BLACK);
    }
    if let Some(bpm) = d.bpm() {
        p.text(pos2(r.right() - 1.0 * u, r.top() + 0.6 * u), Align2::RIGHT_TOP, format!("{bpm:.1}"), font(2.2 * u), TEXT);
    }
}

/// CDJ-3000 phase meter, type 2: the master's beats on an orange line above
/// the deck's on its own colour, both moving past a white centre line; red
/// through the line on the first beat of a bar.
fn draw_phase(p: &egui::Painter, r: Rect, deck: Option<(f32, u8)>, master: Option<(f32, u8)>, is_master: bool, has_master: bool,
              col: Color32, u: f32) {
    p.rect_filled(r, Rounding::same(0.5 * u), Color32::from_rgb(6, 7, 9));
    if is_master {
        let t = Rect::from_center_size(r.center(), vec2((r.width() * 0.5).min(24.0 * u), r.height() * 0.6));
        p.rect_filled(t, Rounding::same(0.4 * u), MASTER_ORANGE);
        p.text(t.center(), Align2::CENTER_CENTER, "MASTER PLAYER", font(1.9 * u), Color32::BLACK);
        return;
    }
    let beat_px = r.width() / 10.0;
    let cx = r.center().x;
    let rows = [(r.top() + r.height() * 0.32, master, MASTER_ORANGE), (r.top() + r.height() * 0.74, deck, col)];
    for (y, phase, line) in rows {
        p.line_segment([pos2(r.left() + 0.5 * u, y), pos2(r.right() - 0.5 * u, y)], Stroke::new(0.5 * u, line));
        let Some((ph, bib)) = phase else { continue };
        for i in -6..=6i32 {
            let x = cx + (i as f32 - ph) * beat_px;
            if x < r.left() || x > r.right() { continue; }
            if (i + bib.max(1) as i32 - 1).rem_euclid(4) == 0 {
                p.line_segment([pos2(x, y - 1.5 * u), pos2(x, y + 1.5 * u)], Stroke::new(0.3 * u, RED));
            } else {
                p.line_segment([pos2(x, y - 1.4 * u), pos2(x, y - 0.2 * u)], Stroke::new(0.3 * u, TEXT));
            }
        }
    }
    if !has_master {
        p.text(pos2(r.left() + 1.0 * u, r.top() + r.height() * 0.32), Align2::LEFT_CENTER, "NO MASTER", font(1.5 * u), DIM);
    }
    p.line_segment([pos2(cx, r.top() + 0.4 * u), pos2(cx, r.bottom() - 0.4 * u)], Stroke::new(0.35 * u, TEXT));
}

/// A small flag pill; returns its right edge.
fn pill(p: &egui::Painter, x: f32, y: f32, label: &str, on: bool, col: Color32, u: f32) -> f32 {
    let w = (label.chars().count() as f32 * 1.0 + 1.6) * u;
    let r = Rect::from_min_size(pos2(x, y), vec2(w, 2.6 * u));
    p.rect(r, Rounding::same(1.3 * u), if on { col } else { Color32::from_rgb(20, 22, 26) }, Stroke::new(1.0f32, if on { col } else { EDGE }));
    p.text(r.center(), Align2::CENTER_CENTER, label, font(1.5 * u), if on { Color32::BLACK } else { Color32::from_gray(70) });
    r.right() + 0.6 * u
}

/// One deck's track and readouts.  Returns whether its number was pressed
/// (to show the next player in this slot).
#[allow(clippy::too_many_arguments)]
fn draw_panel(p: &egui::Painter, fr: &Frame, r: Rect, d: Option<&Deck>, slot: usize, master_phase: Option<(f32, u8)>, has_master: bool, u: f32,
              ppp: f32) -> bool {
    panel(p, r, PANEL, EDGE);
    let inner = r.shrink(1.0 * u);
    let col = DECK_RGB[slot];
    let head = Rect::from_min_size(inner.min, vec2(inner.width(), 6.4 * u));
    let badge = Rect::from_min_size(head.min, vec2(6.4 * u, 6.4 * u));
    p.rect_filled(badge, Rounding::same(0.8 * u), col);
    let Some(d) = d else {
        p.text(badge.center(), Align2::CENTER_CENTER, "–", font(3.6 * u), Color32::BLACK);
        p.text(pos2(badge.right() + 1.2 * u, badge.center().y), Align2::LEFT_CENTER, "No player", font(2.4 * u), DIM);
        return fr.pressed(badge);
    };
    p.text(badge.center(), Align2::CENTER_CENTER, d.player.to_string(), font(4.2 * u), Color32::BLACK);
    let tx = badge.right() + 1.2 * u;
    let key_w = 8.0 * u;
    let text_w = inner.right() - key_w - 1.0 * u - tx;
    let title = d.title.clone().unwrap_or_else(|| if d.loaded { "—".into() } else { "No track".into() });
    p.text(pos2(tx, head.top() + 0.2 * u), Align2::LEFT_TOP, fit(&title, text_w, 2.6 * u), font(2.6 * u), TEXT);
    p.text(pos2(tx, head.top() + 3.6 * u), Align2::LEFT_TOP, fit(d.artist.as_deref().unwrap_or(""), text_w, 2.0 * u), font(2.0 * u), DIM);
    let kr = Rect::from_min_size(pos2(inner.right() - key_w, head.top() + 0.6 * u), vec2(key_w, 4.6 * u));
    p.rect(kr, Rounding::same(0.6 * u), Color32::from_rgb(16, 18, 22), Stroke::new(1.0f32, EDGE));
    p.text(pos2(kr.center().x, kr.top() + 1.2 * u), Align2::CENTER_CENTER, "KEY", font(1.3 * u), DIM);
    p.text(pos2(kr.center().x, kr.top() + 3.2 * u), Align2::CENTER_CENTER, d.key.as_deref().unwrap_or("—"), font(2.1 * u), TEXT);

    // Flags.
    let fy = head.bottom() + 0.8 * u;
    let mut x = inner.left();
    x = pill(p, x, fy, if d.playing { "PLAY" } else { "PAUSE" }, d.playing, Color32::from_rgb(80, 214, 96), u);
    x = pill(p, x, fy, "MASTER", d.master, MASTER_ORANGE, u);
    x = pill(p, x, fy, "SYNC", d.sync, Color32::from_rgb(56, 168, 255), u);
    x = pill(p, x, fy, "ON AIR", d.on_air, RED, u);
    x = pill(p, x, fy, "LOOP", d.looping, Color32::from_rgb(255, 196, 0), u);
    if !d.device.is_empty() {
        p.text(pos2(inner.right(), fy + 1.3 * u), Align2::RIGHT_CENTER, fit(&d.device, inner.right() - x, 1.6 * u), font(1.6 * u), DIM);
    }

    // Readouts: TIME, REMAIN, BPM with the pitch.
    let ro = Rect::from_min_size(pos2(inner.left(), fy + 3.4 * u), vec2(inner.width(), 7.6 * u));
    let [tc, rc, bc]: [Rect; 3] = cols(ro, 3, 0.8 * u).try_into().unwrap();
    for c in [tc, rc, bc] { p.rect_filled(c, Rounding::same(0.5 * u), Color32::from_rgb(14, 15, 18)); }
    let (cap, big) = (1.4 * u, 3.6 * u);
    p.text(pos2(tc.left() + 0.8 * u, tc.top() + 0.5 * u), Align2::LEFT_TOP, "TIME", font(cap), DIM);
    p.text(pos2(tc.right() - 0.8 * u, tc.bottom() - 0.4 * u), Align2::RIGHT_BOTTOM, d.pos.map_or("--:--.-".into(), |s| mmss(s, true)), font(big), TEXT);
    p.text(pos2(rc.left() + 0.8 * u, rc.top() + 0.5 * u), Align2::LEFT_TOP, "REMAIN", font(cap), DIM);
    let remain = match (d.pos, d.length_s) { (Some(s), Some(l)) => format!("-{}", mmss(l - s, true)), _ => "--:--.-".into() };
    p.text(pos2(rc.right() - 0.8 * u, rc.bottom() - 0.4 * u), Align2::RIGHT_BOTTOM, remain, font(big), TEXT);
    p.text(pos2(bc.left() + 0.8 * u, bc.top() + 0.5 * u), Align2::LEFT_TOP, "BPM", font(cap), DIM);
    let pct = (d.pitch - 1.0) * 100.0;
    p.text(pos2(bc.left() + 0.8 * u, bc.bottom() - 0.4 * u), Align2::LEFT_BOTTOM, format!("{pct:+.2}%"), font(1.7 * u), if pct.abs() > 0.005 { TEXT } else { DIM });
    p.text(pos2(bc.right() - 0.8 * u, bc.bottom() - 0.4 * u), Align2::RIGHT_BOTTOM, d.bpm().map_or("--.-".into(), |b| format!("{b:.1}")), font(big), TEXT);

    // Phase meter, type 2.
    let pm = Rect::from_min_size(pos2(inner.left(), ro.bottom() + 0.8 * u), vec2(inner.width(), 5.6 * u));
    draw_phase(p, pm, d.phase, master_phase, d.master, has_master, DECK_BLUE, u);

    // Overview: the whole track, played part dimmed, the playhead.  At the
    // panel's foot, no taller than a player's own.
    let ov = Rect::from_min_max(pos2(inner.left(), (pm.bottom() + 0.8 * u).max(inner.bottom() - 10.0 * u)), inner.max);
    if ov.height() > 2.0 * u {
        p.rect_filled(ov, Rounding::same(0.5 * u), Color32::from_rgb(5, 6, 8));
        match (&d.overview, d.length_s) {
            (Some(o), Some(len)) if !o.cells.is_empty() && len > 0.0 => {
                let played = d.pos.map_or(0.0, |s| (s / len).clamp(0.0, 1.0)) as f32;
                let wr = ov.shrink2(vec2(0.4 * u, 0.3 * u));
                if let Some((a, b)) = d.looped {
                    let (xa, xb) = (wr.left() + (a / len) as f32 * wr.width(), wr.left() + (b / len) as f32 * wr.width());
                    p.rect_filled(Rect::from_min_max(pos2(xa, ov.top()), pos2(xb.max(xa + 1.5), ov.bottom())), 0.0, LOOP_SHADE);
                    p.rect_filled(Rect::from_min_max(pos2(xa, ov.top()), pos2(xb.max(xa + 1.5), ov.top() + 0.4 * u)), 0.0, LOOP_EDGE);
                }
                wave::draw_overview(p, wr, o, played, ppp);
                let xp = wr.left() + played * wr.width();
                p.rect_filled(Rect::from_min_max(pos2(xp - 1.0, ov.top()), pos2(xp + 1.0, ov.bottom())), 0.0, Color32::WHITE);
            }
            _ => {
                let why = if !d.loaded { "" } else if d.waiting { "loading…" } else { "no overview" };
                p.text(ov.center(), Align2::CENTER_CENTER, why, font(1.6 * u), DIM);
            }
        }
    }
    fr.pressed(badge)
}

impl Groove {
    /// The LINK page over `r`.
    pub(super) fn link_page(&mut self, ui: &Ui, fr: &Frame, r: Rect) {
        let p = ui.painter().clone();
        let (u, landscape) = unit(r);
        let m = 1.4 * u;
        let inner = r.shrink(m);
        let link = self.link.clone();
        let scene = self.linkview.gather(link.as_deref());
        let ppp = ui.ctx().pixels_per_point();

        let bar = Rect::from_min_max(pos2(inner.left(), inner.bottom() - 6.0 * u), inner.max);
        let body = Rect::from_min_max(inner.min, pos2(inner.right(), bar.top() - m));
        let waves_h = body.height() * if landscape { 0.55 } else { 0.38 };
        let strip_h = (waves_h - 0.6 * u) / 2.0;
        let span = self.linkview.span_s;
        // No player's status yet: say what the app does hear.
        let idle = if scene.players.is_empty() && self.linkview.demo.is_none() { no_status_lines(link.as_deref()) } else { Default::default() };
        for k in 0..2 {
            let sr = Rect::from_min_size(pos2(body.left(), body.top() + k as f32 * (strip_h + 0.6 * u)), vec2(body.width(), strip_h));
            let d = scene.decks[k].as_ref();
            draw_strip(&p, sr, d, k, span, d.map_or(false, |d| d.master), u, ppp);
            if k == 1 && d.is_none() && !idle.1.is_empty() {
                p.text(pos2(sr.center().x, sr.center().y + 3.0 * u), Align2::CENTER_TOP, &idle.1, font(1.8 * u), DIM);
            }
        }
        let panels = Rect::from_min_max(pos2(body.left(), body.top() + waves_h + m), body.max);
        let pr: Vec<Rect> = if landscape { cols(panels, 2, m) } else {
            let h = (panels.height() - m) / 2.0;
            vec![Rect::from_min_size(panels.min, vec2(panels.width(), h)), Rect::from_min_size(pos2(panels.left(), panels.top() + h + m), vec2(panels.width(), h))]
        };
        let mut cycle = [false; 2];
        for k in 0..2 {
            cycle[k] = draw_panel(&p, fr, pr[k], scene.decks[k].as_ref(), k, scene.master_phase, scene.master.is_some(), u, ppp);
        }

        // Bottom bar: zoom, TRACK DATA, what the network looks like.
        let [zo, zi, td]: [Rect; 3] = cols(Rect::from_min_size(bar.min, vec2((bar.width() * 0.42).min(48.0 * u), bar.height())), 3, 0.8 * u)
            .try_into().unwrap();
        key(&p, zo, "ZOOM −", false, 1.9 * u);
        key(&p, zi, "ZOOM +", false, 1.9 * u);
        key2(&p, td, "TRACK DATA", if self.linkview.fetch { "ON" } else { "OFF" }, self.linkview.fetch, u);
        let status = if self.linkview.demo.is_some() {
            "DEMO — made-up decks (OPENDECK_LINK_DEMO)".to_string()
        } else if scene.players.is_empty() {
            idle.0.clone()
        } else {
            let list: Vec<String> = scene.players.iter().map(|p| p.to_string()).collect();
            format!("LINK · players {} · master {} · this app is player {} · tap a deck number to switch",
                    list.join(" "), scene.master.map_or("—".to_string(), |m| m.to_string()), scene.me)
        };
        p.text(pos2(td.right() + 1.6 * u, bar.center().y), Align2::LEFT_CENTER, fit(&status, bar.right() - td.right() - 2.0 * u, 1.8 * u),
               font(1.8 * u), DIM);

        if fr.pressed(zo) { self.linkview.span_s = (self.linkview.span_s * 1.5).min(32.0); self.mark_dirty(); }
        if fr.pressed(zi) { self.linkview.span_s = (self.linkview.span_s / 1.5).max(2.0); self.mark_dirty(); }
        if fr.pressed(td) { self.linkview.fetch = !self.linkview.fetch; self.mark_dirty(); }
        // A deck's number shows the next player on the network in that slot.
        for k in 0..2 {
            if !cycle[k] || scene.players.is_empty() { continue; }
            let cur = scene.decks[k].as_ref().map(|d| d.player);
            let other = scene.decks[1 - k].as_ref().map(|d| d.player);
            let mut options: Vec<u8> = scene.players.iter().copied().filter(|p| Some(*p) != other).collect();
            options.sort_unstable();
            let next = match cur.and_then(|c| options.iter().position(|p| *p == c)) {
                Some(i) => options[(i + 1) % options.len()],
                None => options[0],
            };
            self.linkview.pinned[k] = Some(next);
        }
    }
}

/// While no player has sent us its status: the bottom line, and what this
/// app does hear (lines for the empty waveform strip), so a network
/// problem can be told from no players at all.
fn no_status_lines(link: Option<&LinkState>) -> (String, String) {
    let Some(link) = link else { return ("Pro DJ Link is off".into(), String::new()) };
    let list = |mut v: Vec<u8>| { v.sort_unstable(); v.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(" ") };
    let heard: Vec<u8> = link.peers.lock().map(|m| m.keys().copied().collect()).unwrap_or_default();
    let beats: Vec<u8> = link.peer_beats.lock().map(|m| m.keys().copied().collect()).unwrap_or_default();
    let own = link.own_addr.lock().map(|s| s.clone()).unwrap_or_default();
    let err = link.announce_error.lock().ok().and_then(|e| e.clone());
    if heard.is_empty() && beats.is_empty() {
        return ("No players heard on Pro DJ Link — connect to the decks' network".into(), format!("This app: {own}"));
    }
    let mut d = format!("Hearing players {} (beats from {}), but none has sent this app its status yet.\nThis app is player {}, on {own}.",
                        list(heard), if beats.is_empty() { "none".into() } else { list(beats) }, link.player());
    if let Some(e) = err { d += &format!("\nIts announce broadcast fails ({e}); it announces to each player directly instead."); }
    ("Waiting for the players' status".into(), d)
}

// ── Demo ─────────────────────────────────────────────────────────────────────

/// The track the demo decks play, analysed once at start.
pub(super) struct DemoTrack {
    waves:     [Arc<WaveData>; 2],
    overviews: [Option<Arc<wave::Overview>>; 2],
    title:     String,
    artist:    String,
    key:       String,
    bpm:       f32,
    len_s:     f64,
}

/// Analyse `path` as a player would have it: deck 1 gets its 3-band
/// detail (as a CDJ-3000 sends), deck 2 its blue detail (as a CDJ-2000
/// nexus sends).  A made-up waveform if the file can't be read.
fn demo_track(path: &str) -> DemoTrack {
    let t0 = Instant::now();
    let made = |waves: [WaveData; 2], title: String, artist: String, key: String, bpm: f32| {
        let len_s = wave::seconds(&waves[0]).unwrap_or(240.0);
        let waves = waves.map(Arc::new);
        let overviews = [0, 1].map(|k| wave::overview(&waves[k], OVERVIEW_COLS).map(Arc::new));
        DemoTrack { waves, overviews, title, artist, key, bpm, len_s }
    };
    match opendeck_mediaserver::analyze(std::path::Path::new(path)) {
        Ok(a) if !a.beats.is_empty() && !a.band_detail.is_empty() && !a.detail.is_empty() => {
            let beats: Vec<GridBeat> = a.beats.iter().map(|&(bib, bpm, ms)| GridBeat { beat_in_bar: bib, bpm, time_ms: ms }).collect();
            let bands = a.band_detail.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect();
            let three = WaveData { bytes: Vec::new(), beats: beats.clone(), bands, rgb: Vec::new() };
            let blue = WaveData { bytes: a.detail.clone(), beats, bands: Vec::new(), rgb: Vec::new() };
            log::info!("LINK demo: {path} analysed in {:.1} s ({:.1} BPM)", t0.elapsed().as_secs_f32(), a.bpm);
            let name = std::path::Path::new(path).file_stem().map_or("Demo".into(), |s| s.to_string_lossy().into_owned());
            made([three, blue], if a.title.is_empty() { name } else { a.title }, a.artist,
                 if a.key.is_empty() { "—".into() } else { a.key }, a.bpm)
        }
        other => {
            if let Err(e) = other { log::info!("LINK demo: {path}: {e:#}; made-up waveforms instead"); }
            made([demo_wave(126.0, 0), demo_wave(126.0, 1)], "Demo Track".into(), "Demo Artist".into(), "8A".into(), 126.0)
        }
    }
}

/// Where `pos` falls in a grid: the fraction through its beat, and that
/// beat's number in the bar.
fn grid_phase(beats: &[GridBeat], pos: f64) -> Option<(f32, u8)> {
    let ms = pos * 1000.0;
    let i = beats.partition_point(|g| (g.time_ms as f64) <= ms).checked_sub(1)?;
    let (a, b) = (beats[i].time_ms as f64, beats.get(i + 1).map_or(beats[i].time_ms as f64 + 60_000.0 / beats[i].bpm.max(1.0) as f64, |g| g.time_ms as f64));
    Some((((ms - a) / (b - a).max(1.0)).clamp(0.0, 0.999) as f32, beats[i].beat_in_bar))
}

/// A made-up four-minute track's waveform and grid at `bpm`.
fn demo_wave(bpm: f64, seed: u32) -> WaveData {
    use wave::PER_S;
    let secs = 240.0;
    let n = (secs * PER_S) as usize;
    let beat_s = 60.0 / bpm;
    let rgb = (0..n).map(|i| {
        let t = i as f64 / PER_S;
        let ph = (t / beat_s).fract();
        let bar = ((t / beat_s / 16.0).floor() as u32 + seed) % 4;
        let kick = (-ph * 7.0).exp();
        let hat = if (ph - 0.5).abs() < 0.08 { 0.45 } else { 0.0 };
        let bed = 0.25 + 0.1 * ((t * 1.3).sin().abs());
        let breakdown = bar == 3;
        let h = if breakdown { bed * 0.8 } else { (kick * 0.95).max(hat).max(bed) };
        let (r, g, b) = if breakdown { (2, 4, 7) } else if kick > 0.5 { (7, 2, 1) } else { (3, 5, 7) };
        [r, g, b, (h * 31.0).round().min(31.0) as u8]
    }).collect();
    let beats = (0..(secs / beat_s) as u32).map(|k| GridBeat { beat_in_bar: (k % 4 + 1) as u8, bpm: bpm as f32, time_ms: (k as f64 * beat_s * 1000.0) as u32 }).collect();
    WaveData { bytes: Vec::new(), beats, bands: Vec::new(), rgb }
}

fn demo_scene(t: f64, tr: &DemoTrack) -> Scene {
    // Deck 1 the master, a third of the way in, in 3-band colour.  Deck 2
    // synced to it in blue, a little behind its beat so the phase meter
    // has something to show, looping 8 beats to show LOOP and its region.
    let len = tr.len_s.max(10.0);
    let mk = |k: usize, player: u8, start: f64, master: bool, lp: Option<(f64, f64)>| {
        let pos = match lp {
            Some((a, b)) => a + (start - a + t).rem_euclid(b - a),
            None => (start + t).rem_euclid(len - 1.0),
        };
        let w = &tr.waves[k];
        Deck {
            player, device: if k == 0 { "DEMO (3-band)".into() } else { "DEMO (blue, as a CDJ-2000nexus)".into() },
            playing: true, master, sync: !master, on_air: k == 0, pitch: 1.0, track_bpm: Some(tr.bpm), loaded: true,
            looping: lp.is_some(), looped: lp, title: Some(tr.title.clone()), artist: Some(tr.artist.clone()), key: Some(tr.key.clone()),
            length_s: Some(len), wave: Some(Arc::clone(w)), overview: tr.overviews[k].clone(), pos: Some(pos),
            phase: grid_phase(&w.beats, pos), waiting: false,
        }
    };
    let beats = &tr.waves[1].beats;
    let at = |frac: f64| beats.iter().position(|g| g.time_ms as f64 / 1000.0 >= len * frac && g.beat_in_bar == 1);
    let loop_b = at(0.6).and_then(|i| Some((beats[i].time_ms as f64 / 1000.0, beats.get(i + 8)?.time_ms as f64 / 1000.0)));
    let a = mk(0, 1, len * 0.3, true, None);
    let b = mk(1, 2, loop_b.map_or(len * 0.6, |l| l.0) + 0.06, false, loop_b);
    let master_phase = a.phase;
    Scene { decks: [Some(a), Some(b)], master: Some(1), master_phase, me: 4, players: vec![1, 2] }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A player's status, as the protocol crate builds and parses it.
    fn status(beat: Option<u32>, playing: bool, pitch: f32) -> Status {
        use opendeck_link::prodj::{ProDjLink, StatusFields};
        let b = ProDjLink::new(2).build_status(&StatusFields {
            track: None, serving: false, playing, track_loaded: true, master: false, sync: false, on_air: false, pitch,
            bpm: Some(120.0), beat, beat_in_bar: Some(1), handoff_to: None, counter: 1, sync_counter: 0,
        });
        ProDjLink::parse_status(&b).expect("a status we built parses")
    }

    fn grid(bpm: f32, n: u32) -> Vec<GridBeat> {
        (0..n).map(|k| GridBeat { beat_in_bar: (k % 4 + 1) as u8, bpm, time_ms: (k as f32 * 60_000.0 / bpm) as u32 + 100 }).collect()
    }

    /// Beat `k`'s time on [`grid`] at 120 BPM, seconds.
    fn beat_s(k: u32) -> f64 { 0.1 + (k - 1) as f64 * 0.5 }
    fn pkt(ms: u64) -> Option<PeerBeat> { Some(PeerBeat { at_ms: ms, bib: 1, bpm: 120.0 }) }

    /// A player without position packets, frame by frame: its beat packets
    /// move the playhead on a beat; the status trailing them doesn't pull
    /// it back; with no next beat it waits at the beat's end; paused it
    /// holds; a CUE takes it straight to the cue's beat.
    #[test]
    fn a_nexus_is_followed_beat_by_beat() {
        let g = grid(120.0, 64);
        let play = |n| status(Some(n), true, 1.0);
        let mut c = BeatClock::default();
        c.update(&play(8), None, &g, 9_900, None);
        let p = c.update(&play(8), pkt(10_000), &g, 10_000, None).unwrap();
        assert!((p - beat_s(9)).abs() < 1e-6, "the packet starts beat 9: {p}");
        let p = c.update(&play(8), pkt(10_000), &g, 10_250, None).unwrap();
        assert!((p - (beat_s(9) + 0.25)).abs() < 1e-3, "on through beat 9 while the status trails: {p}");
        let p = c.update(&play(9), pkt(10_000), &g, 10_300, None).unwrap();
        assert!((p - (beat_s(9) + 0.3)).abs() < 1e-3, "no jump when it catches up: {p}");
        let p = c.update(&play(9), pkt(10_000), &g, 11_400, None).unwrap();
        assert!(p < beat_s(10) && p > beat_s(10) - 0.01, "no next beat: waits at the end of this one: {p}");
        let paused = status(Some(9), false, 1.0);
        let p0 = c.update(&paused, pkt(10_000), &g, 11_500, None).unwrap();
        assert_eq!(p0, c.update(&paused, pkt(10_000), &g, 13_000, None).unwrap(), "paused: held");
        let p = c.update(&status(Some(1), false, 1.0), pkt(10_000), &g, 13_050, None).unwrap();
        assert!((p - beat_s(1)).abs() < 1e-6, "CUE: at the cue's beat at once: {p}");
        assert!(c.update(&play(9), None, &[], 14_000, None).is_none(), "no grid: no position");
    }

    /// Resuming runs on from where it stopped; a jump while playing (hot
    /// cue) is taken once the status has said so for longer than it takes
    /// to catch up; a loop's last beat is followed by its first.
    #[test]
    fn a_nexus_resumes_where_it_stopped_follows_jumps_and_loops() {
        let g = grid(120.0, 64);
        let mut c = BeatClock::default();
        c.update(&status(Some(5), true, 1.0), pkt(1_000), &g, 1_050, None);
        c.update(&status(Some(5), true, 1.0), pkt(1_500), &g, 1_500, None);
        c.update(&status(Some(6), false, 1.0), pkt(1_500), &g, 1_600, None);
        let p = c.update(&status(Some(6), false, 1.0), pkt(1_500), &g, 5_000, None).unwrap();
        assert!((p - (beat_s(6) + 0.1)).abs() < 1e-3, "stopped a fifth into beat 6: {p}");
        let p = c.update(&status(Some(6), true, 1.0), pkt(1_500), &g, 5_200, None).unwrap();
        assert!((p - (beat_s(6) + 0.1)).abs() < 1e-3, "plays on from there: {p}");
        let p = c.update(&status(Some(6), true, 1.0), pkt(5_500), &g, 5_500, None).unwrap();
        assert!((p - beat_s(7)).abs() < 1e-3, "its next beat: {p}");
        c.update(&status(Some(33), true, 1.0), pkt(5_500), &g, 5_600, None);
        let p = c.update(&status(Some(33), true, 1.0), pkt(5_500), &g, 5_700, None).unwrap();
        assert!(p < beat_s(8), "not yet: the status might be catching up: {p}");
        let p = c.update(&status(Some(33), true, 1.0), pkt(5_500), &g, 6_050, None).unwrap();
        assert!((p - beat_s(33)).abs() < 1e-3, "the hot cue: {p}");

        let mut c = BeatClock::default();
        c.update(&status(Some(36), true, 1.0), None, &g, 0, Some((33, 36)));
        let p = c.update(&status(Some(36), true, 1.0), pkt(400), &g, 400, Some((33, 36))).unwrap();
        assert!((p - beat_s(33)).abs() < 1e-6, "round the loop: {p}");
    }

    /// A nexus looping beats 33–36 reports 33, 34, 35, 36, 33 …: once it
    /// wraps, the loop is beat 33's time to beat 37's.
    #[test]
    fn a_loop_is_found_from_the_beats_a_player_cycles_through() {
        let g = grid(120.0, 64);   // beat k at 0.1 + (k-1)·0.5 s
        let mut s = LoopSeen::start(7, 33);
        for n in [34, 35, 36] { s.see(7, n); }
        assert_eq!(s.bounds(&g), None, "not wrapped yet");
        s.see(7, 33);
        let (a, b) = s.bounds(&g).unwrap();
        assert!((a - 16.1).abs() < 1e-9 && (b - 18.1).abs() < 1e-9, "{a}..{b}");
        // Moved (beat jump): starts over.
        s.see(7, 49);
        assert_eq!(s.bounds(&g), None);
        // Another track: starts over.
        s.see(7, 50); s.see(7, 49);
        assert!(s.bounds(&g).is_some());
        s.see(8, 49);
        assert_eq!(s.bounds(&g), None);
    }

    #[test]
    fn the_playhead_wraps_round_a_loop() {
        let mut v = LinkView::new(8.0, false);
        v.smooth(2, 1, 17.9, 1.0, true, Some((16.1, 18.1)));
        std::thread::sleep(Duration::from_millis(250));
        // The packets now say it is back near the loop's start.
        let p = v.smooth(2, 1, 16.15, 1.0, true, Some((16.1, 18.1)));
        assert!((16.1..18.1).contains(&p), "inside the loop: {p}");
        assert!(p < 16.5, "not eased back through the whole loop: {p}");
    }

    #[test]
    fn a_cdj3000_position_packet_wins() {
        let st = status(Some(9), false, 1.0);
        let a = AbsPosition { player: 2, track_len_s: 300, playhead_ms: 61_500, pitch: 1.0, bpm: Some(120.0) };
        assert!((abs_position(&st, Some(&(a, Instant::now()))).unwrap() - 61.5).abs() < 0.01);
        assert!(abs_position(&st, None).is_none());
    }

    #[test]
    fn times_and_grid_phase_read_right() {
        assert_eq!(mmss(75.25, true), "01:15.2");
        assert_eq!(mmss(75.9, false), "01:15");
        let g = grid(120.0, 8);   // beat k at 0.1 + (k-1)·0.5 s
        let (f, bib) = grid_phase(&g, 0.1 + 2.0 * 0.5 + 0.125).unwrap();
        assert!((f - 0.25).abs() < 1e-3 && bib == 3, "{f} {bib}");
        assert!(grid_phase(&g, 0.05).is_none(), "before the first beat");
    }
}
