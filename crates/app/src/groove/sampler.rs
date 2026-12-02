//! The SAMPLER page: an 8 × 8 clip grid in the manner of a session view on a
//! pad controller, and under it the panels a DAW keeps beside its grid:
//!
//! - **MIX** — a fader per track and the sampler's master.
//! - **BROWSE** — places (Loops, Documents or Music, the deck's folder, USB
//!   drives), folders and files.  Tap a file to preview it, tap it again (or
//!   LOAD) to put it in the selected slot, or hold it and drag it onto any
//!   slot.
//! - **CLIP** — the selected slot's sample: its waveform with START / END
//!   markers (drag them, or drag the region to move it), WARP (OFF /
//!   RE-PITCH / KEY-LOCK), LOOP, LAUNCH mode, BPM ×2 / ÷2, TRANSPOSE, GAIN.
//!
//! A tap on a filled slot launches it and selects it; on an empty slot it
//! selects it and opens BROWSE.  SLOTS: SELECT makes taps select only (and
//! open CLIP).

use super::clips::Warp;
use super::engine::{Cmd, Launch, Shared, SCENES, STOP, TRACKS};
use super::ui::{cols, fit, font, key, key2, panel, play_glyph, shade, stop_glyph, DeckInfo, Frame, Groove, PanelMode,
                ACCENT, DIM, EDGE, PANEL, TEXT, TRACK_RGB};
use super::clock::Source;
use egui::{pos2, vec2, Align2, Color32, Pos2, Rect, Rounding, Stroke, Ui};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// LAUNCH QUANTIZE choices, beats.
const QUANTS: [(f32, &str); 5] = [(0.0, "NONE"), (1.0, "1 BEAT"), (4.0, "1 BAR"), (8.0, "2 BARS"), (16.0, "4 BARS")];
/// Holding a file this long without moving picks it up for dragging.
const PICK_UP: Duration = Duration::from_millis(350);
const DOUBLE_TAP: Duration = Duration::from_millis(450);

/// A finger in the browser's file list: scrolling, or (held still first)
/// carrying a file to a slot.
pub(super) struct ListGrab {
    id:      u64,
    x0:      f32,
    y0:      f32,
    scroll0: f32,
    row:     Option<usize>,
    t0:      Instant,
    moved:   bool,
    picked:  bool,
    pos:     Pos2,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkerKind { Start, End, Both }

/// A finger on the CLIP waveform: moving START, END, or the whole region.
pub(super) struct MarkerGrab { id: u64, kind: MarkerKind, x0: f32, s0: f64, e0: f64, cur: (f64, f64) }

/// Where the grid's slots are this frame.
struct Grid { left: f32, top: f32, colw: f32, rowh: f32, gap: f32 }

impl Grid {
    fn x(&self, c: usize) -> f32 { self.left + c as f32 * (self.colw + self.gap) }
    fn y(&self, s: usize) -> f32 { self.top + s as f32 * (self.rowh + self.gap) }
    fn slot(&self, t: usize, s: usize) -> Rect { Rect::from_min_size(pos2(self.x(t), self.y(s)), vec2(self.colw, self.rowh)) }
    fn hit(&self, p: Pos2) -> Option<(usize, usize)> {
        (0..TRACKS).flat_map(|t| (0..SCENES).map(move |s| (t, s))).find(|&(t, s)| self.slot(t, s).contains(p))
    }
}

/// What a press in the CLIP panel asked for.
enum Act { Warp, Loop, Launch, Bpm(f64), Clear, Transpose(i32), Gain(f32), Region(f64, f64) }

fn launch_label(l: Launch) -> &'static str {
    match l { Launch::Trigger => "TRIGGER", Launch::Gate => "GATE", Launch::Toggle => "TOGGLE" }
}

impl Groove {
    pub(super) fn launch(&mut self, t: usize, s: usize) {
        if self.clock.source == Source::Internal && !self.anything_playing() { self.ctl.send(Cmd::ResetBar); }
        self.ctl.send(Cmd::Launch { track: t as u8, scene: s as u8, scene_launch: false });
    }

    /// A scene: every track plays its clip in the row (one already playing
    /// carries on); tracks with nothing in the row stop, as in a session view.
    pub(super) fn launch_scene(&mut self, s: usize) {
        if self.clock.source == Source::Internal && !self.anything_playing() { self.ctl.send(Cmd::ResetBar); }
        for t in 0..TRACKS {
            if self.slots[t][s].is_some() { self.ctl.send(Cmd::Launch { track: t as u8, scene: s as u8, scene_launch: true }); }
            else { self.ctl.send(Cmd::Stop { track: t as u8 }); }
        }
    }

    pub(super) fn sampler_page(&mut self, ui: &Ui, fr: &Frame, r: Rect, deck: Option<&DeckInfo>) {
        let p = ui.painter().clone();
        let (u, landscape) = super::ui::unit(r);
        let m = 1.6 * u;
        let inner = r.shrink(m);
        self.browser.refresh_places(&self.loops_dir, deck.and_then(|d| d.dir.as_deref()), false);

        // ── Header ────────────────────────────────────────────────────────
        let header = Rect::from_min_size(inner.min, vec2(inner.width(), 11.0 * u));
        let tempo = Rect::from_min_size(header.min, vec2(header.width() * 0.44, header.height()));
        self.tempo_box(ui, fr, tempo, u);
        let keys_r = Rect::from_min_max(pos2(tempo.right() + m, header.top()), header.max);
        let [qk, sk, ok, stop_all]: [Rect; 4] = cols(keys_r, 4, 0.8 * u).try_into().unwrap();
        let qlbl = QUANTS.iter().find(|(q, _)| (*q - self.quantize).abs() < 1e-6).map_or("1 BAR", |(_, l)| *l);
        key2(&p, qk, "QUANTIZE", qlbl, false, u);
        key2(&p, sk, "SLOTS", if self.select_mode { "SELECT" } else { "PLAY" }, self.select_mode, u);
        let can34 = self.ctl.shared.channels >= 4;
        key2(&p, ok, "OUTPUT", if self.route34 && can34 { "3-4" } else if self.route34 { "3-4 n/a" } else { "1-2" }, self.route34 && can34, u);
        panel(&p, stop_all, Color32::from_rgb(70, 22, 22), Color32::from_rgb(160, 50, 50));
        stop_glyph(&p, stop_all.center() - vec2(0.0, 1.2 * u), 2.4 * u, TEXT);
        p.text(pos2(stop_all.center().x, stop_all.bottom() - 1.8 * u), Align2::CENTER_CENTER, "STOP ALL", font(1.8 * u), TEXT);
        if fr.pressed(qk) {
            let k = QUANTS.iter().position(|(q, _)| (*q - self.quantize).abs() < 1e-6).unwrap_or(2);
            self.quantize = QUANTS[(k + 1) % QUANTS.len()].0;
            Shared::set_f32(&self.ctl.shared.quantize, self.quantize);
            self.mark_dirty();
        }
        if fr.pressed(sk) { self.select_mode = !self.select_mode; }
        if fr.pressed(ok) {
            self.route34 = !self.route34;
            self.ctl.shared.route.store(self.route34 as u32, Ordering::Relaxed);
            if self.route34 && !can34 { self.note(format!("this output has {} channels: GROOVE stays on 1-2", self.ctl.shared.channels)); }
            self.mark_dirty();
        }
        if fr.pressed(stop_all) { self.ctl.send(Cmd::StopAll); }

        // ── Where things go ───────────────────────────────────────────────
        // Portrait: the grid across the top, the stop row, then the panel
        // (MIX / BROWSE / CLIP) along the bottom.  Landscape: the grid, its
        // stop row and faders on the left, BROWSE / CLIP on the right.
        let stop_h = 5.5 * u;
        let (grid_w, panel_r, tabs_r, stop_top, faders_r) = if landscape {
            let gw = inner.width() * 0.56;
            let faders = Rect::from_min_max(pos2(inner.left(), inner.bottom() - 12.0 * u), pos2(inner.left() + gw, inner.bottom()));
            let rx = inner.left() + gw + m;
            let tabs = Rect::from_min_max(pos2(rx, header.bottom() + m), pos2(inner.right(), header.bottom() + m + 5.0 * u));
            let panel = Rect::from_min_max(pos2(rx, tabs.bottom() + 0.8 * u), inner.max);
            (gw, panel, tabs, faders.top() - 0.8 * u - stop_h, Some(faders))
        } else {
            let panel_h = (inner.height() * 0.32).max(26.0 * u);
            let panel = Rect::from_min_max(pos2(inner.left(), inner.bottom() - panel_h), inner.max);
            let tabs = Rect::from_min_max(pos2(inner.left(), panel.top() - 0.8 * u - 5.0 * u), pos2(inner.right(), panel.top() - 0.8 * u));
            (inner.width(), panel, tabs, tabs.top() - m - stop_h, None)
        };

        // ── Grid ──────────────────────────────────────────────────────────
        let gap = 0.7 * u;
        let colw = (grid_w - 8.0 * gap) / 9.0;
        let head_h = 4.2 * u;
        let grid_top = header.bottom() + m;
        let rows_top = grid_top + head_h + gap;
        let rowh = ((stop_top - gap - rows_top) / SCENES as f32 - gap).min(colw * 0.9).max(2.0 * u);
        let grid = Grid { left: inner.left(), top: rows_top, colw, rowh, gap };
        let beat = self.ctl.beat_now();
        let blink = beat.rem_euclid(0.5) < 0.25;

        // Track heads: number + mute.
        for t in 0..TRACKS {
            let hr = Rect::from_min_size(pos2(grid.x(t), grid_top), vec2(colw, head_h));
            let muted = self.mute[t];
            panel(&p, hr, if muted { Color32::from_rgb(60, 50, 20) } else { PANEL }, if muted { ACCENT } else { EDGE });
            p.text(hr.center(), Align2::CENTER_CENTER, if muted { format!("{} MUTE", t + 1) } else { format!("{}", t + 1) }, font(2.1 * u),
                   if muted { ACCENT } else { shade(TRACK_RGB[t], 1.0) });
            if fr.pressed(hr) {
                self.mute[t] = !muted;
                Shared::set_f32(&self.ctl.shared.track_gain[t], if self.mute[t] { 0.0 } else { self.gain[t] });
                self.mark_dirty();
            }
        }
        p.text(Rect::from_min_size(pos2(grid.x(8), grid_top), vec2(colw, head_h)).center(), Align2::CENTER_CENTER, "SCENE", font(1.9 * u), DIM);

        // Slots.
        let drop_at = self.list_grab.as_ref().filter(|g| g.picked).and_then(|g| grid.hit(g.pos));
        for t in 0..TRACKS {
            let (playing, queued) = self.ctl.track(t);
            let phase = Shared::get_f32(&self.ctl.shared.track_phase[t]);
            for s in 0..SCENES {
                let sr = grid.slot(t, s);
                let is_playing = playing == Some(s as u8);
                let is_queued = queued == Some(s as u32);
                let stop_queued = is_playing && queued == Some(STOP);
                match &self.slots[t][s] {
                    Some(sl) => {
                        let k = if is_playing { 0.95 } else if is_queued && blink { 0.75 } else { 0.32 };
                        let edge = if stop_queued && blink { Color32::WHITE } else { shade(TRACK_RGB[t], 0.7) };
                        p.rect(sr, Rounding::same(0.9 * u), shade(TRACK_RGB[t], k), Stroke::new(1.0f32, edge));
                        let tc = if is_playing { Color32::BLACK } else { TEXT };
                        p.text(sr.left_top() + vec2(0.8 * u, 0.6 * u), Align2::LEFT_TOP, fit(&sl.name, sr.width() - 1.6 * u, 1.8 * u), font(1.8 * u), tc);
                        // What kind: a loop's beats, or a one-shot.
                        let tag = if !sl.s.looped && sl.s.warp == Warp::Off { "1-SHOT".to_string() }
                            else { let b = sl.beats(); if b.fract() == 0.0 { format!("{b:.0}b") } else { format!("{b:.2}b") } };
                        p.text(sr.right_bottom() - vec2(0.8 * u, 0.6 * u), Align2::RIGHT_BOTTOM, tag, font(1.6 * u), if is_playing { Color32::BLACK } else { DIM });
                        if is_playing {
                            play_glyph(&p, sr.left_bottom() + vec2(1.8 * u, -2.2 * u), 1.6 * u, Color32::BLACK);
                            let bar = Rect::from_min_size(pos2(sr.left() + 0.5 * u, sr.bottom() - 0.7 * u), vec2((sr.width() - 1.0 * u) * phase, 0.4 * u));
                            p.rect_filled(bar, 0.0, Color32::BLACK);
                        }
                    }
                    None => {
                        p.rect(sr, Rounding::same(0.9 * u), Color32::from_rgb(18, 19, 22), Stroke::new(1.0f32, Color32::from_gray(40)));
                        let txt = if self.loading[t][s] { "…" } else { "+" };
                        p.text(sr.center(), Align2::CENTER_CENTER, txt, font(2.8 * u), Color32::from_gray(64));
                    }
                }
                if self.sel == (t, s) {
                    p.rect_stroke(sr.expand(1.0), Rounding::same(1.0 * u), Stroke::new(2.0f32, Color32::WHITE));
                }
                if drop_at == Some((t, s)) {
                    p.rect_stroke(sr.expand(2.0), Rounding::same(1.0 * u), Stroke::new(3.0f32, ACCENT));
                }
            }
        }
        // Presses on slots: launch (PLAY) or select; lifts end GATE clips.
        for f in &fr.began {
            let Some((t, s)) = grid.hit(f.start) else { continue };
            self.sel = (t, s);
            let filled = self.slots[t][s].is_some();
            if self.select_mode || !filled {
                self.panel = if filled { PanelMode::Clip } else { PanelMode::Browse };
            } else {
                self.launch(t, s);
                self.slot_fingers.push((f.id, t, s));
            }
        }
        for f in &fr.ended {
            if let Some(k) = self.slot_fingers.iter().position(|x| x.0 == f.id) {
                let (_, t, s) = self.slot_fingers.remove(k);
                self.ctl.send(Cmd::Release { track: t as u8, scene: s as u8 });
            }
        }

        // Scene launch column.
        for s in 0..SCENES {
            let sr = Rect::from_min_size(pos2(grid.x(8), grid.y(s)), vec2(colw, rowh));
            let any = (0..TRACKS).any(|t| self.slots[t][s].is_some());
            panel(&p, sr, PANEL, EDGE);
            let c = if any { TEXT } else { Color32::from_gray(70) };
            play_glyph(&p, sr.center() - vec2(1.6 * u, 0.0), 2.0 * u, c);
            p.text(sr.center() + vec2(1.6 * u, 0.0), Align2::LEFT_CENTER, (s + 1).to_string(), font(2.2 * u), c);
            if fr.pressed(sr) { self.launch_scene(s); }
        }

        // Stops.
        for t in 0..TRACKS {
            let sr = Rect::from_min_size(pos2(grid.x(t), stop_top), vec2(colw, stop_h));
            let (playing, queued) = self.ctl.track(t);
            let lit = playing.is_some() && !(queued == Some(STOP) && blink);
            panel(&p, sr, if lit { Color32::from_rgb(70, 22, 22) } else { PANEL }, EDGE);
            stop_glyph(&p, sr.center(), 1.9 * u, if lit { Color32::from_rgb(255, 90, 90) } else { Color32::from_gray(80) });
            if fr.pressed(sr) { self.ctl.send(Cmd::Stop { track: t as u8 }); }
        }
        {
            let sr = Rect::from_min_size(pos2(grid.x(8), stop_top), vec2(colw, stop_h));
            panel(&p, sr, PANEL, EDGE);
            p.text(sr.center(), Align2::CENTER_CENTER, "STOP ALL", font(1.7 * u), TEXT);
            if fr.pressed(sr) { self.ctl.send(Cmd::StopAll); }
        }

        // ── Panel tabs ────────────────────────────────────────────────────
        // In landscape the faders are always under the grid: no MIX tab.
        if faders_r.is_some() && self.panel == PanelMode::Mix { self.panel = PanelMode::Browse; }
        let modes: &[(PanelMode, &str)] = if faders_r.is_some() { &[(PanelMode::Browse, "BROWSE"), (PanelMode::Clip, "CLIP")] }
                                          else { &[(PanelMode::Mix, "MIX"), (PanelMode::Browse, "BROWSE"), (PanelMode::Clip, "CLIP")] };
        let tab_w = tabs_r.width() * if faders_r.is_some() { 0.24 } else { 0.16 };
        for (i, &(mode, label)) in modes.iter().enumerate() {
            let tr = Rect::from_min_size(pos2(tabs_r.left() + i as f32 * (tab_w + 0.8 * u), tabs_r.top()), vec2(tab_w, tabs_r.height()));
            key(&p, tr, label, self.panel == mode, 2.2 * u);
            if fr.pressed(tr) {
                if self.panel == PanelMode::Browse && mode != PanelMode::Browse { self.stop_preview(); }
                self.panel = mode;
            }
        }
        let (st, ss) = self.sel;
        let sel_name = self.slots[st][ss].as_ref().map_or("empty".to_string(), |sl| sl.name.clone());
        p.text(pos2(tabs_r.right() - 0.6 * u, tabs_r.center().y), Align2::RIGHT_CENTER,
               fit(&format!("SLOT {}·{}  {}", st + 1, ss + 1, sel_name), tabs_r.width() * if faders_r.is_some() { 0.44 } else { 0.48 }, 2.0 * u),
               font(2.0 * u), shade(TRACK_RGB[st], 1.0));

        if let Some(fr_r) = faders_r { self.mix_panel(&p, fr_r, &grid, u); }
        match self.panel {
            PanelMode::Mix => self.mix_panel(&p, panel_r, &grid, u),
            PanelMode::Browse => self.browse_panel(&p, fr, panel_r, &grid, u, deck),
            PanelMode::Clip => self.clip_panel(&p, fr, panel_r, u),
        }

        // A file being carried to a slot.
        if let Some(g) = self.list_grab.as_ref().filter(|g| g.picked) {
            let name = g.row.and_then(|i| self.browser.entries.get(i)).map_or(String::new(), |e| e.name.clone());
            let gr = Rect::from_center_size(g.pos - vec2(0.0, 4.0 * u), vec2(26.0 * u, 4.4 * u));
            p.rect(gr, Rounding::same(0.8 * u), ACCENT.gamma_multiply(0.92), Stroke::new(1.0f32, Color32::WHITE));
            p.text(gr.center(), Align2::CENTER_CENTER, fit(&name, gr.width() - 1.0 * u, 1.9 * u), font(1.9 * u), Color32::BLACK);
        }
    }

    // ── MIX ───────────────────────────────────────────────────────────────────

    fn mix_panel(&mut self, p: &egui::Painter, r: Rect, grid: &Grid, u: f32) {
        for c in 0..=TRACKS {
            let fr_r = Rect::from_min_max(pos2(grid.x(c), r.top()), pos2(grid.x(c) + grid.colw, r.bottom()));
            let v = if c < TRACKS { self.gain[c] } else { self.sampler_gain };
            panel(p, fr_r, PANEL, EDGE);
            let inner = fr_r.shrink(0.7 * u);
            let fill = Rect::from_min_max(pos2(inner.left(), inner.bottom() - inner.height() * v), inner.max);
            let col = if c < TRACKS { shade(TRACK_RGB[c], if self.mute[c] { 0.3 } else { 0.7 }) } else { Color32::from_gray(150) };
            p.rect_filled(fill, Rounding::same(0.6 * u), col);
            p.text(pos2(inner.center().x, inner.top() + 1.4 * u), Align2::CENTER_CENTER,
                   if c < TRACKS { format!("{:.0}", v * 100.0) } else { "MASTER".into() }, font(1.7 * u), TEXT);
            let finger = self.touches.holding(fr_r).next().copied();
            if let Some(f) = finger {
                let nv = ((inner.bottom() - f.pos.y) / inner.height()).clamp(0.0, 1.0);
                if c < TRACKS {
                    self.gain[c] = nv;
                    if !self.mute[c] { Shared::set_f32(&self.ctl.shared.track_gain[c], nv); }
                } else {
                    self.sampler_gain = nv;
                    Shared::set_f32(&self.ctl.shared.sampler_gain, nv);
                }
                self.mark_dirty();
            }
        }
    }

    // ── BROWSE ────────────────────────────────────────────────────────────────

    fn browse_panel(&mut self, p: &egui::Painter, fr: &Frame, r: Rect, grid: &Grid, u: f32, deck: Option<&DeckInfo>) {
        panel(p, r, Color32::from_rgb(16, 17, 20), EDGE);
        let r = r.shrink(0.8 * u);
        let places_r = Rect::from_min_max(r.min, pos2(r.left() + r.width() * 0.22, r.bottom()));
        let right = Rect::from_min_max(pos2(places_r.right() + 0.8 * u, r.top()), r.max);
        let bar_h = 5.2 * u;
        let top_bar = Rect::from_min_max(right.min, pos2(right.right(), right.top() + bar_h));
        let bottom_bar = Rect::from_min_max(pos2(right.left(), right.bottom() - bar_h), right.max);
        let list_r = Rect::from_min_max(pos2(right.left(), top_bar.bottom() + 0.6 * u), pos2(right.right(), bottom_bar.top() - 0.6 * u));

        // Places.
        let prow = 4.6 * u;
        for i in 0..self.browser.places.len() {
            let pr = Rect::from_min_size(pos2(places_r.left(), places_r.top() + i as f32 * (prow + 0.5 * u)), vec2(places_r.width(), prow));
            if pr.bottom() > places_r.bottom() { break; }
            let label = self.browser.places[i].label.clone();
            key(p, pr, &fit(&label, pr.width() - 1.0 * u, 1.9 * u), i == self.browser.place, 1.9 * u);
            if fr.pressed(pr) { self.browser.open_place(i); self.list_grab = None; }
        }

        // Top bar: UP, where we are, PREVIEW.
        let up = Rect::from_min_size(top_bar.min, vec2(8.0 * u, bar_h));
        let prev = Rect::from_min_max(pos2(top_bar.right() - 15.0 * u, top_bar.top()), top_bar.max);
        key(p, up, "◀ UP", false, 2.0 * u);
        key2(p, prev, "PREVIEW", if self.preview_on { "ON" } else { "OFF" }, self.preview_on, u);
        let crumb = Rect::from_min_max(pos2(up.right() + 1.0 * u, top_bar.top()), pos2(prev.left() - 1.0 * u, top_bar.bottom()));
        p.text(crumb.left_center(), Align2::LEFT_CENTER, fit(&self.browser.crumb(), crumb.width(), 2.1 * u), font(2.1 * u), TEXT);
        if fr.pressed(up) { self.browser.up(); }
        if fr.pressed(prev) {
            self.preview_on = !self.preview_on;
            if !self.preview_on { self.stop_preview(); }
            self.mark_dirty();
        }

        // The list: scroll by dragging, hold a file still to pick it up.
        let row_h = 4.4 * u;
        let n = self.browser.entries.len();
        let max_scroll = (n as f32 * row_h - list_r.height()).max(0.0);
        if self.list_grab.is_none() {
            if let Some(f) = fr.began.iter().find(|f| list_r.contains(f.start)) {
                let row = ((f.start.y - list_r.top() + self.browser.scroll) / row_h).floor() as usize;
                self.list_grab = Some(ListGrab { id: f.id, x0: f.start.x, y0: f.start.y, scroll0: self.browser.scroll,
                                                 row: (row < n).then_some(row), t0: Instant::now(), moved: false, picked: false, pos: f.start });
            }
        }
        if let Some(g) = &mut self.list_grab {
            if let Some(f) = self.touches.get(g.id) {
                g.pos = f.pos;
                let (dx, dy) = (f.pos.x - g.x0, f.pos.y - g.y0);
                if !g.picked {
                    if !g.moved && (dy.abs() > 8.0 || dx.abs() > 14.0) { g.moved = true; }
                    if g.moved {
                        self.browser.scroll = (g.scroll0 - dy).clamp(0.0, max_scroll);
                    } else if g.t0.elapsed() >= PICK_UP && g.row.map_or(false, |i| !self.browser.entries[i].dir) {
                        g.picked = true;
                        self.browser.selected = g.row;
                    }
                }
            }
        }
        if let Some(id) = self.list_grab.as_ref().map(|g| g.id) {
            if let Some(f) = fr.ended.iter().find(|f| f.id == id) {
                let g = self.list_grab.take().expect("checked");
                if g.picked {
                    let file = g.row.and_then(|i| self.browser.entries.get(i)).map(|e| e.path.clone());
                    if let (Some(path), Some((t, s))) = (file, grid.hit(f.pos)) {
                        self.sel = (t, s);
                        self.load_file_into(t, s, path);
                    }
                } else if !g.moved {
                    if let Some(i) = g.row { self.tap_entry(i); }
                }
            } else if self.touches.get(id).is_none() {
                self.list_grab = None;
            }
        }
        self.browser.scroll = self.browser.scroll.clamp(0.0, max_scroll);

        p.rect_filled(list_r, Rounding::same(0.6 * u), Color32::from_rgb(12, 13, 15));
        let lp = p.with_clip_rect(list_r);
        let first = (self.browser.scroll / row_h).floor() as usize;
        let previewing = Shared::get_f32(&self.ctl.shared.preview_gain) > 0.0 && self.ctl.shared.previewing.load(Ordering::Relaxed) != 0;
        for i in first..n {
            let y = list_r.top() + i as f32 * row_h - self.browser.scroll;
            if y > list_r.bottom() { break; }
            let rr = Rect::from_min_size(pos2(list_r.left(), y), vec2(list_r.width(), row_h));
            let e = &self.browser.entries[i];
            let sel = self.browser.selected == Some(i);
            if sel { lp.rect_filled(rr.shrink(0.2 * u), Rounding::same(0.5 * u), Color32::from_rgb(60, 44, 18)); }
            else if i % 2 == 1 { lp.rect_filled(rr, 0.0, Color32::from_rgb(17, 18, 21)); }
            let icon = Rect::from_center_size(pos2(rr.left() + 2.4 * u, rr.center().y), vec2(2.2 * u, 1.6 * u));
            if e.dir {
                lp.rect_filled(icon, Rounding::same(0.3 * u), Color32::from_rgb(200, 160, 70));
            } else {
                for k in 0..4 {
                    let h = [0.6, 1.4, 1.0, 0.5][k] * u;
                    let x = icon.left() + k as f32 * 0.6 * u;
                    lp.line_segment([pos2(x, icon.center().y - h * 0.5), pos2(x, icon.center().y + h * 0.5)],
                                    Stroke::new(1.5f32, if sel && previewing { ACCENT } else { Color32::from_rgb(120, 190, 255) }));
                }
            }
            let name = if e.dir { format!("{} ›", e.name) } else { e.name.clone() };
            lp.text(pos2(rr.left() + 4.6 * u, rr.center().y), Align2::LEFT_CENTER, fit(&name, rr.width() - 6.0 * u, 2.1 * u), font(2.1 * u),
                    if sel { ACCENT } else { TEXT });
        }
        if n == 0 {
            p.text(list_r.center(), Align2::CENTER_CENTER, "No folders or audio files here", font(2.1 * u), DIM);
        }
        if max_scroll > 0.0 {
            let frac = list_r.height() / (n as f32 * row_h);
            let bar_h2 = (list_r.height() * frac).max(3.0 * u);
            let y = list_r.top() + (list_r.height() - bar_h2) * (self.browser.scroll / max_scroll);
            p.rect_filled(Rect::from_min_size(pos2(list_r.right() - 0.6 * u, y), vec2(0.5 * u, bar_h2)), 0.0, Color32::from_gray(90));
        }

        // Bottom bar: LOAD, CAPTURE, the preview's level.
        let (t, s) = self.sel;
        // CAPTURE copies the CDJ player's loop: only with the player.
        let (load, cap, lvl) = if self.cdj {
            let [a, b, c]: [Rect; 3] = cols(bottom_bar, 3, 0.8 * u).try_into().unwrap();
            (a, b, c)
        } else {
            let [a, c]: [Rect; 2] = cols(bottom_bar, 2, 0.8 * u).try_into().unwrap();
            (a, Rect::NOTHING, c)
        };
        let file = self.browser.selected_file().map(|e| e.path.clone());
        key(p, load, &format!("LOAD INTO {}·{}", t + 1, s + 1), false, 2.0 * u);
        let has_loop = deck.map_or(false, |d| d.loop_region.is_some());
        if self.cdj {
            key(p, cap, if has_loop { "CAPTURE DECK LOOP" } else { "CAPTURE (no deck loop)" }, false, 1.8 * u);
        }
        if let Some(v) = self.hfader(p, lvl, "PREVIEW", self.preview_gain, u) {
            self.preview_gain = v;
            Shared::set_f32(&self.ctl.shared.preview_gain, v);
            self.mark_dirty();
        }
        if fr.pressed(load) {
            match file {
                Some(path) => self.load_file_into(t, s, path),
                None => self.note("pick a file in the list first"),
            }
        }
        if fr.pressed(cap) {
            match deck {
                Some(d) if has_loop => { self.capture(t, s, d); self.panel = PanelMode::Clip; }
                _ => self.note("CAPTURE: set a loop on the deck first"),
            }
        }
    }

    /// A tap on a list row: open a folder; select and preview a file; a
    /// second tap on the same file loads it into the selected slot.
    fn tap_entry(&mut self, i: usize) {
        let Some(e) = self.browser.entries.get(i).cloned() else { return };
        if e.dir { self.browser.open_dir(e.path); return; }
        let double = self.last_tap.as_ref().map_or(false, |(p, t)| *p == e.path && t.elapsed() < DOUBLE_TAP);
        self.browser.selected = Some(i);
        if double {
            let (t, s) = self.sel;
            self.last_tap = None;
            self.load_file_into(t, s, e.path);
            return;
        }
        self.last_tap = Some((e.path.clone(), Instant::now()));
        if self.preview_on { self.preview(e.path); }
    }

    // ── CLIP ──────────────────────────────────────────────────────────────────

    fn clip_panel(&mut self, p: &egui::Painter, fr: &Frame, r: Rect, u: f32) {
        panel(p, r, Color32::from_rgb(16, 17, 20), EDGE);
        let inner = r.shrink(1.0 * u);
        let (t, s) = self.sel;
        let Some(sl) = self.slots[t][s].as_ref() else {
            p.text(inner.center(), Align2::CENTER_CENTER,
                   format!("SLOT {}·{} is empty.\nIn BROWSE: tap a file twice, press LOAD, or hold a file and drag it onto a slot.", t + 1, s + 1),
                   font(2.2 * u), DIM);
            return;
        };
        let keys_h = 6.4 * u;
        let row_a = Rect::from_min_max(inner.min, pos2(inner.right(), inner.top() + 4.2 * u));
        let row_d = Rect::from_min_max(pos2(inner.left(), inner.bottom() - keys_h), inner.max);
        let row_c = Rect::from_min_max(pos2(inner.left(), row_d.top() - 0.8 * u - keys_h), pos2(inner.right(), row_d.top() - 0.8 * u));
        let wave = Rect::from_min_max(pos2(inner.left(), row_a.bottom() + 0.6 * u), pos2(inner.right(), row_c.top() - 0.8 * u));
        let secs = sl.secs().max(1e-3);
        let set = sl.s.clone();
        let warped = set.warp != Warp::Off;
        let rendering = sl.rendering(self.clock.bpm);

        // Row A: name and what it is.
        p.text(row_a.left_center(), Align2::LEFT_CENTER, fit(&sl.name, row_a.width() * 0.45, 2.4 * u), font(2.4 * u), shade(TRACK_RGB[t], 1.0));
        let kind = match (set.warp, set.looped) {
            (Warp::Off, false) => "one-shot".to_string(),
            (Warp::Off, true) => "loop, unwarped".to_string(),
            (_, looped) => format!("{:.2} BPM · {:.2} beats{}", set.bpm, sl.beats(), if looped { "" } else { " · once" }),
        };
        let info = format!("{kind} · {:.2} s{}", set.end_s - set.start_s, if rendering { " · KEY-LOCK rendering…" } else { "" });
        p.text(row_a.right_center(), Align2::RIGHT_CENTER, info, font(1.9 * u), DIM);

        // The waveform, the region and its markers.
        let x_of = |t: f64| wave.left() + (t / secs) as f32 * wave.width();
        let (cs, ce) = self.marker.as_ref().map_or((set.start_s, set.end_s), |g| g.cur);
        p.rect_filled(wave, Rounding::same(0.6 * u), Color32::from_rgb(10, 11, 13));
        let wp = p.with_clip_rect(wave);
        let region = Rect::from_min_max(pos2(x_of(cs), wave.top()), pos2(x_of(ce), wave.bottom()));
        wp.rect_filled(region, 0.0, shade(TRACK_RGB[t], 0.18));
        if warped {
            let spb = 60.0 / set.bpm.max(1.0);
            let px_beat = (spb / secs) as f32 * wave.width();
            let step = if px_beat >= 6.0 { 1 } else if px_beat * 4.0 >= 6.0 { 4 } else { 0 };
            if step > 0 {
                let k0 = ((0.0 - set.anchor_s) / spb).ceil() as i64;
                let k1 = ((secs - set.anchor_s) / spb).floor() as i64;
                for k in k0..=k1 {
                    if k.rem_euclid(step) != 0 { continue; }
                    let x = x_of(set.anchor_s + k as f64 * spb);
                    let bar = k.rem_euclid(4) == 0;
                    wp.line_segment([pos2(x, wave.top()), pos2(x, wave.bottom())], Stroke::new(1.0f32, Color32::from_gray(if bar { 60 } else { 34 })));
                }
            }
        }
        let cy = wave.center().y;
        let half = wave.height() * 0.46;
        let ncol = sl.peaks.len().max(1);
        for (i, (lo, hi)) in sl.peaks.iter().enumerate() {
            let x = wave.left() + (i as f32 + 0.5) / ncol as f32 * wave.width();
            let tsec = (i as f64 + 0.5) / ncol as f64 * secs;
            let inside = tsec >= cs && tsec <= ce;
            let col = if inside { shade(TRACK_RGB[t], 1.0) } else { Color32::from_gray(70) };
            wp.line_segment([pos2(x, cy - hi.max(0.004) * half * 1.6), pos2(x, cy - lo.min(-0.004) * half * 1.6)], Stroke::new(1.0f32, col));
        }
        for (x, label) in [(x_of(cs), "S"), (x_of(ce), "E")] {
            wp.line_segment([pos2(x, wave.top()), pos2(x, wave.bottom())], Stroke::new(2.0f32, Color32::WHITE));
            let tx = x.clamp(wave.left() + 1.3 * u, wave.right() - 1.3 * u);
            let tab = Rect::from_center_size(pos2(tx, wave.top() + 1.4 * u), vec2(2.6 * u, 2.6 * u));
            wp.rect_filled(tab, Rounding::same(0.4 * u), Color32::WHITE);
            wp.text(tab.center(), Align2::CENTER_CENTER, label, font(1.7 * u), Color32::BLACK);
        }
        if self.ctl.track(t).0 == Some(s as u8) && self.marker.is_none() {
            let ph = Shared::get_f32(&self.ctl.shared.track_phase[t]) as f64;
            let x = x_of(cs + ph * (ce - cs));
            wp.line_segment([pos2(x, wave.top()), pos2(x, wave.bottom())], Stroke::new(1.5f32, ACCENT));
        }

        // Fingers on the waveform.
        let min_len = if warped { 60.0 / set.bpm.max(1.0) / 4.0 } else { 0.01 };
        let snap = |v: f64| sl.snap(v);
        let mut act: Option<Act> = None;
        if self.marker.is_none() {
            if let Some(f) = fr.began.iter().find(|f| wave.contains(f.start)) {
                let (xs, xe) = (x_of(set.start_s), x_of(set.end_s));
                let tol = (2.6 * u).max(12.0);
                let (ds, de) = ((f.start.x - xs).abs(), (f.start.x - xe).abs());
                let kind = if ds <= tol && ds <= de { Some(MarkerKind::Start) }
                    else if de <= tol { Some(MarkerKind::End) }
                    else if f.start.x > xs && f.start.x < xe { Some(MarkerKind::Both) }
                    else { None };
                if let Some(kind) = kind {
                    self.marker = Some(MarkerGrab { id: f.id, kind, x0: f.start.x, s0: set.start_s, e0: set.end_s, cur: (set.start_s, set.end_s) });
                }
            }
        }
        if let Some(g) = &mut self.marker {
            let pos = self.touches.get(g.id).map(|f| f.pos).or_else(|| fr.ended.iter().find(|f| f.id == g.id).map(|f| f.pos));
            if let Some(pos) = pos {
                let d = ((pos.x - g.x0) / wave.width()) as f64 * secs;
                g.cur = match g.kind {
                    MarkerKind::Start => (snap(g.s0 + d).clamp(0.0, g.e0 - min_len), g.e0),
                    MarkerKind::End => (g.s0, snap(g.e0 + d).clamp(g.s0 + min_len, secs)),
                    MarkerKind::Both => {
                        let len = g.e0 - g.s0;
                        let ns = snap(g.s0 + d).clamp(0.0, (secs - len).max(0.0));
                        (ns, ns + len)
                    }
                };
            }
            if fr.ended.iter().any(|f| f.id == g.id) || self.touches.get(g.id).is_none() {
                let (a, b) = g.cur;
                self.marker = None;
                if (a - set.start_s).abs() > 1e-9 || (b - set.end_s).abs() > 1e-9 { act = Some(Act::Region(a, b)); }
            }
        }

        // Row C: WARP · LOOP · LAUNCH · BPM ÷2 · BPM ×2 · CLEAR.
        let [kw, kl, kla, kh, kd, kc]: [Rect; 6] = cols(row_c, 6, 0.8 * u).try_into().unwrap();
        key2(p, kw, "WARP", set.warp.label(), set.warp != Warp::Off, u);
        key2(p, kl, "LOOP", if set.looped { "ON" } else { "OFF" }, set.looped, u);
        key2(p, kla, "LAUNCH", launch_label(set.launch), false, u);
        key2(p, kh, "BPM", "÷ 2", false, u);
        key2(p, kd, "BPM", "× 2", false, u);
        panel(p, kc, Color32::from_rgb(60, 20, 20), Color32::from_rgb(150, 50, 50));
        p.text(kc.center(), Align2::CENTER_CENTER, "CLEAR", font(2.2 * u), TEXT);
        if fr.pressed(kw) { act = Some(Act::Warp); }
        if fr.pressed(kl) { act = Some(Act::Loop); }
        if fr.pressed(kla) { act = Some(Act::Launch); }
        if fr.pressed(kh) && warped { act = Some(Act::Bpm(0.5)); }
        if fr.pressed(kd) && warped { act = Some(Act::Bpm(2.0)); }
        if fr.pressed(kc) { act = Some(Act::Clear); }

        // Row D: TRANSPOSE − value + · GAIN − value +.
        let [tm, tv, tp, gm, gv, gp]: [Rect; 6] = cols(row_d, 6, 0.8 * u).try_into().unwrap();
        let can_tr = set.warp != Warp::Repitch;
        let dimmed = |c: Color32| if can_tr { c } else { Color32::from_gray(70) };
        key(p, tm, "−", false, 3.0 * u);
        key(p, tp, "+", false, 3.0 * u);
        panel(p, tv, PANEL, EDGE);
        p.text(pos2(tv.center().x, tv.top() + tv.height() * 0.3), Align2::CENTER_CENTER, "TRANSPOSE", font(1.7 * u), DIM);
        p.text(pos2(tv.center().x, tv.top() + tv.height() * 0.68), Align2::CENTER_CENTER,
               if can_tr { format!("{:+} st", set.transpose) } else { "follows tempo".into() }, font(2.3 * u), dimmed(TEXT));
        key(p, gm, "−", false, 3.0 * u);
        key(p, gp, "+", false, 3.0 * u);
        panel(p, gv, PANEL, EDGE);
        p.text(pos2(gv.center().x, gv.top() + gv.height() * 0.3), Align2::CENTER_CENTER, "GAIN", font(1.7 * u), DIM);
        p.text(pos2(gv.center().x, gv.top() + gv.height() * 0.68), Align2::CENTER_CENTER, format!("{:+.0} dB", set.gain_db), font(2.3 * u), TEXT);
        if fr.pressed(tm) && can_tr { act = Some(Act::Transpose(-1)); }
        if fr.pressed(tp) && can_tr { act = Some(Act::Transpose(1)); }
        if fr.pressed(gm) { act = Some(Act::Gain(-1.0)); }
        if fr.pressed(gp) { act = Some(Act::Gain(1.0)); }

        let Some(act) = act else { return };
        if let Act::Clear = act { self.clear_slot(t, s); return; }
        let Some(sl) = self.slots[t][s].as_mut() else { return };
        let touches_audio = match act {
            Act::Warp => { sl.s.warp = sl.s.warp.next(); true }
            Act::Loop => { sl.s.looped = !sl.s.looped; true }
            Act::Launch => {
                sl.s.launch = match sl.s.launch { Launch::Trigger => Launch::Gate, Launch::Gate => Launch::Toggle, Launch::Toggle => Launch::Trigger };
                false
            }
            Act::Bpm(k) => { sl.s.bpm = (sl.s.bpm * k).clamp(20.0, 400.0); true }
            Act::Transpose(d) => { sl.s.transpose = (sl.s.transpose + d).clamp(-24, 24); true }
            Act::Gain(d) => { sl.s.gain_db = (sl.s.gain_db + d).clamp(-30.0, 12.0); false }
            Act::Region(a, b) => { sl.s.start_s = a; sl.s.end_s = b; true }
            Act::Clear => false,
        };
        if touches_audio { sl.touch(); }
        self.update(t, s);
    }
}
