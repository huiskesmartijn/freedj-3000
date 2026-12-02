//! Drawing a player's detail waveform: the scrolling strips and the
//! overviews on the LINK page.
//!
//! - **One bar per physical pixel**, as GPU mesh rectangles: no blur
//!   from anti-aliased lines and no gaps on a Retina screen.
//! - **Pooling:** where several waveform entries share a pixel (zoomed
//!   out), each band's loudest wins, so transients stay sharp. Where one
//!   entry spans several pixels (zoomed in), neighbouring entries are
//!   interpolated, so the outline is smooth instead of stair-stepped.
//! - **Three data kinds,** the richest the player sent:
//!   - *3-band* (CDJ-3000: low, mid, high). Drawn as nested layers centred
//!     on the line, the loudest band outermost. Each layer's colour says
//!     which bands reach that far: blue low, amber mid, white high, and
//!     the blends between them.
//!   - *colour* (NXS2 / XDJ: a colour and a height), and *blue* (CDJ-2000
//!     nexus: a height and a whiteness). One bar each, shaded brighter
//!     toward the centre line.
//! - **Overviews:** bottom-anchored, scaled to the track's peak. The 3
//!   bands are stacked additively (low, then mid, then high on top), with
//!   the proportions measured off a CDJ-3000 (`cdj3000::three_band_stack`).

use crate::remotewave::WaveData;
use egui::{pos2, Color32, Mesh, Rect, Shape};

/// Entries per second in a player's detail waveforms.
pub(super) const PER_S: f64 = 150.0;
/// A 3-band entry's level that fills the strip.
const BAND_FULL: f32 = 127.0;

/// Which detail a player sent for a track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind { Bands, Rgb, Blue }

/// One waveform entry, normalised: `h` the three band levels (3-band) or
/// the height in `h[0]`; `c` the colour (colour detail, 0..1 each) or the
/// whiteness in `c[0]` (blue).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Cell { pub h: [f32; 3], pub c: [f32; 3] }

pub(super) fn kind(w: &WaveData) -> Option<Kind> {
    if !w.bands.is_empty() { Some(Kind::Bands) }
    else if !w.rgb.is_empty() { Some(Kind::Rgb) }
    else if !w.bytes.is_empty() { Some(Kind::Blue) }
    else { None }
}

pub(super) fn len(w: &WaveData, k: Kind) -> usize {
    match k { Kind::Bands => w.bands.len(), Kind::Rgb => w.rgb.len(), Kind::Blue => w.bytes.len() }
}

/// The track's length as the waveform has it, seconds.
pub(super) fn seconds(w: &WaveData) -> Option<f64> {
    kind(w).map(|k| len(w, k) as f64 / PER_S).filter(|s| *s > 0.0)
}

fn cell(w: &WaveData, k: Kind, i: usize) -> Cell {
    match k {
        Kind::Bands => {
            let e = w.bands[i];
            Cell { h: [e[0], e[1], e[2]].map(|v| (v as f32 / BAND_FULL).min(1.0)), c: [0.0; 3] }
        }
        Kind::Rgb => {
            let e = w.rgb[i];
            Cell { h: [e[3] as f32 / 31.0, 0.0, 0.0], c: [e[0], e[1], e[2]].map(|v| v.min(7) as f32 / 7.0) }
        }
        Kind::Blue => {
            let v = w.bytes[i];
            Cell { h: [(v & 0x1f) as f32 / 31.0, 0.0, 0.0], c: [(v >> 5) as f32 / 7.0, 0.0, 0.0] }
        }
    }
}

/// The loudest of each band over cells, and their colour averaged by
/// height (so a pixel's colour doesn't flicker between its entries).
fn max_of(it: impl Iterator<Item = Cell>) -> Cell {
    let mut out = Cell::default();
    let (mut sum, mut wsum) = ([0.0f32; 3], 0.0f32);
    for c in it {
        for j in 0..3 { out.h[j] = out.h[j].max(c.h[j]); }
        let w = c.h[0] + 1e-3;
        for j in 0..3 { sum[j] += c.c[j] * w; }
        wsum += w;
    }
    if wsum > 0.0 { out.c = sum.map(|v| v / wsum); }
    out
}

fn lerp_cell(a: Cell, b: Cell, f: f32) -> Cell {
    Cell { h: std::array::from_fn(|j| a.h[j] + (b.h[j] - a.h[j]) * f), c: std::array::from_fn(|j| a.c[j] + (b.c[j] - a.c[j]) * f) }
}

/// The waveform over entries `[a, b)`: pooled to the loudest when that
/// spans an entry or more, interpolated between entries when less.
pub(super) fn pooled(w: &WaveData, k: Kind, a: f64, b: f64) -> Option<Cell> {
    let n = len(w, k);
    if n == 0 || b <= 0.0 || a >= n as f64 { return None; }
    if b - a >= 1.0 {
        let (i0, i1) = (a.max(0.0).floor() as usize, (b.ceil() as usize).min(n));
        return Some(max_of((i0..i1.max(i0 + 1).min(n)).map(|i| cell(w, k, i))));
    }
    let at = ((a + b) * 0.5 - 0.5).max(0.0);
    let i0 = (at.floor() as usize).min(n - 1);
    let i1 = (i0 + 1).min(n - 1);
    Some(lerp_cell(cell(w, k, i0), cell(w, k, i1), (at - at.floor()) as f32))
}

/// A track's overview: `cols` pooled cells over the whole of it, and the
/// tallest column (what fills the row).
pub(super) struct Overview { pub kind: Kind, pub cells: Vec<Cell>, peak: f32 }

/// How high an overview column stands before scaling to the row.  3-band:
/// stacked as a CDJ-3000 stacks its overview, the mid counting half as
/// much as the low and the high 0.54 (`cdj3000::three_band_stack`).
fn stack(k: Kind, c: &Cell) -> [f32; 3] {
    match k {
        Kind::Bands => {
            let lo = c.h[0];
            let mi = lo + 0.5 * c.h[1];
            [lo, mi, mi + 0.54 * c.h[2]]
        }
        Kind::Rgb | Kind::Blue => [c.h[0]; 3],
    }
}

/// The mean of entries `[a, b)`, colour weighted by height.  An overview
/// cell spans a third of a second or more; its loudest entry is near full
/// in almost every cell of a mastered track, so the overview would be a
/// flat block.  The mean keeps the track's shape, as a player's own
/// overview data does.
fn mean(w: &WaveData, k: Kind, a: usize, b: usize) -> Cell {
    let n = len(w, k);
    let (a, b) = (a.min(n), b.max(a + 1).min(n));
    if a >= b { return Cell::default(); }
    let (mut h, mut c, mut wsum) = ([0.0f32; 3], [0.0f32; 3], 0.0f32);
    for i in a..b {
        let e = cell(w, k, i);
        for j in 0..3 { h[j] += e.h[j]; }
        let wt = e.h[0] + 1e-3;
        for j in 0..3 { c[j] += e.c[j] * wt; }
        wsum += wt;
    }
    let m = (b - a) as f32;
    Cell { h: h.map(|v| v / m), c: c.map(|v| v / wsum) }
}

pub(super) fn overview(w: &WaveData, cols: usize) -> Option<Overview> {
    let k = kind(w)?;
    let n = len(w, k);
    let cells: Vec<Cell> = (0..cols).map(|c| mean(w, k, c * n / cols, (c + 1) * n / cols)).collect();
    // Scaled to the track's own peak.
    let peak = cells.iter().map(|c| stack(k, c)[2]).fold(0.0f32, f32::max).max(0.05);
    Some(Overview { kind: k, cells, peak })
}

// ── Colours ───────────────────────────────────────────────────────────────────

type Rgbf = [f32; 3];

const LOW: Rgbf = [0.10, 0.34, 0.92];
const MID: Rgbf = [1.00, 0.62, 0.10];
const HIGH: Rgbf = [0.96, 0.96, 0.96];

/// A 3-band layer's colour, by which bands reach it (bit 0 low, 1 mid,
/// 2 high): each band's own colour, and warm blends where they overlap.
fn band_colour(mask: usize) -> Rgbf {
    match mask & 7 {
        1 => LOW,
        2 => MID,
        3 => [0.72, 0.41, 0.07],
        4 => HIGH,
        5 => [0.78, 0.84, 0.98],
        6 => [1.00, 0.92, 0.80],
        7 => [0.96, 0.91, 0.82],
        _ => [0.0; 3],
    }
}

const BLUE_DARK: Rgbf = [0.03, 0.26, 0.66];
const BLUE_LIGHT: Rgbf = [0.62, 0.86, 1.00];

fn mix(a: Rgbf, b: Rgbf, t: f32) -> Rgbf { std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t.clamp(0.0, 1.0)) }
fn scale(a: Rgbf, k: f32) -> Rgbf { a.map(|v| v * k) }
fn col(a: Rgbf, dim: f32) -> Color32 {
    let f = |v: f32| ((v * dim).clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgb(f(a[0]), f(a[1]), f(a[2]))
}

/// A colour-detail entry's colour at full strength (its hue, brightest
/// channel at the top).
fn saturated(c: Rgbf) -> Rgbf {
    let m = c[0].max(c[1]).max(c[2]);
    if m <= 0.0 { [0.5; 3] } else { c.map(|v| v / m) }
}

// ── Mesh pieces ───────────────────────────────────────────────────────────────

/// A column from `mid − hh` to `mid + hh`, `edge` at both ends shading to
/// `centre` on the line.
fn shaded(m: &mut Mesh, x0: f32, x1: f32, mid: f32, hh: f32, edge: Color32, centre: Color32) {
    let i = m.vertices.len() as u32;
    for (y, c) in [(mid - hh, edge), (mid, centre), (mid + hh, edge)] {
        m.colored_vertex(pos2(x0, y), c);
        m.colored_vertex(pos2(x1, y), c);
    }
    m.add_triangle(i, i + 1, i + 2);
    m.add_triangle(i + 1, i + 3, i + 2);
    m.add_triangle(i + 2, i + 3, i + 4);
    m.add_triangle(i + 3, i + 5, i + 4);
}

/// One pixel column of a scrolling waveform, centred on `mid`.
fn column(m: &mut Mesh, k: Kind, c: Cell, x0: f32, x1: f32, mid: f32, half: f32, dim: f32) {
    match k {
        Kind::Bands => {
            // Nested layers, the loudest band outermost; each layer drawn
            // over the last, coloured by the bands that reach it.
            let mut levels = c.h;
            levels.sort_by(|a, b| b.total_cmp(a));
            let mut last = f32::INFINITY;
            for l in levels {
                if l < 0.004 || (last - l).abs() < 1e-4 { continue; }
                last = l;
                let mask = (0..3).filter(|&j| c.h[j] >= l - 1e-4).fold(0usize, |m, j| m | 1 << j);
                let hh = half * l;
                m.add_colored_rect(Rect::from_min_max(pos2(x0, mid - hh), pos2(x1, mid + hh)), col(band_colour(mask), dim));
            }
        }
        Kind::Rgb | Kind::Blue => {
            let hh = half * c.h[0];
            if hh < 0.25 { return; }
            let base = if k == Kind::Rgb { saturated(c.c) } else { mix(BLUE_DARK, BLUE_LIGHT, c.c[0]) };
            shaded(m, x0, x1, mid, hh, col(scale(base, 0.72), dim), col(mix(base, [1.0; 3], 0.18), dim));
        }
    }
}

/// One pixel column of an overview, from `base` up within `height`
/// (`peak` fills it).
#[allow(clippy::too_many_arguments)]
fn ov_column(m: &mut Mesh, k: Kind, c: Cell, x0: f32, x1: f32, base: f32, height: f32, peak: f32, dim: f32) {
    let bar = |m: &mut Mesh, h: f32, colour: Color32| {
        if h > 0.2 { m.add_colored_rect(Rect::from_min_max(pos2(x0, base - h), pos2(x1, base)), colour); }
    };
    let [lo, mi, hi] = stack(k, &c).map(|v| (v / peak).min(1.0) * height);
    match k {
        Kind::Bands => {
            bar(m, hi, col(HIGH, dim));
            bar(m, mi, col(MID, dim));
            bar(m, lo, col(LOW, dim));
        }
        Kind::Rgb | Kind::Blue => {
            let base_c = if k == Kind::Rgb { saturated(c.c) } else { mix(BLUE_DARK, BLUE_LIGHT, c.c[0]) };
            bar(m, hi, col(base_c, dim));
        }
    }
}

/// A scrolling waveform across `r`: the playhead (`pos`, seconds into the
/// track) at the centre, `per_pt` seconds of track per point.  Draws into
/// `p` (clip it to `r`).
pub(super) fn scrolling(p: &egui::Painter, r: Rect, w: &WaveData, pos: f64, per_pt: f64, ppp: f32) {
    let Some(k) = kind(w) else { return };
    let px = 1.0 / ppp.max(1.0);
    let cx = r.center().x;
    let (mid, half) = (r.center().y, r.height() * 0.45);
    // Columns sit at fixed places in the track (multiples of one pixel's
    // time), drawn wherever the scroll puts them, so each column keeps its
    // shape as it moves instead of shimmering frame to frame.
    let step = px as f64 * per_pt;
    let first = ((pos - (cx - r.left()) as f64 * per_pt) / step).floor() as i64 - 1;
    let last = ((pos + (r.right() - cx) as f64 * per_pt) / step).ceil() as i64 + 1;
    let mut m = Mesh::default();
    for j in first..last {
        let t0 = j as f64 * step;
        let x = cx + ((t0 - pos) / per_pt) as f32;
        if let Some(c) = pooled(w, k, t0 * PER_S, (t0 + step) * PER_S) { column(&mut m, k, c, x, x + px, mid, half, 1.0); }
    }
    p.add(Shape::mesh(m));
}

/// An overview across `r`; the part before `played` (0..1) dimmed.
pub(super) fn draw_overview(p: &egui::Painter, r: Rect, ov: &Overview, played: f32, ppp: f32) {
    let n = ov.cells.len();
    if n == 0 { return; }
    let px = 1.0 / ppp.max(1.0);
    let cols = (r.width() / px).floor().max(1.0) as usize;
    let (base, height) = (r.bottom() - 0.5, r.height() - 1.0);
    let mut m = Mesh::default();
    for i in 0..cols {
        let (a, b) = (i * n / cols, ((i + 1) * n / cols).max(i * n / cols + 1).min(n));
        let c = max_of(ov.cells[a.min(n - 1)..b].iter().copied());
        let x0 = r.left() + i as f32 * px;
        let dim = if (i as f32 + 0.5) / cols as f32 <= played { 0.42 } else { 1.0 };
        ov_column(&mut m, ov.kind, c, x0, x0 + px, base, height, ov.peak, dim);
    }
    p.add(Shape::mesh(m));
}

#[cfg(test)]
mod tests {
    use super::*;
    use opendeck_dbserver::GridBeat;

    fn wave_bands(levels: &[[u8; 3]]) -> WaveData {
        WaveData { bytes: Vec::new(), beats: Vec::<GridBeat>::new(), bands: levels.to_vec(), rgb: Vec::new() }
    }

    #[test]
    fn zoomed_out_keeps_the_loudest_and_zoomed_in_interpolates() {
        let w = wave_bands(&[[0, 0, 0], [127, 10, 0], [0, 0, 127], [0, 0, 0]]);
        // Four entries in one pixel: each band's peak survives.
        let c = pooled(&w, Kind::Bands, 0.0, 4.0).unwrap();
        assert_eq!(c.h, [1.0, 10.0 / 127.0, 1.0]);
        // A quarter entry per pixel, halfway between entries 1 and 2.
        let c = pooled(&w, Kind::Bands, 1.875, 2.125).unwrap();
        assert!((c.h[0] - 0.5).abs() < 1e-6 && (c.h[2] - 0.5).abs() < 1e-6, "{c:?}");
        // Outside the track: nothing.
        assert!(pooled(&w, Kind::Bands, 5.0, 6.0).is_none());
    }

    #[test]
    fn three_band_layers_nest_loudest_outside() {
        let mut m = Mesh::default();
        column(&mut m, Kind::Bands, Cell { h: [0.9, 0.5, 0.2], c: [0.0; 3] }, 0.0, 1.0, 50.0, 40.0, 1.0);
        // Three rectangles, outermost low only (blue), innermost all three.
        assert_eq!(m.vertices.len(), 12);
        let top = |q: usize| m.vertices[q * 4].pos.y;
        assert!(top(0) < top(1) && top(1) < top(2), "outermost first");
        assert_eq!(m.vertices[0].color, col(band_colour(1), 1.0));
        assert_eq!(m.vertices[8].color, col(band_colour(7), 1.0));
    }

    #[test]
    fn an_overview_spans_the_track_and_dims_what_was_played() {
        let w = WaveData { bytes: (0..1500).map(|i| (i % 32) as u8 | 0x60).collect(), beats: Vec::new(), bands: Vec::new(), rgb: Vec::new() };
        let o = overview(&w, 100).unwrap();
        assert_eq!((o.kind, o.cells.len()), (Kind::Blue, 100));
        assert!(o.cells.iter().all(|c| (0.0..=1.0).contains(&c.h[0])));
        assert!((seconds(&w).unwrap() - 10.0).abs() < 1e-9);
        // A cell is the mean of its entries, not its loudest: one full
        // entry in fifteen silent ones stands a sixteenth high.
        let w = WaveData { bytes: (0..1600).map(|i| if i % 16 == 0 { 31 } else { 0 }).collect(), beats: Vec::new(), bands: Vec::new(), rgb: Vec::new() };
        let o = overview(&w, 100).unwrap();
        assert!(o.cells.iter().all(|c| (c.h[0] - 1.0 / 16.0).abs() < 1e-6), "{:?}", o.cells[0]);
    }
}
