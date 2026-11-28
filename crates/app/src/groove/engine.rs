//! The real-time half of GROOVE: the X-PAD drum voices, the clip launcher and
//! the browser's preview voice, rendered inside the output callback right
//! after the deck's own audio.
//!
//! The rules of the RT path (AUDIO_ENGINE.md) hold here too: no allocation,
//! no locks, no I/O, no logging.  The UI talks to the engine through an rtrb
//! command ring and a handful of atomics ([`Shared`]); clips are `Arc`s that
//! are never dropped here for the last time: a clip the engine lets go of is
//! handed back to the UI on the `trash` ring, which frees it off the RT
//! thread.
//!
//! **The beat clock.**  The engine keeps its own beat counter, advanced by
//! the tempo every frame, so every launch, stop and roll lands sample-exactly
//! on the grid.  The UI keeps it on the network's beat (Pro DJ Link master,
//! or the deck) with small phase corrections, see `clock.rs`.  Beat 0, 4, 8,
//! … are downbeats.
//!
//! **Clips** come in two kinds, as in a DAW's clip view:
//! - *synced* (WARP on): the read position is a pure function of the clock
//!   (`(beat − start) mod length`), so the clip can never drift.  A tempo
//!   away from the buffer's own speeds it up or slows it down (re-pitch);
//!   KEY-LOCK clips are buffers the UI has already time-stretched to the
//!   current tempo (`warp.rs`), so they play at (almost) their own speed.
//! - *free* (WARP off): plays at its own speed (× a transpose rate) from a
//!   cursor, whatever the tempo — one-shots, effects, vocal shots.
//!
//! Either kind loops or plays once (LOOP), at its own gain, and launches in
//! TRIGGER, GATE or TOGGLE mode.

use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Columns (tracks) and rows (scenes) of the clip grid.
pub const TRACKS: usize = 8;
pub const SCENES: usize = 8;
/// X-PAD sounds (see `drums::NAMES`).
pub const PADS: usize = 4;
/// Simultaneous drum voices.  Each pad chokes its own previous hit, so even a
/// 1/16 roll on all four pads needs about eight.
const VOICES: usize = 16;
/// Quantised single hits waiting for their grid line.
const PENDING: usize = 16;
/// Fade for starts and stops that are not on a clip's own first sample, and
/// the crossfade when a playing clip's settings change.
const FADE_S: f32 = 0.004;
/// A launch pressed this late after its boundary still starts "on" it, at
/// the offset it would have reached: the press feels on time.
const GRACE_BEATS: f64 = 0.12;
/// `track_state` code: no clip.
pub const NONE: u32 = 0xFF;
/// `track_state` queued code: a stop is queued.
pub const STOP: u32 = 0xFE;

/// How a clip answers its pad.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Launch {
    /// Every press (re)starts it.
    Trigger,
    /// It plays while the pad is held.
    Gate,
    /// A press starts it, the next press stops it.
    #[default]
    Toggle,
}

/// A clip, ready to play: a region of a stereo, interleaved buffer at the
/// device rate, plus how to play it.
#[derive(Clone)]
pub struct Clip {
    pub audio:  Arc<Vec<f32>>,
    /// First frame of the region in `audio`.
    pub offset: usize,
    /// Frames in the region.
    pub frames: usize,
    /// Synced: the region's length in beats (one pass of the clock).
    pub beats:  f64,
    /// WARP on: locked to the clock.  Off: plays at its own speed.
    pub synced: bool,
    /// Free clips: playback rate (a transpose), 1 = as recorded.
    pub rate:   f64,
    pub looped: bool,
    pub gain:   f32,
    pub launch: Launch,
}

impl Clip {
    /// A whole buffer as a synced loop of `beats`.
    pub fn new(samples: Vec<f32>, beats: f64) -> Self {
        let frames = samples.len() / 2;
        Clip { audio: Arc::new(samples), offset: 0, frames, beats: beats.max(0.0625), synced: true, rate: 1.0,
               looped: true, gain: 1.0, launch: Launch::Toggle }
    }

    #[inline]
    fn frame(&self, i: usize) -> (f32, f32) {
        let j = (self.offset + i) * 2;
        (self.audio[j], self.audio[j + 1])
    }

    /// Stereo at a fractional frame of the region: 4-point interpolation,
    /// wrapping round a loop, silence outside a one-shot.
    #[inline]
    fn read(&self, pos: f64) -> (f32, f32) {
        let n = self.frames as isize;
        if n < 4 { return (0.0, 0.0); }
        let i0 = pos.floor() as isize;
        let t = (pos - i0 as f64) as f32;
        let looped = self.looped;
        let get = |k: isize| -> (f32, f32) {
            if looped { self.frame(k.rem_euclid(n) as usize) }
            else if (0..n).contains(&k) { self.frame(k as usize) }
            else { (0.0, 0.0) }
        };
        let (a, b, c, d) = (get(i0 - 1), get(i0), get(i0 + 1), get(i0 + 2));
        (hermite(a.0, b.0, c.0, d.0, t), hermite(a.1, b.1, c.1, d.1, t))
    }
}

/// UI → engine.
pub enum Cmd {
    /// Play a pad now (or on the next HIT QUANTIZE line).
    Hit { pad: u8, vel: f32 },
    /// Roll a pad every `div` beats on the grid; 0 stops the roll.
    Roll { pad: u8, div: f32 },
    /// Put a clip in a slot (None empties it); a clip playing from it stops.
    SetClip { track: u8, scene: u8, clip: Option<Arc<Clip>> },
    /// The same slot with new settings or audio (a warp render, a gain, a
    /// marker): a clip playing from it crossfades over and carries on.
    Swap { track: u8, scene: u8, clip: Arc<Clip> },
    /// A pad pressed: launch the slot at the next LAUNCH QUANTIZE boundary,
    /// as its launch mode says.  From a scene key (`scene_launch`), a clip
    /// already playing keeps playing.
    Launch { track: u8, scene: u8, scene_launch: bool },
    /// A pad released (GATE clips stop).
    Release { track: u8, scene: u8 },
    /// Stop a track at the next boundary.
    Stop { track: u8 },
    /// Stop every track at the next boundary.
    StopAll,
    /// Start the free-running clock's bar now (INTERNAL tempo, nothing playing).
    ResetBar,
    /// Audition a clip on the preview voice (None stops it).
    Preview(Option<Arc<Clip>>),
}

fn f32_atomic(v: f32) -> AtomicU32 { AtomicU32::new(v.to_bits()) }
fn load_f32(a: &AtomicU32) -> f32 { f32::from_bits(a.load(Ordering::Relaxed)) }

/// Everything the UI and the engine share besides the command ring.
pub struct Shared {
    /// The clock both sides time-stamp against.
    pub epoch:        Instant,
    // ── UI → engine ───────────────────────────────────────────────────────
    /// Tempo, BPM (f32 bits).
    pub bpm:          AtomicU32,
    /// Phase correction still to apply, beats (f64 bits); the engine takes it
    /// all at the top of a buffer and spreads it across that buffer.
    pub correction:   AtomicU64,
    /// X-PAD pitch bend, semitones (f32 bits); bends sounds already ringing.
    pub pitch:        AtomicU32,
    pub xpad_gain:    AtomicU32,
    pub sampler_gain: AtomicU32,
    pub preview_gain: AtomicU32,
    pub track_gain:   [AtomicU32; TRACKS],
    /// LAUNCH QUANTIZE in beats (0 = immediate).
    pub quantize:     AtomicU32,
    /// HIT QUANTIZE in beats for single pad hits (0 = as played).
    pub hit_quant:    AtomicU32,
    /// Where GROOVE plays: 0 = with the deck on outputs 1/2, 1 = outputs 3/4
    /// (its own mixer channel) when the device has them.
    pub route:        AtomicU32,
    // ── engine → UI ───────────────────────────────────────────────────────
    /// Seqlock over (`t_ns`, `beat`): even = stable.
    pub seq:          AtomicU64,
    /// When the last buffer started, ns since `epoch`.
    pub t_ns:         AtomicU64,
    /// The beat at that buffer's first frame (f64 bits), corrections included.
    pub beat:         AtomicU64,
    /// Frames in the last buffer (an estimate of the output latency).
    pub buf_frames:   AtomicU32,
    pub sample_rate:  u32,
    pub channels:     usize,
    /// Per track: playing scene (bits 0–7) and queued scene (bits 8–15);
    /// [`NONE`] for nothing, [`STOP`] in the queued byte for a queued stop.
    pub track_state:  [AtomicU32; TRACKS],
    /// Per track: how far through its clip, 0..1 (f32 bits).
    pub track_phase:  [AtomicU32; TRACKS],
    /// Per pad: hits so far (the UI flashes the pad when it changes).
    pub pad_hits:     [AtomicU32; PADS],
    /// Peak of GROOVE's output over the last buffer (f32 bits).
    pub level:        AtomicU32,
    /// The preview voice is sounding.
    pub previewing:   AtomicU32,
}

impl Shared {
    fn new(sample_rate: u32, channels: usize) -> Self {
        Shared {
            epoch: Instant::now(),
            bpm: f32_atomic(120.0),
            correction: AtomicU64::new(0f64.to_bits()),
            pitch: f32_atomic(0.0),
            xpad_gain: f32_atomic(0.8),
            sampler_gain: f32_atomic(0.8),
            preview_gain: f32_atomic(0.7),
            track_gain: std::array::from_fn(|_| f32_atomic(0.8)),
            quantize: f32_atomic(4.0),
            hit_quant: f32_atomic(0.0),
            route: AtomicU32::new(0),
            seq: AtomicU64::new(0),
            t_ns: AtomicU64::new(0),
            beat: AtomicU64::new(0f64.to_bits()),
            buf_frames: AtomicU32::new(512),
            sample_rate,
            channels,
            track_state: std::array::from_fn(|_| AtomicU32::new(NONE | (NONE << 8))),
            track_phase: std::array::from_fn(|_| f32_atomic(0.0)),
            pad_hits: std::array::from_fn(|_| AtomicU32::new(0)),
            level: f32_atomic(0.0),
            previewing: AtomicU32::new(0),
        }
    }

    /// The engine's last published (time, beat), read consistently.
    pub fn report(&self) -> (Instant, f64) {
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 == 1 { std::hint::spin_loop(); continue; }
            let t = self.t_ns.load(Ordering::Relaxed);
            let b = f64::from_bits(self.beat.load(Ordering::Relaxed));
            fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == s1 {
                return (self.epoch + std::time::Duration::from_nanos(t), b);
            }
        }
    }

    /// Correction requested but not yet taken by the engine (beats).
    pub fn pending_correction(&self) -> f64 { f64::from_bits(self.correction.load(Ordering::Acquire)) }

    /// Add to the pending correction (beats).
    pub fn add_correction(&self, d: f64) {
        if !d.is_finite() || d == 0.0 { return; }
        let _ = self.correction.fetch_update(Ordering::AcqRel, Ordering::Acquire, |bits| {
            Some((f64::from_bits(bits) + d).to_bits())
        });
    }

    pub fn set_f32(a: &AtomicU32, v: f32) { a.store(v.to_bits(), Ordering::Relaxed); }
    pub fn get_f32(a: &AtomicU32) -> f32 { load_f32(a) }
}

/// The UI's end: send commands, read state, free what the engine let go of.
pub struct Control {
    pub shared: Arc<Shared>,
    tx:         rtrb::Producer<Cmd>,
    trash:      rtrb::Consumer<Arc<Clip>>,
    /// The pad sounds the engine plays (the UI renders demo loops from them).
    pub kit:    Arc<[Vec<f32>; PADS]>,
}

impl Control {
    /// Queue a command; false if the ring is full (the UI is far ahead of a
    /// stalled audio device — the command is dropped).
    pub fn send(&mut self, c: Cmd) -> bool { self.tx.push(c).is_ok() }

    /// Free clips the engine has finished with.  Call every frame.
    pub fn collect_trash(&mut self) { while self.trash.pop().is_ok() {} }

    pub fn sample_rate(&self) -> u32 { self.shared.sample_rate }

    /// The clock now, extrapolated from the engine's last buffer.
    pub fn beat_now(&self) -> f64 {
        let (t, b) = self.shared.report();
        let bpm = load_f32(&self.shared.bpm) as f64;
        let dt = Instant::now().saturating_duration_since(t).as_secs_f64().min(0.25);
        b + dt * bpm / 60.0
    }

    /// Unpacked `track_state`: (playing scene, queued scene / STOP).
    pub fn track(&self, t: usize) -> (Option<u8>, Option<u32>) {
        let v = self.shared.track_state[t].load(Ordering::Relaxed);
        let (p, q) = (v & 0xFF, (v >> 8) & 0xFF);
        ((p != NONE).then_some(p as u8), (q != NONE).then_some(q))
    }
}

#[derive(Clone, Copy, Default)]
struct Voice { pad: u8, pos: f64, vel: f32, active: bool, release: bool, env: f32 }

#[derive(Clone, Copy, Default)]
struct Roll { div: f64, last: i64 }

struct Playing {
    scene:    u8,
    clip:     Arc<Clip>,
    /// The beat it started on (synced clips read relative to it).
    start:    f64,
    env:      f32,
    stopping: bool,
    /// Free clips: the read position, frames of the region.
    cursor:   f64,
}

impl Playing {
    /// How far through, 0..1.
    fn phase(&self, b: f64) -> f32 {
        let c = &self.clip;
        if c.synced {
            let rel = (b - self.start).max(0.0);
            (if c.looped { rel.rem_euclid(c.beats) } else { rel.min(c.beats) } / c.beats) as f32
        } else {
            (self.cursor / c.frames.max(1) as f64).clamp(0.0, 1.0) as f32
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Queued { None, Launch(u8, f64), Stop(f64) }

struct Track { play: Option<Playing>, old: Option<Playing>, queued: Queued, gain: f32 }

/// The RT end.  Lives behind a mutex in the stream parts so a rebuilt device
/// stream picks it up where the last one left off; only the live callback
/// ever locks it (`try_lock`, never contended in steady state).
pub struct Engine {
    shared:  Arc<Shared>,
    rx:      rtrb::Consumer<Cmd>,
    trash:   rtrb::Producer<Arc<Clip>>,
    sr:      f64,
    beat:    f64,
    bpm:     f64,
    kit:     Arc<[Vec<f32>; PADS]>,
    voices:  [Voice; VOICES],
    rolls:   [Roll; PADS],
    pending: [Option<(u8, f32, f64)>; PENDING],
    pitch:   f32,
    slots:   [[Option<Arc<Clip>>; SCENES]; TRACKS],
    tracks:  [Track; TRACKS],
    preview: Option<Playing>,
    fade:    f32,
    /// The earliest beat at which something is due (launch, stop, roll line,
    /// quantised hit); f64::INFINITY when nothing is.
    next_due: f64,
    xgain:   f32,
    sgain:   f32,
}

/// Make the pair.  `kit` is rendered here, off the RT thread.
pub fn new(sample_rate: u32, channels: usize) -> (Control, Engine) {
    let shared = Arc::new(Shared::new(sample_rate, channels));
    let (tx, rx) = rtrb::RingBuffer::<Cmd>::new(1024);
    let (trash_tx, trash_rx) = rtrb::RingBuffer::<Arc<Clip>>::new(512);
    let kit = Arc::new(super::drums::kit(sample_rate));
    let engine = Engine {
        shared: Arc::clone(&shared),
        rx,
        trash: trash_tx,
        sr: sample_rate as f64,
        beat: 0.0,
        bpm: 120.0,
        kit: Arc::clone(&kit),
        voices: [Voice::default(); VOICES],
        rolls: [Roll::default(); PADS],
        pending: [None; PENDING],
        pitch: 0.0,
        slots: std::array::from_fn(|_| std::array::from_fn(|_| None)),
        tracks: std::array::from_fn(|_| Track { play: None, old: None, queued: Queued::None, gain: 0.8 }),
        preview: None,
        fade: 1.0 / (sample_rate as f32 * FADE_S).max(1.0),
        next_due: f64::INFINITY,
        xgain: 0.8,
        sgain: 0.8,
    };
    (Control { shared, tx, trash: trash_rx, kit }, engine)
}

/// Hand a clip back to the UI to free; leak it rather than free it here if
/// the ring is somehow full.
fn discard(trash: &mut rtrb::Producer<Arc<Clip>>, c: Arc<Clip>) {
    if let Err(rtrb::PushError::Full(c)) = trash.push(c) { std::mem::forget(c); }
}

/// 4-point Catmull-Rom interpolation.
#[inline]
fn hermite(xm1: f32, x0: f32, x1: f32, x2: f32, t: f32) -> f32 {
    let c1 = 0.5 * (x1 - xm1);
    let c2 = xm1 - 2.5 * x0 + 2.0 * x1 - 0.5 * x2;
    let c3 = 0.5 * (x2 - xm1) + 1.5 * (x0 - x1);
    ((c3 * t + c2) * t + c1) * t + x0
}

/// Soft knee above 0.7, never past ±1: GROOVE's own bus never clips hard.
#[inline]
fn soft(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.7 { x } else { x.signum() * (0.7 + 0.3 * ((a - 0.7) / 0.3).tanh()) }
}

/// The boundary a launch at beat `b` with quantize `q` lands on.
fn launch_at(b: f64, q: f64) -> f64 {
    if q <= 0.0 { return b; }
    let k = (b / q).floor();
    let into = b - k * q;
    if into < GRACE_BEATS.min(q * 0.25) { k * q } else { (k + 1.0) * q }
}

/// One clip voice for one frame: advance, fade, read.  Returns the stereo
/// sample (gain and envelope applied) and whether the voice is finished.
#[inline]
fn voice_frame(p: &mut Playing, b: f64, beat_per_frame: f64, fade: f32, gain: f32) -> ((f32, f32), bool) {
    if p.stopping {
        p.env -= fade;
        if p.env <= 0.0 { return ((0.0, 0.0), true); }
    } else if p.env < 1.0 {
        p.env = (p.env + fade).min(1.0);
    }
    let c = &*p.clip;
    if c.frames < 4 { return ((0.0, 0.0), true); }
    let fade_frames = 1.0 / fade as f64;
    let pos = if c.synced {
        let rel = (b - p.start).max(0.0);
        if !c.looped {
            if rel >= c.beats { return ((0.0, 0.0), true); }
            // A one-shot fades over its last few ms instead of ending on a step.
            if !p.stopping && (c.beats - rel) / beat_per_frame.max(1e-12) <= fade_frames { p.stopping = true; }
        }
        let ph = if c.looped { rel.rem_euclid(c.beats) } else { rel };
        ph / c.beats * c.frames as f64
    } else {
        let pos = p.cursor;
        p.cursor += c.rate;
        if c.looped {
            p.cursor = p.cursor.rem_euclid(c.frames as f64);
        } else {
            if pos >= c.frames as f64 { return ((0.0, 0.0), true); }
            if !p.stopping && (c.frames as f64 - pos) / c.rate.max(1e-6) <= fade_frames { p.stopping = true; }
        }
        pos
    };
    let (l, r) = c.read(pos);
    let e = p.env * gain * c.gain;
    ((l * e, r * e), false)
}

impl Engine {
    fn drain(&mut self) {
        for _ in 0..128 {
            let Ok(cmd) = self.rx.pop() else { break };
            let b = self.beat;
            match cmd {
                Cmd::Hit { pad, vel } => {
                    let q = load_f32(&self.shared.hit_quant) as f64;
                    if q <= 0.0 { self.trigger(pad, vel); continue; }
                    // Nearest line: behind us (a late press) plays now.
                    let at = (b / q).round() * q;
                    if at <= b { self.trigger(pad, vel); }
                    else if let Some(slot) = self.pending.iter_mut().find(|p| p.is_none()) {
                        *slot = Some((pad, vel, at));
                        self.next_due = self.next_due.min(at);
                    } else { self.trigger(pad, vel); }
                }
                Cmd::Roll { pad, div } => {
                    let p = pad as usize;
                    if p >= PADS { continue; }
                    let div = div as f64;
                    if div <= 0.0 { self.rolls[p].div = 0.0; continue; }
                    let was_on = self.rolls[p].div > 0.0;
                    let pos = b / div;
                    self.rolls[p] = Roll { div, last: pos.floor() as i64 };
                    self.next_due = self.next_due.min((pos.floor() + 1.0) * div);
                    // A fresh roll lands now if the press is in the first half
                    // of a division, else on the next line.  Sliding to
                    // another division only moves the lines.
                    if !was_on && pos.fract() < 0.5 { self.trigger(pad, 1.0); }
                }
                Cmd::SetClip { track, scene, clip } => {
                    let (t, s) = (track as usize, scene as usize);
                    if t >= TRACKS || s >= SCENES { if let Some(c) = clip { discard(&mut self.trash, c); } continue; }
                    if let Some(old) = std::mem::replace(&mut self.slots[t][s], clip) { discard(&mut self.trash, old); }
                    // A slot replaced or emptied under a playing clip stops it.
                    let empty = self.slots[t][s].is_none();
                    let tr = &mut self.tracks[t];
                    if let Some(p) = &mut tr.play { if p.scene == scene { p.stopping = true; } }
                    if empty && matches!(tr.queued, Queued::Launch(qs, _) if qs == scene) { tr.queued = Queued::None; }
                }
                Cmd::Swap { track, scene, clip } => {
                    let (t, s) = (track as usize, scene as usize);
                    if t >= TRACKS || s >= SCENES { discard(&mut self.trash, clip); continue; }
                    let new = Arc::clone(&clip);
                    if let Some(old) = std::mem::replace(&mut self.slots[t][s], Some(clip)) { discard(&mut self.trash, old); }
                    let tr = &mut self.tracks[t];
                    let swap = tr.play.as_ref().map_or(false, |p| p.scene == scene && !p.stopping);
                    if swap {
                        let mut cur = tr.play.take().expect("checked");
                        // Free clips carry on from the same point of the region.
                        let cursor = if new.synced { 0.0 } else { cur.cursor / cur.clip.frames.max(1) as f64 * new.frames as f64 };
                        let start = cur.start;
                        if let Some(o) = tr.old.take() { discard(&mut self.trash, o.clip); }
                        cur.stopping = true;
                        tr.old = Some(cur);
                        tr.play = Some(Playing { scene, clip: new, start, env: 0.0, stopping: false, cursor });
                    } else {
                        discard(&mut self.trash, new);
                    }
                }
                Cmd::Launch { track, scene, scene_launch } => {
                    let (t, s) = (track as usize, scene as usize);
                    if t >= TRACKS || s >= SCENES { continue; }
                    let at = launch_at(b, load_f32(&self.shared.quantize) as f64);
                    let mode = self.slots[t][s].as_ref().map(|c| c.launch);
                    let tr = &mut self.tracks[t];
                    let playing_this = tr.play.as_ref().map_or(false, |p| p.scene == scene && !p.stopping);
                    tr.queued = match mode {
                        None => if tr.play.is_some() { Queued::Stop(at) } else { Queued::None },
                        Some(_) if scene_launch && playing_this => Queued::None,
                        Some(Launch::Toggle) if playing_this && tr.queued == Queued::None => Queued::Stop(at),
                        // Pressed again before its stop landed: keep playing.
                        Some(_) if playing_this && matches!(tr.queued, Queued::Stop(_)) => Queued::None,
                        // A second press on a queued TOGGLE clip cancels it.
                        Some(Launch::Toggle) if matches!(tr.queued, Queued::Launch(qs, _) if qs == scene) => Queued::None,
                        Some(_) => Queued::Launch(scene, at),
                    };
                    if let Queued::Launch(_, a) | Queued::Stop(a) = tr.queued { self.next_due = self.next_due.min(a); }
                }
                Cmd::Release { track, scene } => {
                    let (t, s) = (track as usize, scene as usize);
                    if t >= TRACKS || s >= SCENES { continue; }
                    if self.slots[t][s].as_ref().map(|c| c.launch) != Some(Launch::Gate) { continue; }
                    let at = launch_at(b, load_f32(&self.shared.quantize) as f64);
                    let tr = &mut self.tracks[t];
                    if matches!(tr.queued, Queued::Launch(qs, _) if qs == scene) {
                        tr.queued = Queued::None;          // let go before it started
                    } else if tr.play.as_ref().map_or(false, |p| p.scene == scene && !p.stopping) {
                        tr.queued = Queued::Stop(at);
                        self.next_due = self.next_due.min(at);
                    }
                }
                Cmd::Stop { track } => {
                    let t = track as usize;
                    if t >= TRACKS { continue; }
                    let at = launch_at(b, load_f32(&self.shared.quantize) as f64);
                    let tr = &mut self.tracks[t];
                    tr.queued = if tr.play.is_some() { Queued::Stop(at) } else { Queued::None };
                    self.next_due = self.next_due.min(at);
                }
                Cmd::StopAll => {
                    let at = launch_at(b, load_f32(&self.shared.quantize) as f64);
                    for tr in &mut self.tracks {
                        tr.queued = if tr.play.is_some() { Queued::Stop(at) } else { Queued::None };
                    }
                    self.next_due = self.next_due.min(at);
                }
                Cmd::ResetBar => {
                    self.beat = 0.0;
                    for r in &mut self.rolls { if r.div > 0.0 { r.last = -1; } }
                    for p in self.pending.iter_mut() { *p = None; }
                    self.recompute_due();
                }
                Cmd::Preview(Some(c)) => {
                    if let Some(old) = self.preview.take() { discard(&mut self.trash, old.clip); }
                    self.preview = Some(Playing { scene: 0, clip: c, start: b, env: 1.0, stopping: false, cursor: 0.0 });
                }
                Cmd::Preview(None) => {
                    if let Some(p) = &mut self.preview { p.stopping = true; }
                }
            }
        }
    }

    /// Fire a pad: choke its ringing voice, take a free (or the oldest) voice.
    fn trigger(&mut self, pad: u8, vel: f32) {
        let p = pad as usize;
        if p >= PADS { return; }
        for v in self.voices.iter_mut().filter(|v| v.active && v.pad == pad) { v.release = true; }
        let idx = self.voices.iter().position(|v| !v.active)
            .unwrap_or_else(|| self.voices.iter().enumerate()
                .max_by(|a, b| a.1.pos.total_cmp(&b.1.pos)).map(|(i, _)| i).unwrap_or(0));
        self.voices[idx] = Voice { pad, pos: 0.0, vel: vel.clamp(0.0, 1.5), active: true, release: false, env: 1.0 };
        self.shared.pad_hits[p].fetch_add(1, Ordering::Relaxed);
    }

    fn recompute_due(&mut self) {
        let mut due = f64::INFINITY;
        for tr in &self.tracks {
            if let Queued::Launch(_, a) | Queued::Stop(a) = tr.queued { due = due.min(a); }
        }
        for r in &self.rolls { if r.div > 0.0 { due = due.min((r.last + 1) as f64 * r.div); } }
        for p in self.pending.iter().flatten() { due = due.min(p.2); }
        self.next_due = due;
    }

    /// Everything due at beat `b`.
    fn run_due(&mut self, b: f64) {
        let beat_per_frame = self.bpm / 60.0 / self.sr;
        for t in 0..TRACKS {
            match self.tracks[t].queued {
                Queued::Launch(s, at) if b >= at => {
                    self.tracks[t].queued = Queued::None;
                    let Some(clip) = self.slots[t][s as usize].clone() else { continue };
                    let tr = &mut self.tracks[t];
                    if let Some(old) = tr.old.take() { discard(&mut self.trash, old.clip); }
                    if let Some(mut cur) = tr.play.take() { cur.stopping = true; tr.old = Some(cur); }
                    // On its own first sample a clip starts at full level (no
                    // softened transient); joined late, it fades in at the
                    // point it would have reached.
                    let late = b - at;
                    let env = if late > 0.002 { 0.0 } else { 1.0 };
                    let cursor = if clip.synced { 0.0 } else {
                        let c = late / beat_per_frame.max(1e-12) * clip.rate;
                        if clip.looped { c.rem_euclid(clip.frames.max(1) as f64) } else { c }
                    };
                    tr.play = Some(Playing { scene: s, clip, start: at, env, stopping: false, cursor });
                }
                Queued::Stop(at) if b >= at => {
                    let tr = &mut self.tracks[t];
                    tr.queued = Queued::None;
                    if let Some(p) = &mut tr.play { p.stopping = true; }
                }
                _ => {}
            }
        }
        for p in 0..PADS {
            let r = self.rolls[p];
            if r.div <= 0.0 { continue; }
            let k = (b / r.div).floor() as i64;
            if k > r.last {
                self.rolls[p].last = k;
                self.trigger(p as u8, 1.0);
            }
        }
        for i in 0..PENDING {
            if let Some((pad, vel, at)) = self.pending[i] {
                if b >= at { self.pending[i] = None; self.trigger(pad, vel); }
            }
        }
        self.recompute_due();
    }

    fn publish(&self, beat: f64, frames: usize) {
        let sh = &self.shared;
        let t = Instant::now().saturating_duration_since(sh.epoch).as_nanos() as u64;
        let s = sh.seq.load(Ordering::Relaxed);
        sh.seq.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        sh.t_ns.store(t, Ordering::Relaxed);
        sh.beat.store(beat.to_bits(), Ordering::Relaxed);
        sh.seq.store(s.wrapping_add(2), Ordering::Release);
        sh.buf_frames.store(frames as u32, Ordering::Relaxed);
    }

    fn idle(&self) -> bool {
        self.next_due == f64::INFINITY
            && self.preview.is_none()
            && self.voices.iter().all(|v| !v.active)
            && self.tracks.iter().all(|t| t.play.is_none() && t.old.is_none())
    }

    /// Mix one output buffer into `out` (interleaved, `ch` channels).
    pub fn render(&mut self, out: &mut [f32], ch: usize) {
        let ch = ch.max(1);
        let frames = out.len() / ch;
        if frames == 0 { return; }
        let target_bpm = load_f32(&self.shared.bpm) as f64;
        if target_bpm.is_finite() && (20.0..=300.0).contains(&target_bpm) { self.bpm = target_bpm; }
        let corr = f64::from_bits(self.shared.correction.swap(0f64.to_bits(), Ordering::AcqRel));
        let corr = if corr.is_finite() { corr } else { 0.0 };
        // Published as if the correction were already in: it will be by the
        // end of this buffer, and the UI must not ask for it twice.
        self.publish(self.beat + corr, frames);
        self.drain();

        let beat_per_frame = self.bpm / 60.0 / self.sr;
        let per_frame = beat_per_frame + corr / frames as f64;
        if self.idle() {
            self.beat += per_frame * frames as f64;
            // The deck is stereo: its processor copies the right channel into
            // any further channel.  Keep those silent, so outputs 3/4 carry
            // GROOVE or nothing.
            if ch > 2 { for f in out.chunks_mut(ch) { for x in &mut f[2..] { *x = 0.0; } } }
            self.shared.level.store(0f32.to_bits(), Ordering::Relaxed);
            self.shared.previewing.store(0, Ordering::Relaxed);
            return;
        }

        let pitch_to = load_f32(&self.shared.pitch).clamp(-24.0, 24.0);
        let pstep = (pitch_to - self.pitch) / frames as f32;
        let xg_to = load_f32(&self.shared.xpad_gain).clamp(0.0, 2.0);
        let sg_to = load_f32(&self.shared.sampler_gain).clamp(0.0, 2.0);
        let pgain = load_f32(&self.shared.preview_gain).clamp(0.0, 2.0);
        let (xstep, sstep) = ((xg_to - self.xgain) / frames as f32, (sg_to - self.sgain) / frames as f32);
        let mut tsteps = [0f32; TRACKS];
        for t in 0..TRACKS {
            tsteps[t] = (load_f32(&self.shared.track_gain[t]).clamp(0.0, 2.0) - self.tracks[t].gain) / frames as f32;
        }
        let route34 = self.shared.route.load(Ordering::Relaxed) == 1 && ch >= 4;
        let fade = self.fade;
        let mut peak = 0f32;
        let mut rate = 2f32.powf(self.pitch / 12.0) as f64;

        for i in 0..frames {
            let b = self.beat;
            if b >= self.next_due { self.run_due(b); }

            // ── Clips ─────────────────────────────────────────────────────
            let (mut sl, mut sr) = (0f32, 0f32);
            for t in 0..TRACKS {
                let tr = &mut self.tracks[t];
                tr.gain += tsteps[t];
                let g = tr.gain;
                for which in 0..2 {
                    let slot = if which == 0 { &mut tr.play } else { &mut tr.old };
                    let Some(p) = slot else { continue };
                    let ((l, r), done) = voice_frame(p, b, beat_per_frame, fade, g);
                    if done {
                        if let Some(d) = slot.take() { discard(&mut self.trash, d.clip); }
                        continue;
                    }
                    sl += l;
                    sr += r;
                }
            }

            // ── Preview (a free voice, its own gain) ──────────────────────
            let (mut pl, mut pr) = (0f32, 0f32);
            if let Some(p) = &mut self.preview {
                let ((l, r), done) = voice_frame(p, b, beat_per_frame, fade, pgain);
                if done {
                    if let Some(d) = self.preview.take() { discard(&mut self.trash, d.clip); }
                } else { pl = l; pr = r; }
            }

            // ── X-PAD ─────────────────────────────────────────────────────
            if pstep != 0.0 {
                self.pitch += pstep;
                rate = 2f32.powf(self.pitch / 12.0) as f64;
            }
            let mut d = 0f32;
            for v in self.voices.iter_mut().filter(|v| v.active) {
                let snd = &self.kit[v.pad as usize];
                let i0 = v.pos as usize;
                if i0 + 1 >= snd.len() { v.active = false; continue; }
                if v.release {
                    v.env -= fade * 0.75;
                    if v.env <= 0.0 { v.active = false; continue; }
                }
                let fr = (v.pos - i0 as f64) as f32;
                d += (snd[i0] + (snd[i0 + 1] - snd[i0]) * fr) * v.vel * v.env;
                v.pos += rate;
            }

            self.xgain += xstep;
            self.sgain += sstep;
            let l = soft(sl * self.sgain + d * self.xgain);
            let r = soft(sr * self.sgain + d * self.xgain);
            peak = peak.max(l.abs()).max(r.abs());
            let f = &mut out[i * ch..(i + 1) * ch];
            // The preview goes to 3/4 when there are four outputs (cue it on
            // the mixer), else it joins GROOVE on 1/2.
            if ch >= 4 {
                if route34 { f[2] = soft(l + pl); f[3] = soft(r + pr); }
                else { f[0] += l; f[1] += r; f[2] = soft(pl); f[3] = soft(pr); }
                for x in &mut f[4..] { *x = 0.0; }
            } else if ch == 1 {
                f[0] += (l + r + pl + pr) * 0.5;
            } else {
                f[0] += soft(l + pl);
                f[1] += soft(r + pr);
                for x in &mut f[2..] { *x = 0.0; }
            }

            self.beat += per_frame;
        }
        self.pitch = pitch_to;
        self.xgain = xg_to;
        self.sgain = sg_to;

        // ── State for the UI ──────────────────────────────────────────────
        let b = self.beat;
        for t in 0..TRACKS {
            let tr = &self.tracks[t];
            let playing = tr.play.as_ref().filter(|p| !p.stopping);
            let pcode = playing.map_or(NONE, |p| p.scene as u32);
            let qcode = match tr.queued { Queued::Launch(s, _) => s as u32, Queued::Stop(_) => STOP, Queued::None => NONE };
            self.shared.track_state[t].store(pcode | (qcode << 8), Ordering::Relaxed);
            if let Some(p) = playing {
                self.shared.track_phase[t].store(p.phase(b).to_bits(), Ordering::Relaxed);
            }
        }
        self.shared.level.store(peak.to_bits(), Ordering::Relaxed);
        self.shared.previewing.store(self.preview.is_some() as u32, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> (Control, Engine) { new(48_000, 2) }

    fn run(e: &mut Engine, frames: usize) -> Vec<f32> {
        let mut out = vec![0f32; frames * 2];
        for chunk in out.chunks_mut(512 * 2) { e.render(chunk, 2); }
        out
    }

    fn saw(frames: usize) -> Vec<f32> {
        (0..frames).flat_map(|i| { let v = ((i % 100) as f32 / 100.0) * 0.5; [v, v] }).collect()
    }

    fn clip(beats: f64, frames: usize) -> Arc<Clip> { Arc::new(Clip::new(saw(frames), beats)) }

    #[test]
    fn the_clock_runs_at_the_tempo() {
        let (c, mut e) = engine();
        Shared::set_f32(&c.shared.bpm, 120.0);
        run(&mut e, 48_000);          // one second at 120 BPM = 2 beats
        assert!((e.beat - 2.0).abs() < 0.03, "beat {}", e.beat);
    }

    #[test]
    fn a_launch_waits_for_the_bar_and_stops_on_the_next() {
        let (mut c, mut e) = engine();
        Shared::set_f32(&c.shared.bpm, 120.0);
        Shared::set_f32(&c.shared.quantize, 4.0);
        c.send(Cmd::SetClip { track: 0, scene: 0, clip: Some(clip(4.0, 96_000)) });
        run(&mut e, 12_000);          // a quarter second in: beat 0.5
        c.send(Cmd::Launch { track: 0, scene: 0, scene_launch: false });
        let out = run(&mut e, 24_000);
        assert!(out.iter().all(|x| *x == 0.0), "nothing before the downbeat");
        assert_eq!(c.track(0).1, Some(0), "queued");
        let out = run(&mut e, 96_000);   // past beat 4
        assert!(out.iter().any(|x| *x != 0.0), "plays from the downbeat");
        assert_eq!(c.track(0).0, Some(0));
        c.send(Cmd::Launch { track: 0, scene: 0, scene_launch: true });   // a scene key: keeps playing
        run(&mut e, 2048);
        assert_eq!(c.track(0), (Some(0), None));
        c.send(Cmd::Launch { track: 0, scene: 0, scene_launch: false });   // TOGGLE: stop at the next bar
        run(&mut e, 96_000 + 1024);
        assert_eq!(c.track(0).0, None);
        c.collect_trash();
    }

    #[test]
    fn a_late_press_still_lands_on_the_bar() {
        assert_eq!(launch_at(4.05, 4.0), 4.0);
        assert_eq!(launch_at(4.5, 4.0), 8.0);
        assert_eq!(launch_at(3.99, 4.0), 4.0);
        assert_eq!(launch_at(2.3, 0.0), 2.3);
    }

    #[test]
    fn a_one_shot_plays_once_at_its_own_speed() {
        let (mut c, mut e) = engine();
        Shared::set_f32(&c.shared.quantize, 0.0);
        let mut shot = Clip::new(saw(4_800), 1.0);   // 0.1 s
        shot.synced = false;
        shot.looped = false;
        shot.launch = Launch::Trigger;
        c.send(Cmd::SetClip { track: 1, scene: 2, clip: Some(Arc::new(shot)) });
        c.send(Cmd::Launch { track: 1, scene: 2, scene_launch: false });
        let out = run(&mut e, 9_600);
        assert!(out[..4_000 * 2].iter().any(|x| *x != 0.0), "sounds at once");
        assert!(out[5_000 * 2..].iter().all(|x| *x == 0.0), "then ends, no loop");
        assert_eq!(c.track(1).0, None);
        // TRIGGER: pressing again plays it again.
        c.send(Cmd::Launch { track: 1, scene: 2, scene_launch: false });
        let out = run(&mut e, 2_048);
        assert!(out.iter().any(|x| *x != 0.0));
        c.collect_trash();
    }

    #[test]
    fn a_gate_clip_stops_when_released() {
        let (mut c, mut e) = engine();
        Shared::set_f32(&c.shared.quantize, 0.0);
        let mut g = Clip::new(saw(96_000), 4.0);
        g.launch = Launch::Gate;
        c.send(Cmd::SetClip { track: 2, scene: 0, clip: Some(Arc::new(g)) });
        c.send(Cmd::Launch { track: 2, scene: 0, scene_launch: false });
        run(&mut e, 4_096);
        assert_eq!(c.track(2).0, Some(0));
        c.send(Cmd::Release { track: 2, scene: 0 });
        run(&mut e, 4_096);
        assert_eq!(c.track(2).0, None);
        c.collect_trash();
    }

    #[test]
    fn a_swap_keeps_a_playing_clip_going() {
        let (mut c, mut e) = engine();
        Shared::set_f32(&c.shared.quantize, 0.0);
        c.send(Cmd::SetClip { track: 0, scene: 0, clip: Some(clip(4.0, 96_000)) });
        c.send(Cmd::Launch { track: 0, scene: 0, scene_launch: false });
        run(&mut e, 4_096);
        let mut quieter = Clip::new(saw(96_000), 4.0);
        quieter.gain = 0.5;
        c.send(Cmd::Swap { track: 0, scene: 0, clip: Arc::new(quieter) });
        run(&mut e, 4_096);
        assert_eq!(c.track(0).0, Some(0), "still playing");
        c.collect_trash();
    }

    #[test]
    fn a_roll_hits_on_every_division() {
        let (mut c, mut e) = engine();
        Shared::set_f32(&c.shared.bpm, 120.0);
        run(&mut e, 512);
        c.send(Cmd::Roll { pad: 3, div: 0.25 });
        run(&mut e, 48_000);          // two beats at 1/4 = ~8 hits
        let hits = c.shared.pad_hits[3].load(Ordering::Relaxed);
        assert!((7..=9).contains(&hits), "hits {hits}");
        c.send(Cmd::Roll { pad: 3, div: 0.0 });
        run(&mut e, 48_000);
        assert_eq!(c.shared.pad_hits[3].load(Ordering::Relaxed), hits, "roll stopped");
    }

    #[test]
    fn corrections_move_the_phase() {
        let (c, mut e) = engine();
        Shared::set_f32(&c.shared.bpm, 120.0);
        run(&mut e, 4800);
        let before = e.beat;
        c.shared.add_correction(0.5);
        run(&mut e, 512);
        let expected = before + 0.5 + 512.0 * 2.0 / 48_000.0;
        assert!((e.beat - expected).abs() < 1e-6);
        let (_, published) = c.shared.report();
        assert!((published - (before + 0.5)).abs() < 1e-6);
    }

    #[test]
    fn route_3_4_writes_its_own_channels_and_the_preview_cues_there() {
        let (mut c, mut e) = new(48_000, 4);
        c.shared.route.store(1, Ordering::Relaxed);
        c.send(Cmd::Hit { pad: 0, vel: 1.0 });
        let mut out = vec![0.25f32; 512 * 4];
        e.render(&mut out, 4);
        assert!(out.chunks(4).all(|f| f[0] == 0.25 && f[1] == 0.25), "deck untouched");
        assert!(out.chunks(4).any(|f| f[2] != 0.0));
        // Routed to 1/2, the deck's copies of its right channel on 3/4 go.
        c.shared.route.store(0, Ordering::Relaxed);
        let mut out = vec![0.25f32; 512 * 4];
        e.render(&mut out, 4);
        assert!(out.chunks(4).all(|f| f[2] == 0.0 && f[3] == 0.0), "3/4 silent");
        assert!(out.chunks(4).any(|f| f[0] != 0.25), "the hit plays on 1/2");
        // A preview with GROOVE on 1/2 cues on 3/4.
        let mut p = Clip::new(saw(48_000), 1.0);
        p.synced = false;
        p.looped = false;
        c.send(Cmd::Preview(Some(Arc::new(p))));
        let mut out = vec![0.0f32; 512 * 4];
        e.render(&mut out, 4);
        assert!(out.chunks(4).any(|f| f[2] != 0.0), "preview on 3/4");
        c.send(Cmd::Preview(None));
        e.render(&mut out, 4);
        c.collect_trash();
    }
}
