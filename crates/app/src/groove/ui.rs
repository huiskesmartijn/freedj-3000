//! GROOVE's pages: the tab bar over the deck, the X-PAD page, and what the
//! SAMPLER page (`sampler.rs`) shares with it: the slots, the session, the
//! tempo box, every finger on the glass.
//!
//! Pads, strips, slots and faders read every finger (`Touches`), not just
//! egui's pointer: one finger holds a pad while another rolls it on the ROLL
//! strip, several clips launch at once, several faders move together.  On a
//! desktop the mouse is one finger.

use super::browser::Browser;
use super::clips::{self, Loaded, SavedSlot, Session, Settings, Source as SlotSource};
use super::clock::{self, Follower, Source};
use super::drums::NAMES;
use super::engine::{Clip, Cmd, Control, Shared, PADS, SCENES, TRACKS};
use super::slot::{Slot, Warped};
use super::warp::Warper;
use egui::{pos2, vec2, Align2, Color32, FontId, Pos2, Rect, Rounding, Shape, Stroke, Ui};
use std::path::PathBuf;
use std::sync::{atomic::Ordering, mpsc, Arc};
use std::time::{Duration, Instant};

/// Height of the tab bar over the deck, points.
pub const TAB_H: f32 = 38.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab { Deck, Link, XPad, Sampler }

impl Tab {
    /// `OPENDECK_TAB=link|xpad|sampler` opens on that page (captures, testing).
    pub fn from_env() -> Tab {
        match std::env::var("OPENDECK_TAB").as_deref() {
            Ok("link") => Tab::Link,
            Ok("xpad") => Tab::XPad,
            Ok("sampler") => Tab::Sampler,
            _ => Tab::Deck,
        }
    }
}

/// A page's size unit (points) and whether it is landscape.  Landscape
/// sizes by the height (an iPad on its side has less of it); portrait by
/// the width.
pub(super) fn unit(r: Rect) -> (f32, bool) {
    let landscape = r.width() > r.height() * 1.15;
    let u = if landscape { (r.height() / 100.0).min(r.width() / 140.0) } else { r.width().min(r.height() * 0.8) / 100.0 };
    (u, landscape)
}

/// What the SAMPLER needs from the deck this frame: CAPTURE, and the deck's
/// folder as a browser place.
pub struct DeckInfo {
    pub track:       Arc<Vec<f32>>,
    pub ch:          usize,
    pub sr:          u32,
    /// The active loop, interleaved sample indices.
    pub loop_region: Option<(u64, u64)>,
    /// Its length in beats when it is a BEAT LOOP (0 = IN/OUT).
    pub loop_beats:  f32,
    pub grid_bpm:    Option<f64>,
    pub title:       String,
    /// The loaded track's folder.
    pub dir:         Option<PathBuf>,
}

/// Background work coming back to the UI.
pub(super) enum Msg {
    Loaded { track: usize, scene: usize, source: SlotSource, saved: Option<Settings>, result: Result<Loaded, String> },
    /// A capture's WAV is written (the slot then remembers the file).
    Captured { track: usize, scene: usize, result: Result<PathBuf, String> },
    Preview { path: PathBuf, result: Result<Vec<f32>, String> },
}

/// ROLL strip divisions, in beats.
const ROLL_DIVS: [(f32, &str); 4] = [(1.0, "1"), (0.5, "1/2"), (0.25, "1/4"), (0.125, "1/8")];
/// HIT QUANTIZE choices, beats.
const HIT_QUANTS: [(f32, &str); 4] = [(0.0, "OFF"), (0.25, "1/4"), (0.125, "1/8"), (0.0625, "1/16")];

const PAD_RGB: [(u8, u8, u8); PADS] = [(255, 92, 48), (255, 192, 0), (226, 70, 255), (0, 196, 255)];
pub(super) const TRACK_RGB: [(u8, u8, u8); TRACKS] = [
    (255, 96, 48), (255, 166, 0), (226, 214, 40), (80, 214, 96), (0, 200, 186), (40, 146, 255), (150, 104, 255), (255, 80, 168),
];

pub(super) const BG: Color32 = Color32::from_rgb(10, 11, 13);
pub(super) const PANEL: Color32 = Color32::from_rgb(24, 26, 30);
pub(super) const EDGE: Color32 = Color32::from_rgb(56, 60, 68);
pub(super) const TEXT: Color32 = Color32::from_rgb(222, 226, 232);
pub(super) const DIM: Color32 = Color32::from_rgb(124, 130, 140);
pub(super) const ACCENT: Color32 = Color32::from_rgb(255, 140, 0);

pub(super) fn shade((r, g, b): (u8, u8, u8), k: f32) -> Color32 {
    let f = |c: u8| (c as f32 * k).clamp(0.0, 255.0) as u8;
    Color32::from_rgb(f(r), f(g), f(b))
}

pub(super) fn font(size: f32) -> FontId { FontId::proportional(size.max(6.0)) }

// ── Fingers ───────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
pub(super) struct Finger { pub id: u64, pub start: Pos2, pub pos: Pos2 }

/// This frame's landings and lifts.
#[derive(Default)]
pub(super) struct Frame { pub began: Vec<Finger>, pub ended: Vec<Finger> }

impl Frame {
    /// A finger landed in `r` (keys act on the press, like hardware).
    pub fn pressed(&self, r: Rect) -> bool { self.began.iter().any(|f| r.contains(f.start)) }
}

const MOUSE: u64 = u64::MAX;

/// Every finger on the glass.  egui-winit makes only the first finger the
/// pointer; the others arrive only as `Event::Touch`.  Touch events also
/// come for the first finger, so once one has been seen the pointer is
/// ignored (it would count that finger twice); before that, the mouse is a
/// finger.
#[derive(Default)]
pub(super) struct Touches { pub down: Vec<Finger>, seen_touch: bool }

impl Touches {
    fn update(&mut self, ui: &Ui) -> Frame {
        use egui::{Event as E, TouchPhase as P};
        let mut f = Frame::default();
        let events = ui.input(|i| i.events.clone());
        for ev in &events {
            match ev {
                E::Touch { id, phase, pos, .. } => {
                    if !self.seen_touch { self.seen_touch = true; self.end(MOUSE, *pos, &mut f); }
                    match phase {
                        P::Start => {
                            let fi = Finger { id: id.0, start: *pos, pos: *pos };
                            self.down.retain(|d| d.id != id.0);
                            self.down.push(fi);
                            f.began.push(fi);
                        }
                        P::Move => if let Some(d) = self.down.iter_mut().find(|d| d.id == id.0) { d.pos = *pos; },
                        P::End | P::Cancel => self.end(id.0, *pos, &mut f),
                    }
                }
                E::PointerButton { pos, button: egui::PointerButton::Primary, pressed, .. } if !self.seen_touch => {
                    if *pressed {
                        let fi = Finger { id: MOUSE, start: *pos, pos: *pos };
                        self.down.retain(|d| d.id != MOUSE);
                        self.down.push(fi);
                        f.began.push(fi);
                    } else {
                        self.end(MOUSE, *pos, &mut f);
                    }
                }
                E::PointerMoved(pos) if !self.seen_touch => {
                    if let Some(d) = self.down.iter_mut().find(|d| d.id == MOUSE) { d.pos = *pos; }
                }
                E::PointerGone if !self.seen_touch => {
                    if let Some(p) = self.down.iter().find(|d| d.id == MOUSE).map(|d| d.pos) { self.end(MOUSE, p, &mut f); }
                }
                _ => {}
            }
        }
        f
    }

    fn end(&mut self, id: u64, pos: Pos2, f: &mut Frame) {
        if let Some(k) = self.down.iter().position(|d| d.id == id) {
            let mut d = self.down.remove(k);
            d.pos = pos;
            f.ended.push(d);
        }
    }

    /// Fingers that landed in `r` and are still down.
    pub fn holding(&self, r: Rect) -> impl Iterator<Item = &Finger> + '_ {
        self.down.iter().filter(move |d| r.contains(d.start))
    }

    pub fn get(&self, id: u64) -> Option<Finger> { self.down.iter().find(|d| d.id == id).copied() }

    pub fn clear(&mut self) { self.down.clear(); }
}

// ── Painting helpers ──────────────────────────────────────────────────────────

pub(super) fn panel(p: &egui::Painter, r: Rect, fill: Color32, edge: Color32) {
    p.rect(r, Rounding::same((r.height().min(r.width()) * 0.14).min(10.0)), fill, Stroke::new(1.0f32, edge));
}

/// A key: lit (accent) or not, label centred.
pub(super) fn key(p: &egui::Painter, r: Rect, label: &str, lit: bool, size: f32) {
    panel(p, r, if lit { ACCENT } else { PANEL }, if lit { ACCENT } else { EDGE });
    p.text(r.center(), Align2::CENTER_CENTER, label, font(size), if lit { Color32::BLACK } else { TEXT });
}

/// A key with a small caption above its value ("QUANTIZE" / "1 BAR").
pub(super) fn key2(p: &egui::Painter, r: Rect, caption: &str, value: &str, lit: bool, u: f32) {
    panel(p, r, if lit { ACCENT } else { PANEL }, if lit { ACCENT } else { EDGE });
    let c = if lit { Color32::BLACK } else { DIM };
    p.text(pos2(r.center().x, r.top() + r.height() * 0.3), Align2::CENTER_CENTER, caption, font(1.8 * u), c);
    p.text(pos2(r.center().x, r.top() + r.height() * 0.68), Align2::CENTER_CENTER, fit(value, r.width() - 0.6 * u, 2.6 * u), font(2.6 * u),
           if lit { Color32::BLACK } else { TEXT });
}

pub(super) fn play_glyph(p: &egui::Painter, c: Pos2, s: f32, color: Color32) {
    p.add(Shape::convex_polygon(vec![pos2(c.x - s * 0.45, c.y - s * 0.55), pos2(c.x + s * 0.6, c.y), pos2(c.x - s * 0.45, c.y + s * 0.55)], color, Stroke::NONE));
}

pub(super) fn stop_glyph(p: &egui::Painter, c: Pos2, s: f32, color: Color32) {
    p.rect_filled(Rect::from_center_size(c, vec2(s, s)), Rounding::same(s * 0.12), color);
}

/// Text cut to fit `w` points at `size` (a rough per-character width).
pub(super) fn fit(s: &str, w: f32, size: f32) -> String {
    let max = ((w / (size * 0.52)).floor() as usize).max(2);
    if s.chars().count() <= max { s.to_string() } else { s.chars().take(max - 1).collect::<String>() + "…" }
}

/// Split `r` into `n` columns with `gap` between them.
pub(super) fn cols(r: Rect, n: usize, gap: f32) -> Vec<Rect> {
    let w = (r.width() - gap * (n as f32 - 1.0)) / n as f32;
    (0..n).map(|i| Rect::from_min_size(pos2(r.left() + i as f32 * (w + gap), r.top()), vec2(w, r.height()))).collect()
}

// ── X-PAD state ───────────────────────────────────────────────────────────────

pub(super) struct XPad {
    /// The pad the ROLL strip rolls when no pad is held (the last one hit).
    selected: usize,
    /// The roll division each pad was last sent (0 = not rolling).
    pub rolling: [f32; PADS],
    /// ROLL HOLD: the division each pad keeps rolling at after the fingers
    /// lift (0 = not held).
    latched:  [f32; PADS],
    /// Pitch bend, semitones.
    pitch:    f32,
    /// The finger bending: (id, y where it landed, pitch then).
    grab:     Option<(u64, f32, f32)>,
    /// Engine hit counters last seen, and when each pad last flashed.
    seen:     [u32; PADS],
    flash:    [Option<Instant>; PADS],
}

/// The SAMPLER's bottom panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PanelMode { Mix, Browse, Clip }

// ── GROOVE ────────────────────────────────────────────────────────────────────

pub struct Groove {
    pub tab:                 Tab,
    /// The app has its CDJ player (`crate::cdj_enabled`): the DECK tab, the
    /// DECK clock source and CAPTURE exist only then.
    pub(super) cdj:          bool,
    /// Pro DJ Link, for the LINK page (None in tests without a network).
    pub(super) link:         Option<Arc<crate::prodj::LinkState>>,
    pub(super) linkview:     super::linkview::LinkView,
    pub(super) ctl:          Control,
    pub(super) clock:        Follower,
    pub(super) slots:        [[Option<Slot>; SCENES]; TRACKS],
    pub(super) loading:      [[bool; SCENES]; TRACKS],
    pub(super) gain:         [f32; TRACKS],
    pub(super) mute:         [bool; TRACKS],
    pub(super) quantize:     f32,
    pub(super) route34:      bool,
    pub(super) xpad_gain:    f32,
    pub(super) sampler_gain: f32,
    pub(super) preview_gain: f32,
    pub(super) preview_on:   bool,
    pub(super) hit_quant:    f32,
    /// X-PAD ROLL HOLD: rolls keep going after the fingers lift, until it
    /// is pressed again.
    pub(super) roll_hold:    bool,
    /// SLOTS: SELECT — a tap selects without launching.
    pub(super) select_mode:  bool,
    /// The selected slot (LOAD, CAPTURE and the CLIP panel act on it).
    pub(super) sel:          (usize, usize),
    pub(super) panel:        PanelMode,
    pub(super) browser:      Browser,
    pub(super) warper:       Warper,
    /// The tempo last seen and since when (KEY-LOCK renders wait for it to settle).
    pub(super) tempo_seen:   (f64, Instant),
    pub(super) msg_tx:       mpsc::Sender<Msg>,
    msg_rx:                  mpsc::Receiver<Msg>,
    pub(super) touches:      Touches,
    pub(super) xpad:         XPad,
    /// SAMPLER gestures in progress (see `sampler.rs`).
    pub(super) list_grab:    Option<super::sampler::ListGrab>,
    pub(super) marker:       Option<super::sampler::MarkerGrab>,
    /// Fingers holding a launched slot: (finger, track, scene), for GATE.
    pub(super) slot_fingers: Vec<(u64, usize, usize)>,
    /// The file being previewed, and the last tap in the list (double tap).
    pub(super) preview_path: Option<PathBuf>,
    pub(super) last_tap:     Option<(PathBuf, Instant)>,
    dirty:                   Option<Instant>,
    notice:                  Option<(String, Instant)>,
    level:                   f32,
    pub(super) loops_dir:    PathBuf,
}

impl Groove {
    pub fn new(ctl: Control, cdj: bool, link: Option<Arc<crate::prodj::LinkState>>) -> Self {
        let s = Session::load();
        let (msg_tx, msg_rx) = mpsc::channel();
        let loops_dir = clips::loops_dir();
        // Without the CDJ player the app opens on LINK.
        let tab = match Tab::from_env() { Tab::Deck if !cdj => Tab::Link, t => t };
        let pick = if !cdj && s.pick == clock::Pick::Deck { clock::Pick::Auto } else { s.pick };
        let mut g = Groove {
            tab,
            cdj,
            link,
            linkview: super::linkview::LinkView::new(s.link_span_s, s.link_fetch),
            clock: Follower::new(pick, s.internal_bpm, s.offset_ms),
            ctl,
            slots: std::array::from_fn(|_| std::array::from_fn(|_| None)),
            loading: [[false; SCENES]; TRACKS],
            gain: s.track_gain.map(|g| g.clamp(0.0, 1.0)),
            mute: s.track_mute,
            quantize: s.quantize,
            route34: s.route34,
            xpad_gain: s.xpad_gain.clamp(0.0, 1.0),
            sampler_gain: s.sampler_gain.clamp(0.0, 1.0),
            preview_gain: s.preview_gain.clamp(0.0, 1.0),
            preview_on: s.preview_on,
            hit_quant: s.hit_quant,
            roll_hold: false,
            select_mode: false,
            sel: (0, 0),
            panel: PanelMode::Mix,
            browser: Browser::new(&loops_dir),
            warper: Warper::new(),
            tempo_seen: (s.internal_bpm, Instant::now()),
            msg_tx,
            msg_rx,
            touches: Touches::default(),
            xpad: XPad { selected: 0, rolling: [0.0; PADS], latched: [0.0; PADS], pitch: 0.0, grab: None, seen: [0; PADS], flash: [None; PADS] },
            list_grab: None,
            marker: None,
            slot_fingers: Vec::new(),
            preview_path: None,
            last_tap: None,
            dirty: None,
            notice: None,
            level: 0.0,
            loops_dir,
        };
        g.push_settings();
        let sr = g.ctl.sample_rate();
        let mut files = Vec::new();
        for slot in s.slots.iter().filter(|x| Session::valid(x)) {
            match &slot.source {
                SlotSource::Demo(d) => {
                    if let Some((name, audio, mut set)) = clips::demo(*d, &g.ctl.kit, sr) {
                        if let Some(saved) = &slot.settings { set = saved.clone(); }
                        else if slot.beats > 0.0 { set.bpm = clips::DEMO_BPM * slot.beats / 4.0; }
                        g.install(slot.track, slot.scene, Slot::new(name, Some(slot.source.clone()), audio, sr, set));
                    }
                }
                SlotSource::File(p) => {
                    g.loading[slot.track][slot.scene] = true;
                    // Older sessions saved only a length in beats.
                    let saved = slot.settings.clone().or_else(|| (slot.beats > 0.0).then(|| {
                        let mut s = Settings::default();
                        s.bpm = -slot.beats;          // resolved against the file's length on load
                        s
                    }));
                    files.push((slot.track, slot.scene, p.clone(), saved));
                }
            }
        }
        if !files.is_empty() {
            let tx = g.msg_tx.clone();
            let _ = std::thread::Builder::new().name("groove-load".into()).spawn(move || {
                for (t, s, p, saved) in files {
                    let result = clips::load_file(&p, sr, None).map_err(|e| format!("{e:#}"));
                    if tx.send(Msg::Loaded { track: t, scene: s, source: SlotSource::File(p), saved, result }).is_err() { return; }
                }
            });
        }
        g.dirty = None;
        // Dev: OPENDECK_GROOVE_SCENE=n launches scene n at start, and
        // OPENDECK_GROOVE_PANEL=browse|clip opens that panel (captures).
        if let Some(n) = std::env::var("OPENDECK_GROOVE_SCENE").ok().and_then(|v| v.parse::<usize>().ok()).filter(|n| (1..=SCENES).contains(n)) {
            g.launch_scene(n - 1);
            g.sel = (0, n - 1);
        }
        g.panel = match std::env::var("OPENDECK_GROOVE_PANEL").as_deref() { Ok("browse") => PanelMode::Browse, Ok("clip") => PanelMode::Clip, _ => PanelMode::Mix };
        // Dev: OPENDECK_GROOVE_BPM sets the INTERNAL tempo for this run.
        if let Some(b) = std::env::var("OPENDECK_GROOVE_BPM").ok().and_then(|v| v.parse::<f64>().ok()).filter(|b| (40.0..=250.0).contains(b)) {
            g.clock.internal_bpm = b;
        }
        log::info!("groove: X-PAD and sampler ready ({} Hz, {} output channels); loops from {}", sr, g.ctl.shared.channels, g.loops_dir.display());
        g
    }

    pub(super) fn mark_dirty(&mut self) { self.dirty.get_or_insert_with(Instant::now); }

    pub(super) fn note(&mut self, msg: impl Into<String>) {
        let m = msg.into();
        log::info!("groove: {m}");
        self.notice = Some((m, Instant::now() + Duration::from_secs(4)));
    }

    /// Mirror the settings into the engine's atomics.
    fn push_settings(&self) {
        let sh = &self.ctl.shared;
        Shared::set_f32(&sh.quantize, self.quantize);
        Shared::set_f32(&sh.hit_quant, self.hit_quant);
        Shared::set_f32(&sh.xpad_gain, self.xpad_gain);
        Shared::set_f32(&sh.sampler_gain, self.sampler_gain);
        Shared::set_f32(&sh.preview_gain, self.preview_gain);
        sh.route.store(self.route34 as u32, Ordering::Relaxed);
        for t in 0..TRACKS { Shared::set_f32(&sh.track_gain[t], if self.mute[t] { 0.0 } else { self.gain[t] }); }
    }

    fn session(&self) -> Session {
        let mut slots = Vec::new();
        for t in 0..TRACKS {
            for s in 0..SCENES {
                if let Some(sl) = &self.slots[t][s] {
                    if let Some(src) = &sl.source {
                        slots.push(SavedSlot { track: t, scene: s, source: src.clone(), beats: sl.beats(), settings: Some(sl.s.clone()) });
                    }
                }
            }
        }
        Session {
            slots, track_gain: self.gain, track_mute: self.mute, quantize: self.quantize, route34: self.route34,
            xpad_gain: self.xpad_gain, sampler_gain: self.sampler_gain, preview_gain: self.preview_gain, preview_on: self.preview_on,
            hit_quant: self.hit_quant, pick: self.clock.pick, internal_bpm: self.clock.internal_bpm,
            offset_ms: self.clock.offset_ms, link_span_s: self.linkview.span_s, link_fetch: self.linkview.fetch,
        }
    }

    /// Fill a slot (a playing clip there stops) and tell the engine.
    pub(super) fn install(&mut self, t: usize, s: usize, mut slot: Slot) {
        let bpm = self.clock.bpm;
        let clip = Arc::new(slot.clip(bpm));
        slot.sent = Some(slot.plays(bpm));
        self.slots[t][s] = Some(slot);
        self.loading[t][s] = false;
        self.ctl.send(Cmd::SetClip { track: t as u8, scene: s as u8, clip: Some(clip) });
        self.mark_dirty();
    }

    /// A slot's settings changed: the engine swaps to the new clip without
    /// stopping it.
    pub(super) fn update(&mut self, t: usize, s: usize) {
        let bpm = self.clock.bpm;
        let Some(sl) = &mut self.slots[t][s] else { return };
        let clip = Arc::new(sl.clip(bpm));
        sl.sent = Some(sl.plays(bpm));
        self.ctl.send(Cmd::Swap { track: t as u8, scene: s as u8, clip });
        self.mark_dirty();
    }

    pub(super) fn clear_slot(&mut self, t: usize, s: usize) {
        self.slots[t][s] = None;
        self.ctl.send(Cmd::SetClip { track: t as u8, scene: s as u8, clip: None });
        self.mark_dirty();
    }

    /// Decode a file into a slot, off the UI thread.
    pub(super) fn load_file_into(&mut self, t: usize, s: usize, path: PathBuf) {
        self.loading[t][s] = true;
        let tx = self.msg_tx.clone();
        let sr = self.ctl.sample_rate();
        let hint = Some(self.clock.bpm);
        let _ = std::thread::Builder::new().name("groove-load".into()).spawn(move || {
            let result = clips::load_file(&path, sr, hint).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Loaded { track: t, scene: s, source: SlotSource::File(path), saved: None, result });
        });
    }

    /// Audition a file on the preview voice (its first 30 s, as recorded).
    pub(super) fn preview(&mut self, path: PathBuf) {
        self.preview_path = Some(path.clone());
        let tx = self.msg_tx.clone();
        let sr = self.ctl.sample_rate();
        let _ = std::thread::Builder::new().name("groove-preview".into()).spawn(move || {
            let result = clips::decode_head(&path, sr, 30.0).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Preview { path, result });
        });
    }

    pub(super) fn stop_preview(&mut self) {
        self.preview_path = None;
        self.ctl.send(Cmd::Preview(None));
    }

    /// CAPTURE: the deck's active loop into a slot, and into the Loops
    /// folder as a WAV so it is there next launch.
    pub(super) fn capture(&mut self, t: usize, s: usize, d: &DeckInfo) {
        let Some((a, b)) = d.loop_region else { self.note("CAPTURE: set a loop on the deck first"); return };
        let secs = (b.saturating_sub(a)) as f64 / d.ch.max(1) as f64 / d.sr.max(1) as f64;
        let beats = if d.loop_beats > 0.0 { d.loop_beats as f64 }
            else if let Some(bpm) = d.grid_bpm { ((secs * bpm / 60.0) * 4.0).round().max(1.0) / 4.0 }
            else { clips::guess_beats(secs, Some(self.clock.bpm)) };
        let Some(audio) = clips::capture(&d.track, d.ch, a as usize, b as usize) else { self.note("CAPTURE: the loop is too short"); return };
        let bpm = 60.0 * beats / secs.max(1e-3);
        let title: String = d.title.chars().map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { '_' }).take(40).collect();
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() % 100_000).unwrap_or(0);
        let label = if beats.fract() == 0.0 { format!("{beats:.0}") } else { format!("{beats}") };
        let file = self.loops_dir.join(format!("{} {}b {:.2}bpm {stamp}.wav", title.trim(), label, bpm));
        let name = format!("{} {}b", fit(title.trim(), 200.0, 10.0), label);
        // Written off the UI thread; the slot then remembers the file.
        let (tx, sr, path, wav) = (self.msg_tx.clone(), d.sr, file.clone(), audio.clone());
        let _ = std::thread::Builder::new().name("groove-wav".into()).spawn(move || {
            let result = clips::write_wav(&path, &wav, sr).map(|_| path).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Captured { track: t, scene: s, result });
        });
        let set = Settings::looped(secs, beats);
        self.install(t, s, Slot::new(name, None, audio, d.sr, set));
        self.note(format!("CAPTURED {label} beats → {}", file.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default()));
    }

    /// Once a frame, on every page: follow the beat, free old clips, take in
    /// finished loads and KEY-LOCK renders, ask for new ones, save now and then.
    pub fn tick(&mut self, inputs: &clock::Inputs) {
        self.clock.tick(&self.ctl.shared, inputs);
        self.ctl.collect_trash();
        let sr = self.ctl.sample_rate();
        while let Ok(m) = self.msg_rx.try_recv() {
            match m {
                Msg::Loaded { track, scene, source, saved, result } => match result {
                    Ok(l) => {
                        let secs = l.audio.len() as f64 / 2.0 / sr.max(1) as f64;
                        let set = match saved {
                            // An older session's length in beats.
                            Some(s) if s.bpm < 0.0 => Settings { bpm: 60.0 * -s.bpm / secs.max(1e-3), ..l.settings },
                            Some(s) => s,
                            None => l.settings,
                        };
                        let kind = if set.warp == clips::Warp::Off { "one-shot" } else { "loop" };
                        log::info!("groove: {} → {}·{} ({kind}, {:.2} BPM, {:.2} beats)", l.name, track + 1, scene + 1, set.bpm,
                                   (set.end_s - set.start_s) * set.bpm / 60.0);
                        self.install(track, scene, Slot::new(l.name, Some(source), l.audio, sr, set));
                    }
                    Err(e) => {
                        self.loading[track][scene] = false;
                        self.note(format!("could not load: {e}"));
                    }
                },
                Msg::Captured { track, scene, result } => match result {
                    Ok(path) => if let Some(sl) = &mut self.slots[track][scene] {
                        if sl.source.is_none() { sl.source = Some(SlotSource::File(path)); self.dirty.get_or_insert_with(Instant::now); }
                    },
                    Err(e) => self.note(format!("capture not saved: {e}")),
                },
                Msg::Preview { path, result } => {
                    if self.preview_path.as_ref() != Some(&path) || !self.preview_on { continue; }
                    match result {
                        Ok(audio) => {
                            let mut c = Clip::new(audio, 1.0);
                            c.synced = false;
                            c.looped = false;
                            self.ctl.send(Cmd::Preview(Some(Arc::new(c))));
                        }
                        Err(e) => self.note(format!("could not preview: {e}")),
                    }
                }
            }
        }
        // KEY-LOCK renders coming back.
        while let Ok(d) = self.warper.rx.try_recv() {
            let Some(sl) = &mut self.slots[d.track][d.scene] else { continue };
            if sl.key != d.key { continue; }
            if sl.pending.map_or(false, |(k, b)| k == d.key && (b - d.bpm).abs() < 1e-9) { sl.pending = None; }
            sl.warped = Some(Warped { key: d.key, bpm: d.bpm, audio: Arc::new(d.audio) });
        }
        // The engine plays what each KEY-LOCK slot should at this tempo: a
        // render that came in, or the file itself back at its own tempo.
        let bpm = self.clock.bpm;
        for t in 0..TRACKS {
            for s in 0..SCENES {
                let Some(sl) = &mut self.slots[t][s] else { continue };
                if sl.s.warp != clips::Warp::KeyLock { continue; }
                let now = sl.plays(bpm);
                if sl.sent != Some(now) {
                    sl.sent = Some(now);
                    let clip = Arc::new(sl.clip(bpm));
                    self.ctl.send(Cmd::Swap { track: t as u8, scene: s as u8, clip });
                }
            }
        }
        // Ask for renders once the tempo has settled: playing clips first.
        if (bpm - self.tempo_seen.0).abs() > 0.02 { self.tempo_seen = (bpm, Instant::now()); }
        if self.tempo_seen.1.elapsed() > Duration::from_millis(400) {
            let mut order: Vec<(usize, usize)> = (0..TRACKS).flat_map(|t| (0..SCENES).map(move |s| (t, s))).collect();
            let live: Vec<(Option<u8>, Option<u32>)> = (0..TRACKS).map(|t| self.ctl.track(t)).collect();
            order.sort_by_key(|&(t, s)| {
                let (p, q) = live[t];
                !(p == Some(s as u8) || q == Some(s as u32))
            });
            for (t, s) in order {
                let Some(sl) = &mut self.slots[t][s] else { continue };
                if !sl.wants_render(bpm) { continue; }
                self.warper.submit(sl.job(t, s, bpm));
                sl.pending = Some((sl.key, bpm));
            }
        }
        let lv = Shared::get_f32(&self.ctl.shared.level);
        self.level = lv.max(self.level * 0.86);
        if self.dirty.map_or(false, |t| t.elapsed() > Duration::from_millis(1500)) {
            self.dirty = None;
            self.session().save();
        }
        Shared::set_f32(&self.ctl.shared.pitch, self.xpad.pitch);
    }

    /// Redraw at the display rate while a GROOVE page is up (the beat lights
    /// and clip progress move).
    pub fn wants_full_rate(&self) -> bool { self.tab != Tab::Deck }

    pub fn set_tab(&mut self, t: Tab) {
        if t == self.tab || (t == Tab::Deck && !self.cdj) { return; }
        if self.tab == Tab::XPad { self.release_xpad(); }
        if self.tab == Tab::Sampler { self.stop_preview(); }
        self.touches.clear();
        self.list_grab = None;
        self.marker = None;
        self.tab = t;
    }

    /// Leaving X-PAD: rolls a finger was making stop; HELD rolls, and the
    /// pitch, carry on while another page is up.
    fn release_xpad(&mut self) {
        for p in 0..PADS {
            let keep = if self.roll_hold { self.xpad.latched[p] } else { 0.0 };
            if (self.xpad.rolling[p] - keep).abs() > 1e-6 {
                self.ctl.send(Cmd::Roll { pad: p as u8, div: keep });
                self.xpad.rolling[p] = keep;
            }
        }
        self.xpad.grab = None;
    }

    /// A pad from the keyboard (1–4 on the X-PAD page).
    pub fn hit(&mut self, pad: usize) {
        if pad < PADS { self.ctl.send(Cmd::Hit { pad: pad as u8, vel: 1.0 }); self.xpad.selected = pad; }
    }

    // ── Tab bar ───────────────────────────────────────────────────────────────

    pub fn tab_bar(&mut self, ui: &mut Ui, r: Rect) {
        let p = ui.painter().clone();
        p.rect_filled(r, 0.0, BG);
        p.line_segment([r.left_bottom(), r.right_bottom()], Stroke::new(1.0f32, EDGE));
        let pad = 4.0;
        let h = r.height() - 2.0 * pad;
        let tw = (r.width() * 0.15).clamp(64.0, 132.0);
        let tabs: &[(Tab, &str)] = if self.cdj { &[(Tab::Deck, "DECK"), (Tab::Link, "LINK"), (Tab::XPad, "X-PAD"), (Tab::Sampler, "SAMPLER")] }
                                   else { &[(Tab::Link, "LINK"), (Tab::XPad, "X-PAD"), (Tab::Sampler, "SAMPLER")] };
        for (k, &(t, label)) in tabs.iter().enumerate() {
            let tr = Rect::from_min_size(pos2(r.left() + pad + k as f32 * (tw + pad), r.top() + pad), vec2(tw, h));
            let resp = ui.interact(tr, ui.id().with(("groove-tab", k)), egui::Sense::click());
            key(&p, tr, label, self.tab == t, (h * 0.42).min(15.0));
            if resp.clicked() { self.set_tab(t); }
        }
        // Right: what GROOVE is doing, visible from the deck too.
        let beat = self.ctl.beat_now();
        let right = r.right() - pad;
        let lights = Rect::from_min_size(pos2(right - 4.0 * 14.0, r.center().y - 5.0), vec2(4.0 * 14.0, 10.0));
        self.beat_lights(&p, lights, beat);
        let playing = (0..TRACKS).filter(|&t| self.ctl.track(t).0.is_some()).count();
        let text = format!("{:.1} BPM  {}", self.clock.bpm, self.clock.source.label());
        let tx = lights.left() - 10.0;
        p.text(pos2(tx, r.center().y), Align2::RIGHT_CENTER, &text, font((h * 0.4).min(14.0)), TEXT);
        if playing > 0 {
            let x = tx - text.len() as f32 * (h * 0.4).min(14.0) * 0.56 - 26.0;
            play_glyph(&p, pos2(x, r.center().y), 10.0, Color32::from_rgb(80, 214, 96));
            p.text(pos2(x + 9.0, r.center().y), Align2::LEFT_CENTER, playing.to_string(), font((h * 0.4).min(14.0)), TEXT);
        }
        let meter = Rect::from_min_size(pos2(lights.left(), r.bottom() - 6.0), vec2(lights.width() * self.level.min(1.0), 2.0));
        p.rect_filled(meter, 0.0, if self.level > 0.95 { Color32::RED } else { Color32::from_rgb(80, 214, 96) });
    }

    pub(super) fn beat_lights(&self, p: &egui::Painter, r: Rect, beat: f64) {
        let k = beat.rem_euclid(4.0).floor() as usize;
        let fr = beat.rem_euclid(1.0) as f32;
        for (i, c) in cols(r, 4, r.width() * 0.08).into_iter().enumerate() {
            let on = i == k;
            let col = if on {
                let base = if i == 0 { ACCENT } else { TEXT };
                base.gamma_multiply(1.0 - fr * 0.6)
            } else { Color32::from_gray(48) };
            p.rect_filled(c, Rounding::same(2.0), col);
        }
    }

    /// BPM, where it comes from, the beat, and the tempo keys that apply.
    pub(super) fn tempo_box(&mut self, ui: &Ui, fr: &Frame, r: Rect, u: f32) {
        let p = ui.painter();
        panel(p, r, PANEL, EDGE);
        let beat = self.ctl.beat_now();
        let left = Rect::from_min_max(r.min, pos2(r.left() + r.width() * 0.42, r.bottom()));
        p.text(pos2(left.left() + 1.6 * u, left.top() + left.height() * 0.4), Align2::LEFT_CENTER,
               format!("{:.1}", self.clock.bpm), font(4.8 * u), TEXT);
        p.text(pos2(left.left() + 1.6 * u, left.top() + left.height() * 0.8), Align2::LEFT_CENTER, "BPM", font(1.8 * u), DIM);
        let mid = Rect::from_min_max(pos2(left.right(), r.top()), pos2(r.left() + r.width() * 0.7, r.bottom()));
        let src = Rect::from_min_max(pos2(mid.left(), mid.top() + 0.8 * u), pos2(mid.right() - 0.8 * u, mid.center().y));
        // The source key cycles AUTO → LINK → DECK → INT; it shows what the
        // clock follows now under what was asked for.
        let pick = self.clock.pick;
        let caption = if pick == clock::Pick::Auto { "FOLLOW AUTO".to_string() } else { format!("{} ONLY", pick.label()) };
        let now = match self.clock.source { Source::Link(n) => format!("LINK P{n}"), Source::Deck => "DECK".into(), Source::Internal => "INTERNAL".into() };
        panel(p, src, PANEL, EDGE);
        p.text(pos2(src.center().x, src.top() + src.height() * 0.3), Align2::CENTER_CENTER, caption, font(1.5 * u), DIM);
        p.text(pos2(src.center().x, src.top() + src.height() * 0.68), Align2::CENTER_CENTER, fit(&now, src.width(), 2.1 * u), font(2.1 * u), TEXT);
        if fr.pressed(src) {
            // No CDJ player, no DECK to follow.
            let mut next = pick.next();
            if next == clock::Pick::Deck && !self.cdj { next = next.next(); }
            self.clock.pick = next;
            self.mark_dirty();
        }
        let lights = Rect::from_min_max(pos2(mid.left() + 0.4 * u, mid.center().y + 1.2 * u), pos2(mid.right() - 1.2 * u, mid.bottom() - 1.4 * u));
        self.beat_lights(p, lights, beat);
        // Right: INTERNAL → − TAP +; LINK → the latency offset ± ms.
        let right = Rect::from_min_max(pos2(mid.right(), r.top() + 0.8 * u), pos2(r.right() - 0.8 * u, r.bottom() - 0.8 * u));
        let [a, b, c]: [Rect; 3] = cols(right, 3, 0.6 * u).try_into().unwrap();
        match self.clock.source {
            Source::Internal => {
                key(p, a, "−", false, 3.0 * u);
                key(p, b, "TAP", false, 2.2 * u);
                key(p, c, "+", false, 3.0 * u);
                if fr.pressed(a) { self.clock.nudge_bpm(-0.5); self.mark_dirty(); }
                if fr.pressed(c) { self.clock.nudge_bpm(0.5); self.mark_dirty(); }
                if fr.pressed(b) {
                    self.clock.tap(Instant::now());
                    // Nothing playing: the first TAP starts the bar.
                    if !self.anything_playing() { self.ctl.send(Cmd::ResetBar); }
                    self.mark_dirty();
                }
            }
            Source::Link(_) => {
                key(p, a, "−", false, 3.0 * u);
                p.text(b.center() - vec2(0.0, 0.9 * u), Align2::CENTER_CENTER, format!("{:+.0}ms", self.clock.offset_ms), font(2.2 * u), TEXT);
                p.text(b.center() + vec2(0.0, 1.6 * u), Align2::CENTER_CENTER, "OFFSET", font(1.5 * u), DIM);
                key(p, c, "+", false, 3.0 * u);
                if fr.pressed(a) { self.clock.offset_ms = (self.clock.offset_ms - 2.0).max(-100.0); self.mark_dirty(); }
                if fr.pressed(c) { self.clock.offset_ms = (self.clock.offset_ms + 2.0).min(100.0); self.mark_dirty(); }
            }
            Source::Deck => {
                p.text(right.center(), Align2::CENTER_CENTER, "FOLLOWING\nTHE DECK", font(1.9 * u), DIM);
            }
        }
    }

    /// Something is sounding or queued (holds the screen awake).
    pub fn busy(&self) -> bool { self.anything_playing() }

    pub(super) fn anything_playing(&self) -> bool {
        (0..TRACKS).any(|t| { let (p, q) = self.ctl.track(t); p.is_some() || q.is_some() }) || self.xpad.rolling.iter().any(|d| *d > 0.0)
    }

    /// A horizontal level fader driven by fingers; returns the new value if moved.
    pub(super) fn hfader(&self, p: &egui::Painter, r: Rect, label: &str, v: f32, u: f32) -> Option<f32> {
        panel(p, r, PANEL, EDGE);
        let inner = r.shrink(0.8 * u);
        let fill = Rect::from_min_size(inner.min, vec2(inner.width() * v.clamp(0.0, 1.0), inner.height()));
        p.rect_filled(fill, Rounding::same(3.0), Color32::from_rgb(70, 74, 84));
        p.text(inner.left_center() + vec2(1.0 * u, 0.0), Align2::LEFT_CENTER, label, font(2.0 * u), TEXT);
        p.text(inner.right_center() - vec2(1.0 * u, 0.0), Align2::RIGHT_CENTER, format!("{:.0}", v * 100.0), font(2.0 * u), TEXT);
        self.touches.holding(r).next().map(|f| ((f.pos.x - inner.left()) / inner.width()).clamp(0.0, 1.0))
    }

    // ── Pages ─────────────────────────────────────────────────────────────────

    /// Draw the page for the current tab over `r` (the whole area under the
    /// tab bar).
    pub fn page(&mut self, ui: &mut Ui, r: Rect, deck: Option<&DeckInfo>) {
        ui.painter().rect_filled(r, 0.0, BG);
        let fr = self.touches.update(ui);
        match self.tab {
            Tab::Link => self.link_page(ui, &fr, r),
            Tab::XPad => self.xpad_page(ui, &fr, r),
            Tab::Sampler => self.sampler_page(ui, &fr, r, deck),
            Tab::Deck => {}
        }
        match self.notice.as_ref().filter(|(_, until)| Instant::now() < *until).map(|(m, _)| m.clone()) {
            Some(m) => {
                let p = ui.painter();
                let u = (r.width().min(r.height() * 0.8)) / 100.0;
                let nr = Rect::from_center_size(pos2(r.center().x, r.top() + 16.0 * u), vec2(r.width() * 0.8, 6.0 * u));
                panel(p, nr, Color32::from_rgb(40, 34, 20), ACCENT);
                p.text(nr.center(), Align2::CENTER_CENTER, fit(&m, nr.width(), 2.4 * u), font(2.4 * u), TEXT);
            }
            None => self.notice = None,
        }
    }

    fn xpad_page(&mut self, ui: &Ui, fr: &Frame, r: Rect) {
        let p = ui.painter().clone();
        let (u, _) = unit(r);
        let m = 2.4 * u;
        let inner = r.shrink(m);
        // Header: title, tempo, level.
        let header = Rect::from_min_size(inner.min, vec2(inner.width(), 11.0 * u));
        let title = Rect::from_min_size(header.min, vec2(header.width() * 0.18, header.height()));
        p.text(title.left_center(), Align2::LEFT_CENTER, "X-PAD", font(4.2 * u), ACCENT);
        let tempo = Rect::from_min_max(pos2(title.right(), header.top()), pos2(header.left() + header.width() * 0.74, header.bottom()));
        self.tempo_box(ui, fr, tempo, u);
        let lvl = Rect::from_min_max(pos2(tempo.right() + m, header.top() + 1.5 * u), pos2(header.right(), header.bottom() - 1.5 * u));
        if let Some(v) = self.hfader(&p, lvl, "LEVEL", self.xpad_gain, u) {
            self.xpad_gain = v; Shared::set_f32(&self.ctl.shared.xpad_gain, v); self.mark_dirty();
        }

        // Bottom: options row, then the ROLL strip above it.
        let opts = Rect::from_min_max(pos2(inner.left(), inner.bottom() - 9.0 * u), inner.max);
        let roll = Rect::from_min_max(pos2(inner.left(), opts.top() - m - 15.0 * u), pos2(inner.right(), opts.top() - m));
        // (room above the strip for its caption)
        let body = Rect::from_min_max(pos2(inner.left(), header.bottom() + m), pos2(inner.right(), roll.top() - m - 2.4 * u));
        // The PITCH strip on the left, the pads beside it.
        let pitch_w = (13.0 * u).max(body.width() * 0.11);
        let pitch_r = Rect::from_min_max(body.min, pos2(body.left() + pitch_w, body.bottom()));
        let pads_r = Rect::from_min_max(pos2(pitch_r.right() + m, body.top()), body.max);

        // Pads: 2 × 2 in portrait, 1 × 4 in landscape.
        let pad_rects: Vec<Rect> = if pads_r.width() > pads_r.height() * 1.7 {
            cols(pads_r, PADS, m)
        } else {
            let rows = [Rect::from_min_max(pads_r.min, pos2(pads_r.right(), pads_r.center().y - m * 0.5)),
                        Rect::from_min_max(pos2(pads_r.left(), pads_r.center().y + m * 0.5), pads_r.max)];
            rows.iter().flat_map(|row| cols(*row, 2, m)).collect()
        };

        // Who is holding what.
        let roll_finger = self.touches.holding(roll).next().copied();
        let held: Vec<usize> = (0..PADS).filter(|&k| self.touches.holding(pad_rects[k]).next().is_some()).collect();
        let div = roll_finger.map(|f| {
            let k = (((f.pos.x - roll.left()) / roll.width()) * ROLL_DIVS.len() as f32).floor().clamp(0.0, ROLL_DIVS.len() as f32 - 1.0) as usize;
            (k, ROLL_DIVS[k].0)
        });
        let rolling_set: Vec<usize> = match div {
            Some(_) if !held.is_empty() => held.clone(),
            Some(_) => vec![self.xpad.selected],
            None => vec![],
        };
        // HOLD keeps one roll going and it follows the pads: what a finger
        // is rolling now replaces what was held; with no finger on the
        // strip, a tap on another pad moves the held roll there (same
        // division) and a tap on the held pad stops it.
        let mut unlatched = [false; PADS];
        if self.roll_hold {
            match div {
                Some((_, d)) => {
                    self.xpad.latched = [0.0; PADS];
                    for &k in &rolling_set { self.xpad.latched[k] = d; }
                }
                None => {
                    for k in 0..PADS {
                        if !fr.pressed(pad_rects[k]) { continue; }
                        if self.xpad.latched[k] > 0.0 {
                            self.xpad.latched[k] = 0.0;
                            unlatched[k] = true;
                        } else if let Some(d) = self.xpad.latched.iter().copied().find(|d| *d > 0.0) {
                            self.xpad.latched = [0.0; PADS];
                            self.xpad.latched[k] = d;
                        }
                    }
                }
            }
        }
        for k in 0..PADS {
            let tapped = fr.pressed(pad_rects[k]);
            let unlatch = unlatched[k];
            let live = match div { Some((_, d)) if rolling_set.contains(&k) => d, _ => 0.0 };
            let want = if live > 0.0 { live } else if self.roll_hold { self.xpad.latched[k] } else { 0.0 };
            let starting = want > 0.0 && self.xpad.rolling[k] == 0.0;
            if (want - self.xpad.rolling[k]).abs() > 1e-6 {
                self.ctl.send(Cmd::Roll { pad: k as u8, div: want });
                self.xpad.rolling[k] = want;
            }
            // A tap is a hit, unless the same press started (or stopped) a
            // roll, or the pad is rolling anyway.
            if tapped && !starting && !unlatch && want == 0.0 {
                self.ctl.send(Cmd::Hit { pad: k as u8, vel: 1.0 });
            }
            if tapped { self.xpad.selected = k; }
        }

        // Flash on every hit the engine actually played (rolls included).
        let now = Instant::now();
        for k in 0..PADS {
            let n = self.ctl.shared.pad_hits[k].load(Ordering::Relaxed);
            if n != self.xpad.seen[k] { self.xpad.seen[k] = n; self.xpad.flash[k] = Some(now); }
        }
        for (k, pr) in pad_rects.iter().enumerate() {
            let age = self.xpad.flash[k].map_or(1.0, |t| (now.duration_since(t).as_secs_f32() / 0.18).min(1.0));
            let glow = 1.0 - age;
            let fill = shade(PAD_RGB[k], 0.22 + 0.7 * glow);
            let edge = if held.contains(&k) { Color32::WHITE } else if k == self.xpad.selected { shade(PAD_RGB[k], 1.0) } else { shade(PAD_RGB[k], 0.5) };
            p.rect(*pr, Rounding::same(1.6 * u), fill, Stroke::new(if held.contains(&k) { 3.0f32 } else { 2.0 }, edge));
            let size = (pr.height().min(pr.width()) * 0.16).min(9.0 * u);
            p.text(pr.center(), Align2::CENTER_CENTER, NAMES[k], font(size), if glow > 0.5 { Color32::BLACK } else { TEXT });
            let sub = if self.xpad.rolling[k] > 0.0 {
                let lbl = ROLL_DIVS.iter().find(|(d, _)| (*d - self.xpad.rolling[k]).abs() < 1e-6).map_or("", |(_, l)| *l);
                let held_roll = self.roll_hold && self.xpad.latched[k] > 0.0;
                format!("ROLL {lbl}{}", if held_roll { " · HELD" } else { "" })
            } else if k == self.xpad.selected { "SELECTED".to_string() } else { String::new() };
            if !sub.is_empty() {
                p.text(pos2(pr.center().x, pr.bottom() - pr.height() * 0.14), Align2::CENTER_CENTER, sub, font(size * 0.38), if glow > 0.5 { Color32::BLACK } else { DIM });
            }
            p.text(pr.left_top() + vec2(1.4 * u, 1.2 * u), Align2::LEFT_TOP, (k + 1).to_string(), font(2.0 * u), shade(PAD_RGB[k], 0.8));
        }

        // ROLL strip.
        panel(&p, roll, PANEL, EDGE);
        let segs = cols(roll.shrink(0.6 * u), ROLL_DIVS.len(), 0.5 * u);
        let roll_rgb = rolling_set.first().map_or((255, 140, 0), |&k| PAD_RGB[k]);
        for (k, (sr, (d, lbl))) in segs.iter().zip(ROLL_DIVS.iter()).enumerate() {
            let on = div.map_or(false, |(i, _)| i == k);
            // A division a HELD roll is running at stays lit (dimmer).
            let held_here = (0..PADS).find(|&pd| self.roll_hold && (self.xpad.latched[pd] - d).abs() < 1e-6);
            let fill = if on { shade(roll_rgb, 1.0) }
                else if let Some(pd) = held_here { shade(PAD_RGB[pd], 0.55) }
                else { Color32::from_gray(34) };
            p.rect_filled(*sr, Rounding::same(0.8 * u), fill);
            p.text(sr.center(), Align2::CENTER_CENTER, *lbl, font(3.6 * u), if on || held_here.is_some() { Color32::BLACK } else { TEXT });
        }
        let hint = if self.roll_hold {
            "ROLL · HOLD ON — the roll keeps going; tap another pad to move it there, tap the held pad (or HOLD) to stop"
        } else {
            "ROLL — hold a pad and touch a division (or touch one alone to roll the selected pad)"
        };
        p.text(pos2(roll.left() + 1.2 * u, roll.top() - 0.4 * u), Align2::LEFT_BOTTOM, hint, font(1.8 * u), DIM);

        // PITCH strip: drag up/down, ±12 semitones; it stays where it is
        // left (RESET brings it back to 0).
        panel(&p, pitch_r, PANEL, EDGE);
        let track = Rect::from_min_max(pos2(pitch_r.left() + pitch_r.width() * 0.3, pitch_r.top() + 6.0 * u),
                                       pos2(pitch_r.right() - pitch_r.width() * 0.3, pitch_r.bottom() - 6.0 * u));
        p.rect_filled(track, Rounding::same(track.width() * 0.5), Color32::from_gray(30));
        let y_of = |st: f32| track.center().y - st / 12.0 * track.height() * 0.5;
        for st in [-12.0f32, -6.0, 0.0, 6.0, 12.0] {
            let y = y_of(st);
            p.line_segment([pos2(track.left() - 0.8 * u, y), pos2(track.right() + 0.8 * u, y)], Stroke::new(if st == 0.0 { 2.0f32 } else { 1.0 }, EDGE));
        }
        if let Some(f) = self.touches.holding(pitch_r).next().copied() {
            let (id, y0, v0) = match self.xpad.grab { Some(g) if g.0 == f.id => g, _ => (f.id, f.start.y, self.xpad.pitch) };
            self.xpad.grab = Some((id, y0, v0));
            self.xpad.pitch = (v0 + (y0 - f.pos.y) / (track.height() * 0.5) * 12.0).clamp(-12.0, 12.0);
        } else {
            self.xpad.grab = None;
        }
        let y = y_of(self.xpad.pitch);
        let knob = Rect::from_center_size(pos2(track.center().x, y), vec2(pitch_r.width() * 0.7, 3.2 * u));
        p.rect_filled(knob, Rounding::same(0.8 * u), if self.xpad.pitch.abs() > 0.05 { ACCENT } else { TEXT });
        p.text(pos2(pitch_r.center().x, pitch_r.top() + 1.6 * u), Align2::CENTER_TOP, "PITCH", font(2.0 * u), DIM);
        p.text(pos2(pitch_r.center().x, pitch_r.bottom() - 1.0 * u), Align2::CENTER_BOTTOM, format!("{:+.1}", self.xpad.pitch), font(2.4 * u), TEXT);

        // Options.
        // PITCH RESET first, under the strip.
        let [reset, hold, hq, spare]: [Rect; 4] = cols(opts, 4, m).try_into().unwrap();
        let held_rolls = (0..PADS).filter(|&k| self.xpad.latched[k] > 0.0).count();
        key2(&p, hold, "ROLL HOLD", if !self.roll_hold { "OFF" } else if held_rolls > 0 { "ON · ROLLING" } else { "ON" }, self.roll_hold, u);
        key2(&p, reset, "PITCH", "RESET", self.xpad.pitch.abs() > 0.05, u);
        let hq_lbl = HIT_QUANTS.iter().find(|(q, _)| (*q - self.hit_quant).abs() < 1e-6).map_or("OFF", |(_, l)| *l);
        key2(&p, hq, "HIT QUANTIZE", hq_lbl, self.hit_quant > 0.0, u);
        p.text(spare.center(), Align2::CENTER_CENTER, "tap = hit · hold + ROLL = roll\nHOLD keeps it rolling", font(1.8 * u), DIM);
        // HOLD off stops every held roll (the next frame sends the stops).
        if fr.pressed(hold) {
            self.roll_hold = !self.roll_hold;
            if !self.roll_hold { self.xpad.latched = [0.0; PADS]; }
        }
        if fr.pressed(reset) { self.xpad.pitch = 0.0; self.xpad.grab = None; }
        if fr.pressed(hq) {
            let k = HIT_QUANTS.iter().position(|(q, _)| (*q - self.hit_quant).abs() < 1e-6).unwrap_or(0);
            self.hit_quant = HIT_QUANTS[(k + 1) % HIT_QUANTS.len()].0;
            Shared::set_f32(&self.ctl.shared.hit_quant, self.hit_quant);
            self.mark_dirty();
        }
    }
}
