//! OpenDeck MVP — play an MP3 with waveform visualization.
//!
//! Usage:  opendeck <path/to/file.mp3>
//!
//! Controls:
//!   Space    — play / pause
//!   ← / →   — seek ±10 seconds
//!   Esc / Q  — quit

mod audio;
pub use audio::{HostOutput, HostSlot};
mod browser;
mod dbsession;
pub mod chrome;
mod cpumeter;
mod grids;
mod input;
mod media;
mod surface;
mod prodj;
mod remotewave;
mod renderer;
mod screen;
mod cdj3000;
mod cdjface;
mod devscript;
mod groove;
mod nav;
#[cfg(feature = "renderer-sdl")]
mod sdl_backend;
#[cfg(all(feature = "renderer-sdl", target_os = "linux"))]
mod fbdev;
mod waveform_cpu;
mod settings;
mod stems;
mod separate;
mod livestems;
mod stemdsrv;
mod stemdclient;
mod modelfetch;
mod snapshot;
mod phrases;
mod taglist;
mod theme;
#[cfg(target_os = "android")]
mod android;

use anyhow::{bail, Context, Result};
use audio::AudioHandle;
use opendeck_analysis::{BeatAnalyzerImpl, WaveformBuilder, WaveformCache};
use opendeck_types::{BeatAnalyzer, BeatGrid};
use renderer::{Renderer, WgpuRenderer};
pub use input::{ControlEvent, Event, JOG_SECS_PER_TICK};
use input::{PerformMode, Screen as TopScreen, Source, UiEvent, ZOOM_LEVELS, ZOOM_DEFAULT};
use browser::{Browser, Enter, Load};
use snapshot::DeckSnapshot;
use transport::Transport;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    event::{ElementState, KeyEvent, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::{KeyCode, PhysicalKey},
    window::{Window, WindowAttributes},
};

// ── App state ─────────────────────────────────────────────────────────────────

/// Target frame interval — 60 fps.
const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

/// The character a key types into SEARCH (by physical position, US layout).
fn search_char(code: KeyCode) -> Option<char> {
    use KeyCode::*;
    let letters = [KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM,
                   KeyN, KeyO, KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ];
    let digits = [Digit0, Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9];
    if let Some(i) = letters.iter().position(|k| *k == code) { return Some((b'A' + i as u8) as char); }
    if let Some(i) = digits.iter().position(|k| *k == code) { return Some((b'0' + i as u8) as char); }
    Some(match code {
        Space => ' ', Minus => '-', Period => '.', Comma => ',', Quote => '\'',
        Semicolon => ':', BracketLeft => '(', BracketRight => ')',
        _ => return None,
    })
}

/// How many earlier tracks LOAD PREVIOUS TRACK keeps.
const HISTORY_MAX: usize = 100;

/// LOAD PREVIOUS TRACK bookkeeping for a new load: the track it replaces
/// goes to the top of `history`, and the new one leaves it.
/// Add a served track to this session's HISTORY (one session per run, id 1),
/// not twice in a row.
/// No prepared stems: split the track on the device, if it has a
/// separation model (iOS: HTDemucs in the OpenDeck folder; a desktop built
/// with `separate-onnx`: `OPENDECK_SEPARATE_MODEL`; see `separate.rs`).
/// Each split logs each step with the memory in use; on iOS also to
/// `Documents/opendeck-stems-test.txt` (only once a model was put there),
/// line by line, so a split iOS kills for memory still shows how far it got.
/// A held SLIP action: where the track was and when; the shadow runs at
/// `per_sec` interleaved samples a second (the fader's speed) from there.
#[derive(Clone, Copy, Debug)]
struct SlipHold { pos: f64, since: Instant, per_sec: f64, hot: Option<u8> }

impl SlipHold {
    fn shadow(&self, now: Instant) -> f64 { self.pos + now.duration_since(self.since).as_secs_f64() * self.per_sec }
}

fn split_on_device(path: &std::path::Path, track: &Arc<Vec<f32>>, sr: u32, job: &separate::Job) -> Result<Option<Arc<stems::StemBank>>> {
    use separate::model;
    if !model::present() { return Ok(None); }
    // A split this device runs for a linked player gives way to this one.
    struct Local;
    impl Drop for Local { fn drop(&mut self) { livestems::LOCAL_SPLIT.store(false, std::sync::atomic::Ordering::Relaxed); } }
    livestems::LOCAL_SPLIT.store(true, std::sync::atomic::Ordering::Relaxed);
    let _local = Local;
    let secs = track.len() as f64 / 2.0 / sr as f64;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mem = || { let (used, left) = model::memory_mb(); format!("mem {used} MB, {left} MB left") };
    split_trace(&format!("{} {} | {name} | {secs:.0}s track | start | {}", utc_now(), model::device(), mem()));
    // Refuse rather than be killed partway: what the model needs above what
    // the deck already uses (measured per model; see split_needs_mb).
    let (_, left) = model::memory_mb();
    let need = model::split_needs_mb();
    if left < need {
        split_trace(&format!("  not enough memory: {left} MB left, needs {need} MB"));
        return Err(separate::NotEnoughMemory { need_mb: need, have_mb: left }.into());
    }
    let res = model::with(|m| {
        split_trace(&format!("  model ready on {} | {}", model::units(), mem()));
        // The deck picks this bank up and plays each stretch as it lands.
        let bank = Arc::new(stems::StemBank::filling_split(track));
        let _ = job.bank.set(Arc::clone(&bank));
        let t = separate::separate(track, sr, m, job, &bank)?;
        bank.finish(sr);
        Ok((bank, t))
    });
    let line = match &res {
        Ok(((_, t), load_s)) => format!(
            "  done | load {load_s:.1}s | {} chunks, model {:.1}s, total {:.1}s = {:.1}x real time | {}",
            t.chunks, t.model_s, t.total_s, secs / t.total_s.max(1e-9), mem()),
        Err(e) => format!("  split failed: {e:#} | {}", mem()),
    };
    // The model stays loaded while the STEMS panel is open, so the next
    // track's split starts without the load; the deck releases it once the
    // panel has been closed a while (DeckApp::release_idle_model).
    split_trace(&line);
    let ((bank, _), _) = res?;
    Ok(Some(bank))
}

/// "IP 192.168.1.23 (en0)  ·  10.0.0.5 (en1)": the device's IPv4
/// addresses, the one Link sends from first, at most three, leaving out
/// virtual ones (containers, VPNs, Apple's peer-to-peer links) unless Link
/// is on one; "IP: no network" with none.
fn format_ips(ifs: &[(String, std::net::Ipv4Addr)], link: Option<std::net::Ipv4Addr>) -> String {
    const VIRTUAL: [&str; 12] = ["docker", "br-", "veth", "lxc", "virbr", "tailscale", "utun", "awdl", "llw", "bridge", "anpi", "vmnet"];
    let mut v: Vec<&(String, std::net::Ipv4Addr)> = ifs.iter()
        .filter(|(n, ip)| Some(*ip) == link || !VIRTUAL.iter().any(|p| n.starts_with(p)))
        .collect();
    v.sort_by_key(|(_, ip)| Some(*ip) != link);
    v.truncate(3);
    if v.is_empty() { return "IP: no network".into(); }
    format!("IP {}", v.iter().map(|(n, ip)| format!("{ip} ({n})")).collect::<Vec<_>>().join("  ·  "))
}

/// A split's input is ready and its first chunk goes to the model.
fn split_start_trace(n: usize) {
    let (used, left) = separate::model::memory_mb();
    split_trace(&format!("  input ready, {n} chunks, running chunk 1 | mem {used} MB, {left} MB left"));
}

/// After each chunk of a split: its time and the memory in use (the first
/// few, then every fifth).
fn split_chunk_trace(k: usize, n: usize, dt: f64) {
    if k < 3 || (k + 1) % 5 == 0 || k + 1 == n {
        let (used, left) = separate::model::memory_mb();
        split_trace(&format!("  chunk {}/{n} {dt:.2}s | mem {used} MB, {left} MB left", k + 1));
    }
}

/// One line of the split log: the app log, and on iOS / Android the test
/// file, opened and closed per line so it survives the app being killed.
fn split_trace(line: &str) {
    log::info!("stems: {line}");
    #[cfg(any(target_os = "ios", target_os = "android"))]
    {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(taglist::documents_dir().join("opendeck-stems-test.txt")) {
            let _ = writeln!(f, "{line}");
            let _ = f.sync_all();
        }
    }
}

/// Wall-clock time as `YYYY-MM-DD HH:MM:SS` UTC, for log lines.
fn utc_now() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (t / 86_400, t % 86_400);
    // Civil date from days since 1970 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn note_history(link: &prodj::LinkState, id: u32) {
    let Some(lib) = link.library.lock().ok().and_then(|l| l.clone()) else { return };
    let Ok(mut lib) = lib.write() else { return };
    if lib.history.is_empty() { lib.history.push((1, Vec::new())); }
    let session = &mut lib.history.last_mut().unwrap().1;
    if session.last() != Some(&id) { session.push(id); }
}

/// A load's analysis, shared between the load and its key-detection thread.
type SharedAnalysis = Arc<Mutex<opendeck_mediaserver::Analysis>>;

/// First id for tracks we serve that are not in the scanned folder: well
/// clear of the scan's 1-based ids.
const UNLISTED_ID_BASE: u32 = 0x0100_0000;

/// Serve the deck's own analysis of a local load, so a peer that looks up
/// the track our status names gets its grid, waveforms and tags now — not
/// when the library's background analysis reaches the file, and not never
/// when the file is outside the served folder (a stick, a Files-app pick).
/// Such a file gets an unlisted row under a fresh id (no menu shows it;
/// there is nothing behind it to load over NFS).  With no media server
/// running (no music folder), a dbserver with an empty library starts here
/// for it.
fn serve_loaded(link: &Arc<prodj::LinkState>, path: &std::path::Path, a: &opendeck_mediaserver::Analysis) {
    let Some(lib) = served_library(link) else { return };
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Ok(mut served) = link.served.lock() else { return };
    let Ok(mut lib) = lib.write() else { return };
    let id = match served.get(&key) {
        Some(&id) => id,
        None => {
            let id = lib.tracks.iter().map(|t| t.id).filter(|&i| i >= UNLISTED_ID_BASE).max().map_or(UNLISTED_ID_BASE, |m| m + 1);
            let title = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            lib.tracks.push(opendeck_dbserver::server::Track { id, title, unlisted: true, ..Default::default() });
            served.insert(key, id);
            id
        }
    };
    if let Some(t) = lib.track_mut(id) {
        a.apply(t);
        // The art loader only knows the scanned files.
        if t.unlisted { t.has_art = false; }
    }
    log::info!("link: serving the loaded track's analysis as id {id} ({} beats, {:.1} BPM)", a.beats.len(), a.bpm);
}

/// Update a served row with a later analysis (the key, once detected), if
/// the track is served.
fn refresh_served(link: &prodj::LinkState, path: &std::path::Path, a: &opendeck_mediaserver::Analysis) {
    update_served(link, path, |t| {
        let unlisted = t.unlisted;
        // The key thread's analysis carries the analysed grid; the deck's
        // own (hand-adjusted) grid, already served, stays.
        let (beats, bpm) = (std::mem::take(&mut t.beats), t.bpm);
        a.apply(t);
        if !beats.is_empty() { t.beats = beats; t.bpm = bpm; }
        if unlisted { t.has_art = false; }
    });
}

/// Change the served row of a local file, if it is served.
fn update_served(link: &prodj::LinkState, path: &std::path::Path, f: impl FnOnce(&mut opendeck_dbserver::server::Track)) {
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Some(id) = link.served.lock().ok().and_then(|m| m.get(&key).copied()) else { return };
    let Some(lib) = link.library.lock().ok().and_then(|l| l.clone()) else { return };
    let Ok(mut lib) = lib.write() else { return };
    if let Some(t) = lib.track_mut(id) { f(t); }
}

/// The beat grid a peer reads for the loaded track: the one the deck plays
/// to (hand-adjusted, GRID ADJUST), as the beat packets count it.
fn serve_grid(link: &prodj::LinkState, path: &std::path::Path, grid: Option<&BeatGrid>, sr: u32, frames: u64) {
    let (beats, bpm) = match grid {
        Some(g) => (opendeck_mediaserver::grid_beats(g.anchor_sample, g.bpm, g.downbeat_offset, sr, frames), g.bpm as f32),
        None => (Vec::new(), 0.0),
    };
    update_served(link, path, |t| { t.beats = beats; t.bpm = bpm; });
}

/// The cues a peer reads for the loaded track: its hot cues A–H and memory
/// cues, from interleaved sample positions (`ch` channels at `sr`).
fn served_cues(hot: &[Option<u64>; 8], memory: &[u64], looks: &CueLooks, sr: u32, ch: u32) -> Vec<opendeck_dbserver::server::Cue> {
    use opendeck_dbserver::server::Cue;
    let ms = |pos: u64| (pos as f64 / ch.max(1) as f64 / sr.max(1) as f64 * 1000.0).round() as u32;
    let dress = |c: Cue, l: Option<&CueLook>| match l {
        Some(l) => Cue { color_code: l.code, rgb: l.rgb, comment: l.comment.clone(), ..c },
        None => c,
    };
    // rekordbox's loops go out as loops.
    let mem_end = |p: u64| looks.memory_loops.iter().find(|(a, _)| *a == p).map(|&(_, b)| ms(b));
    let mut v: Vec<_> = memory.iter().map(|&p| dress(Cue { hot: 0, ms: ms(p), loop_end_ms: mem_end(p), ..Default::default() }, looks.memory_at(p))).collect();
    v.extend(hot.iter().enumerate().filter_map(|(i, c)| c.map(|p| dress(Cue {
        hot: i as u8 + 1, ms: ms(p), loop_end_ms: looks.hot_loop_end[i].map(ms), ..Default::default()
    }, looks.hot.get(i)))));
    v
}

/// The library our dbserver serves; started empty, dbserver only, when no
/// media server is running yet.  None when serving is off
/// (`OPENDECK_SERVE=0`) or the ports are taken.
fn served_library(link: &Arc<prodj::LinkState>) -> Option<opendeck_dbserver::server::SharedLibrary> {
    if let Some(l) = link.library.lock().ok().and_then(|l| l.clone()) { return Some(l); }
    if std::env::var("OPENDECK_SERVE").map(|v| v == "0").unwrap_or(false) { return None; }
    let lib = opendeck_dbserver::server::Library { tracks: Vec::new(), name: "OpenDeck".into(), art: None, history: Vec::new() }.shared();
    let l = Arc::clone(link);
    match opendeck_dbserver::server::Server::start_on(Arc::clone(&lib), Arc::new(move || l.player()), prodj::media_bind_ip(), 0, opendeck_dbserver::PORT_QUERY) {
        Ok(db) => log::info!("link: dbserver on {} for the loaded track (no music folder served)", db.db_port),
        Err(e) => { log::warn!("link: no dbserver for the loaded track: {e:#}"); return None; }
    }
    if let Ok(mut g) = link.library.lock() { *g = Some(Arc::clone(&lib)); }
    Some(lib)
}

/// Where a loaded track lives, for our status packets: player 0 = us.
fn track_ref(load: &Load, link: &prodj::LinkState) -> Option<opendeck_link::prodj::TrackRef> {
    use opendeck_link::prodj::TrackRef;
    match load {
        Load::Local { path, .. } => {
            let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            let id = link.served.lock().ok().and_then(|m| m.get(&key).copied()).unwrap_or(0);
            Some(TrackRef { player: 0, slot: 3, kind: 1, id })
        }
        Load::Db { ip, id, rekordbox, sd, .. } => Some(TrackRef {
            player: link.peer_player(*ip)?,
            slot: if *rekordbox { 4 } else if *sd { 2 } else { 3 },
            kind: 1,
            id: *id,
        }),
        Load::Link { ip, id, .. } => Some(TrackRef { player: link.peer_player(*ip)?, slot: 3, kind: 1, id: *id }),
    }
}

fn record_load(history: &mut Vec<Load>, loaded: &mut Option<Load>, load: Load) {
    if let Some(prev) = loaded.replace(load.clone()) {
        if prev != load {
            history.retain(|l| *l != prev);
            history.insert(0, prev);
        }
    }
    history.retain(|l| *l != load);
    history.truncate(HISTORY_MAX);
}

#[cfg(test)]
mod track_ref_tests {
    use super::{track_ref, Load};
    use opendeck_link::prodj::TrackRef;
    use std::net::Ipv4Addr;

    #[test]
    fn status_names_where_the_loaded_track_lives() {
        let link = crate::prodj::LinkState::new(3);
        let cdj = Ipv4Addr::new(169, 254, 5, 55);
        link.peers.lock().unwrap().insert(1, cdj);
        let dir = tempfile::tempdir().unwrap();
        let served = dir.path().join("a.mp3");
        std::fs::write(&served, b"x").unwrap();
        link.served.lock().unwrap().insert(std::fs::canonicalize(&served).unwrap(), 42);

        // A file we serve: ours, with the ID our database answers to.
        let local = Load::Local { path: served.clone(), analyze: None };
        assert_eq!(track_ref(&local, &link), Some(TrackRef { player: 0, slot: 3, kind: 1, id: 42 }));
        // A file we do not serve: ours, nothing to look up.
        let other = Load::Local { path: dir.path().join("b.mp3"), analyze: None };
        assert_eq!(track_ref(&other, &link).map(|t| t.id), Some(0));
        // From a player's USB, SD, or rekordbox: that player, its slot and ID.
        let db = |rekordbox, sd| Load::Db { ip: cdj, id: 7, title: String::new(), rekordbox, sd };
        assert_eq!(track_ref(&db(false, false), &link), Some(TrackRef { player: 1, slot: 3, kind: 1, id: 7 }));
        assert_eq!(track_ref(&db(false, true), &link).unwrap().slot, 2);
        assert_eq!(track_ref(&db(true, false), &link).unwrap().slot, 4);
        // Over NFS from the export: that player's USB, the export's ID.
        let nfs = Load::Link { ip: cdj, rel_path: "Contents/x.mp3".into(), analyze_rel: String::new(), id: 99 };
        assert_eq!(track_ref(&nfs, &link), Some(TrackRef { player: 1, slot: 3, kind: 1, id: 99 }));
        // Playing our own tracks fills this session's HISTORY, once per play in a row.
        let lib = opendeck_dbserver::server::Library { tracks: vec![], name: "t".into(), art: None, history: vec![] }.shared();
        *link.library.lock().unwrap() = Some(std::sync::Arc::clone(&lib));
        for id in [42, 42, 7, 42] { super::note_history(&link, id); }
        assert_eq!(lib.read().unwrap().history, vec![(1, vec![42, 7, 42])]);
        // A player we no longer see: no claim about it.
        let gone = Load::Link { ip: Ipv4Addr::new(169, 254, 7, 7), rel_path: String::new(), analyze_rel: String::new(), id: 1 };
        assert_eq!(track_ref(&gone, &link), None);
    }

    /// The deck's analysis of a local load is served at once: into the
    /// scanned row for a served file, into an unlisted row (same id on a
    /// reload, in no menu) for one outside the folder.
    #[test]
    fn loaded_track_analysis_is_served() {
        use opendeck_dbserver::server::{Library, Track};
        let link = std::sync::Arc::new(crate::prodj::LinkState::new(3));
        let dir = tempfile::tempdir().unwrap();
        let (inside, outside) = (dir.path().join("in.mp3"), dir.path().join("stick.mp3"));
        for p in [&inside, &outside] { std::fs::write(p, b"x").unwrap(); }
        let lib = Library { tracks: vec![Track { id: 1, title: "in".into(), path: "/in.mp3".into(), ..Default::default() }],
                            name: "t".into(), art: None, history: vec![] }.shared();
        *link.library.lock().unwrap() = Some(std::sync::Arc::clone(&lib));
        link.served.lock().unwrap().insert(std::fs::canonicalize(&inside).unwrap(), 1);
        let a = opendeck_mediaserver::Analysis { title: "Song".into(), bpm: 124.0, beats: vec![(1, 124.0, 10), (2, 124.0, 494)],
                                                 detail: vec![0x21; 30], has_art: true, ..Default::default() };

        super::serve_loaded(&link, &inside, &a);
        let l = lib.read().unwrap();
        assert_eq!((l.track(1).unwrap().bpm, l.track(1).unwrap().beats.len(), l.tracks.len()), (124.0, 2, 1));
        drop(l);

        super::serve_loaded(&link, &outside, &a);
        let id = track_ref(&Load::Local { path: outside.clone(), analyze: None }, &link).unwrap().id;
        assert_eq!(id, super::UNLISTED_ID_BASE);
        {
            let l = lib.read().unwrap();
            let t = l.track(id).unwrap();
            assert!(t.unlisted && !t.has_art && t.beats.len() == 2 && t.title == "Song");
            assert_eq!(l.listed().map(|t| t.id).collect::<Vec<_>>(), vec![1], "never in a menu");
        }
        // Reloaded: the same row, not a second one; a later key lands in it.
        super::serve_loaded(&link, &outside, &a);
        super::refresh_served(&link, &outside, &opendeck_mediaserver::Analysis { key: "Am".into(), ..a.clone() });
        {
            let l = lib.read().unwrap();
            assert_eq!(l.tracks.len(), 2);
            assert_eq!(l.track(id).unwrap().key, "Am");
        }
        // GRID ADJUST: the served grid is the one the deck plays to, at
        // 1 kHz here (a beat every 500 frames from 100), and a later key
        // refresh does not put the analysed grid back.
        let g = opendeck_types::BeatGrid::new_constant(100, 120.0);
        super::serve_grid(&link, &outside, Some(&g), 1000, 2000);
        super::refresh_served(&link, &outside, &a);
        let l = lib.read().unwrap();
        let t = l.track(id).unwrap();
        assert_eq!((t.bpm, t.beats.iter().map(|b| b.2).collect::<Vec<_>>()), (120.0, vec![100, 600, 1100, 1600]));
        drop(l);
        // Cues: the deck's hot and memory cues (stereo samples at 1 kHz)
        // become the served row's cue list, and a later key refresh keeps it.
        let mut hot = [None; 8];
        hot[0] = Some(2 * 1500);
        hot[2] = Some(2 * 250);
        let cues = super::served_cues(&hot, &[2 * 40], &super::CueLooks::default(), 1000, 2);
        let c = |hot: u8, ms: u32| opendeck_dbserver::server::Cue { hot, ms, ..Default::default() };
        assert_eq!(cues, vec![c(0, 40), c(1, 1500), c(3, 250)]);
        super::update_served(&link, &outside, |t| t.cues = cues.clone());
        super::refresh_served(&link, &outside, &a);
        assert_eq!(lib.read().unwrap().track(id).unwrap().cues, cues);
    }
}

#[cfg(test)]
mod stream_load_tests {
    use super::*;

    /// A 16-bit stereo WAV: `lead` seconds of silence, then a 440 Hz tone.
    pub(super) fn wav(path: &std::path::Path, sr: u32, secs: f64, lead: f64) {
        let n = (sr as f64 * secs) as u32;
        let mut d = Vec::new();
        for i in 0..n {
            let t = i as f64 / sr as f64;
            let v = if t < lead { 0 } else { ((t * 440.0 * std::f64::consts::TAU).sin() * 12_000.0) as i16 };
            d.extend_from_slice(&v.to_le_bytes()); d.extend_from_slice(&v.to_le_bytes());
        }
        let mut f = Vec::new();
        f.extend_from_slice(b"RIFF"); f.extend_from_slice(&(36 + d.len() as u32).to_le_bytes()); f.extend_from_slice(b"WAVEfmt ");
        f.extend_from_slice(&16u32.to_le_bytes()); f.extend_from_slice(&1u16.to_le_bytes()); f.extend_from_slice(&2u16.to_le_bytes());
        f.extend_from_slice(&sr.to_le_bytes()); f.extend_from_slice(&(sr * 4).to_le_bytes()); f.extend_from_slice(&4u16.to_le_bytes());
        f.extend_from_slice(&16u16.to_le_bytes()); f.extend_from_slice(b"data"); f.extend_from_slice(&(d.len() as u32).to_le_bytes());
        f.extend_from_slice(&d);
        std::fs::write(path, f).unwrap();
    }

    /// The deck is playable long before the whole track is decoded, at the
    /// first sound plus PLAYABLE_SECS, knowing the full length; every later
    /// buffer starts with the earlier one; the last is the whole track at
    /// the deck rate.
    #[test]
    fn a_track_streams_in_playable_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.wav");
        wav(&path, 48_000, 30.0, 1.0);
        let prep = Prep { deck_sr: 44_100, deck_ch: 2, auto_cue: true, auto_cue_level_db: -48.0,
                          cache_dir: dir.path().join("cache"), link: None, load_gen: Arc::new(AtomicU64::new(0)), gen: 0 };
        let (tx, rx) = mpsc::channel();
        DeckApp::prepare_local(prep, path, None, &tx).unwrap();
        drop(tx);
        let msgs: Vec<LoadMsg> = rx.iter().collect();
        let full = 30 * 44_100 * 2;
        let LoadMsg::Ready(p) = &msgs[0] else { panic!("first message is the playable start") };
        let cue_s = p.cue_pt as f64 / (44_100.0 * 2.0);
        assert!((cue_s - 1.0).abs() < 0.01, "AUTO CUE at the first sound: {cue_s}");
        let ready_s = p.samples.len() as f64 / (44_100.0 * 2.0);
        assert!(ready_s >= 1.0 + PLAYABLE_SECS && ready_s < 10.0, "playable with {ready_s:.1}s decoded");
        assert_eq!(p.total, full as u64, "full length known from the header");
        let mut prev = Arc::clone(&p.samples);
        let mut last = None;
        for m in &msgs[1..] {
            let LoadMsg::Grow(g) = m else { panic!("then only growth") };
            assert_eq!(&g.samples[..prev.len()], &prev[..], "a growing buffer keeps what was played");
            prev = Arc::clone(&g.samples);
            last = Some(g);
        }
        let g = last.expect("a final buffer");
        assert!(g.done);
        assert_eq!(g.samples.len(), full);
        assert!(g.grid.is_some() || g.link_analysis.is_some());
    }

    /// A newer LOAD stops an older one: it sends nothing more.
    #[test]
    fn a_superseded_load_stops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.wav");
        wav(&path, 44_100, 20.0, 0.0);
        let gen = Arc::new(AtomicU64::new(1));
        let prep = Prep { deck_sr: 44_100, deck_ch: 2, auto_cue: false, auto_cue_level_db: -48.0,
                          cache_dir: dir.path().join("cache"), link: None, load_gen: Arc::clone(&gen), gen: 0 };
        let (tx, rx) = mpsc::channel();
        assert!(DeckApp::prepare_local(prep, path, None, &tx).is_err(), "superseded");
        drop(tx);
        assert_eq!(rx.iter().count(), 0);
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    /// The CDJ-3000's waveform zoom, measured on the unit: 18 px per beat at
    /// 128 BPM on its 1280 px field, 5.3 times as wide a window as the XDJ.
    #[test]
    fn cdj_zoom_is_5_3_times_the_xdj() {
        for z in 0..ZOOM_LEVELS.len() {
            let (x, c) = (DeckApp::cols_for(settings::Skin::Xdj1000Mk2, z), DeckApp::cols_for(settings::Skin::Cdj3000, z));
            assert!((c / x - 5.3).abs() < 1e-4, "level {z}: {c} vs {x}");
        }
    }

    #[test]
    fn search_keys_type_letters_digits_and_punctuation() {
        use KeyCode::*;
        assert_eq!(search_char(KeyA), Some('A'));
        assert_eq!(search_char(KeyZ), Some('Z'));
        assert_eq!(search_char(Digit0), Some('0'));
        assert_eq!(search_char(Digit9), Some('9'));
        assert_eq!(search_char(Space), Some(' '));
        assert_eq!(search_char(Minus), Some('-'));
        assert_eq!(search_char(Quote), Some('\''));
        for k in [Enter, Escape, Backspace, ArrowUp, Tab, F1] { assert_eq!(search_char(k), None, "{k:?}"); }
    }
    fn t(n: &str) -> Load { Load::Local { path: n.into(), analyze: None } }

    #[test]
    fn history_is_newest_first_without_the_loaded_track() {
        let (mut h, mut cur) = (Vec::new(), None);
        record_load(&mut h, &mut cur, t("a"));
        assert!(h.is_empty(), "the first load has nothing before it");
        record_load(&mut h, &mut cur, t("b"));
        record_load(&mut h, &mut cur, t("c"));
        assert_eq!(h, vec![t("b"), t("a")]);
        // Reloading an earlier track moves it out; what it replaced goes on top.
        record_load(&mut h, &mut cur, t("a"));
        assert_eq!(h, vec![t("c"), t("b")]);
        // Reloading the same track changes nothing.
        record_load(&mut h, &mut cur, t("a"));
        assert_eq!(h, vec![t("c"), t("b")]);
        for i in 0..2 * HISTORY_MAX { record_load(&mut h, &mut cur, t(&i.to_string())); }
        assert_eq!(h.len(), HISTORY_MAX);
    }
}

/// Which middle-band mode the deck screen is showing.  PERFORM comes later.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ScreenMode { Playback, Browse, Info, Perform, TagList, Menu, Source, History }

/// The window and input side of a render backend.  winit + egui-winit on the
/// wgpu path; the SDL backend brings its own window, event pump and egui
/// input translation.  `render_frame` asks this for the frame's geometry and
/// input and never touches a window type directly.
enum Host {
    Winit { window: Arc<Window>, egui_state: egui_winit::State },
    #[cfg(feature = "renderer-sdl")]
    Sdl(sdl_backend::SdlHost),
}

impl Host {
    fn scale_factor(&self) -> f32 {
        match self {
            Host::Winit { window, .. } => window.scale_factor() as f32,
            #[cfg(feature = "renderer-sdl")]
            Host::Sdl(h) => h.scale_factor(),
        }
    }
    /// The drawable's size in pixels.
    fn size_px(&self) -> (u32, u32) {
        match self {
            Host::Winit { window, .. } => {
                // Under fill the layout is wider than the window (see
                // renderer::fill_layout); publish the squeeze for this frame.
                let s = window_px(window);
                let (w, h, xs) = renderer::fill_layout(s.width, s.height);
                renderer::set_squeeze_x(xs);
                (w, h)
            }
            #[cfg(feature = "renderer-sdl")]
            Host::Sdl(h) => h.size_px(),
        }
    }
    fn take_egui_input(&mut self) -> egui::RawInput {
        match self {
            Host::Winit { window, egui_state } => {
                let mut raw = egui_state.take_egui_input(window.as_ref());
                // Fill: egui sees the layout's size; a touch or pointer at
                // window x is at layout x / squeeze.
                let s = window_px(window);
                let (w, h, xs) = renderer::fill_layout(s.width, s.height);
                if xs != 1.0 {
                    let ppp = window.scale_factor() as f32;
                    raw.screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO,
                        egui::vec2(w as f32 / ppp, h as f32 / ppp)));
                    for e in &mut raw.events {
                        match e {
                            egui::Event::PointerMoved(p) => p.x /= xs,
                            egui::Event::PointerButton { pos, .. } => pos.x /= xs,
                            egui::Event::Touch { pos, .. } => pos.x /= xs,
                            _ => {}
                        }
                    }
                }
                raw
            }
            #[cfg(feature = "renderer-sdl")]
            Host::Sdl(h) => h.take_egui_input(),
        }
    }
    fn handle_platform_output(&mut self, out: egui::PlatformOutput) {
        match self {
            Host::Winit { window, egui_state } => egui_state.handle_platform_output(window.as_ref(), out),
            #[cfg(feature = "renderer-sdl")]
            Host::Sdl(_) => {}
        }
    }
    /// Ask for another frame.  The SDL loop renders continuously, so it is a
    /// no-op there.
    fn request_redraw(&self) {
        match self {
            Host::Winit { window, .. } => window.request_redraw(),
            #[cfg(feature = "renderer-sdl")]
            Host::Sdl(_) => {}
        }
    }
    /// Safe-area insets in points (left, top, right, bottom).
    fn insets(&self, ppp: f32, win: egui::Rect) -> (f32, f32, f32, f32) {
        match self {
            Host::Winit { window, .. } => phone_insets(window, ppp, win),
            #[cfg(feature = "renderer-sdl")]
            Host::Sdl(_) => screen::PHONE_INSETS,
        }
    }
}

/// A CDJ-3000 panel key being held (see `DeckApp::panel_key`).
struct PanelHeld {
    key: &'static str,
    since: Instant,
    /// Its press returned a release to send when it comes up (CUE, a pad).
    release: bool,
    /// Where the playhead was at the press, for SEARCH scanning.
    from: f64,
}

/// The ports a LINK load reaches a peer on: the dbserver port query and,
/// when set, one portmapper (else a player's 111, then rekordbox's 50111).
#[derive(Clone, Copy, Debug)]
struct LinkPorts { query: u16, portmap: Option<u16> }

impl Default for LinkPorts {
    fn default() -> Self { LinkPorts { query: opendeck_dbserver::PORT_QUERY, portmap: None } }
}

impl LinkPorts {
    fn nfs(&self, ip: std::net::Ipv4Addr, rekordbox: bool) -> Result<opendeck_nfs::Nfs> {
        match self.portmap {
            Some(p) => opendeck_nfs::Nfs::connect_at(ip, p),
            None if rekordbox => opendeck_nfs::Nfs::connect_at(ip, opendeck_nfs::PORTMAP_REKORDBOX),
            None => opendeck_nfs::Nfs::connect_any(ip),
        }
    }
}

struct DeckApp {
    // Provided before event loop starts.
    path:         PathBuf,
    waveform:     WaveformCache,
    audio:        AudioHandle,
    beat_grid:    Option<BeatGrid>,
    /// The grid as analysed / read from rekordbox, before any GRID ADJUST —
    /// what RESET restores.
    grid_orig:    Option<BeatGrid>,
    /// Hand-corrected grids by track path (grids.json).
    grids:        grids::GridStore,
    screen_mode:  ScreenMode,
    browser:      Browser,
    /// TAG LIST — the on-the-fly playlist; persisted (see taglist.rs).
    tag_list:     taglist::TagList,
    /// MENU / UTILITY settings; persisted (see settings.rs).
    settings:     settings::Settings,
    menu_cursor:  usize,
    /// MENU's ABOUT screen is open (the version, support, addresses).
    about:        bool,
    /// SOURCE screen: highlighted row.
    source_cursor: usize,
    /// Where the loaded track came from (marks its SOURCE row "Loaded").
    loaded: Option<Load>,
    /// Tracks loaded before the current one, newest first (LOAD PREVIOUS
    /// TRACK), and that list's highlight (none until the selector turns).
    history: Vec<Load>,
    history_cursor: Option<usize>,
    /// The cue point was set by hand (CUE while paused off the cue, or a
    /// memory point called), not just placed at load. Lights the CDJ's SNAP
    /// GRID (CUE), as the unit does.
    cue_set: bool,
    /// Dev: OPENDECK_SCRIPT, timed actions for end-to-end tests.
    script: Option<(devscript::Script, Instant)>,

    // Second beat grid — tempo controlled by Deck B on the MIDI controller.
    fader_speed:  Arc<AtomicU32>,  // f32 bits; pitch-fader speed (no jog nudge)
    beat2_bpm:    Arc<AtomicU32>,  // f32 bits; BPM of the second grid
    beat2_player: Arc<AtomicU32>, // player number of the last Link beat sender
    beat2_bib:    Arc<AtomicU32>, // external deck's beat within its bar (1-4, 0=unknown)
    link:         Arc<prodj::LinkState>,
    /// Shared with the ProDJ sender; updated on load so Link sync/broadcast use
    /// the current track's grid.
    link_grid:    Arc<arc_swap::ArcSwap<Option<BeatGrid>>>,
    /// Enable ProDJ Link sending (beats/status/master); set true by MASTER.
    link_send:    Arc<AtomicBool>,
    prev_beat2_bpm:    f32,       // detect BPM changes for logging
    /// The other deck's beat phase (phase-locked free-run, see `PeerPhase`).
    beat2_phase:       prodj::PeerPhase,
    prev_pos:          u64,       // previous frame's audio position (scroll instrument)
    /// CUE/PLAY rules — cue point, whether the playhead sits on it, whether a
    /// preview is in progress.  Lives in `crates/transport` so the behaviour can
    /// be verified against `specs/xdj-1000mk2/` without an audio device.
    transport:         Transport,
    smoothed_pos:      f64,       // phase-locked playhead, source samples
    resync_frames:     u32,       // consecutive frames the reference has been far off
    refresh_interval:  Duration,  // display period; each frame lands in one of these
    frame_count:       u64,
    remain_mode:       bool,      // time display: REMAIN vs TIME
    key_lock:          bool,      // Master Tempo: mirrors audio.key_lock (DSP truth)
    auto_cue:          bool,      // AUTO CUE: cue at first sound on load (on by default, as the unit)
    slip:              bool,
    zoom_level:        usize,     // index into ZOOM_LEVELS
    zoom_grid_mode:    bool,
    phase_ticks_view:  bool,
    /// Render the full physical faceplate (jog, fader, buttons) around the
    /// screen.  Off by default — the Pi/hardware target runs screen-only.
    faceplate:         bool,
    portrait:          bool,   // iPad 13" portrait chrome (OPENDECK_PORTRAIT=1)
    /// iPhone layout (`OPENDECK_PHONE=1`, or an iOS window narrower than an
    /// iPad's): two pages, SCREEN and CONTROLS, flipped with a two-finger
    /// swipe (up = controls).  `phone_controls` is the page showing.
    phone:             bool,
    phone_controls:    bool,
    /// Two-finger swipe in progress: vertical travel so far, and whether it
    /// already flipped the page (one flip per gesture).
    swipe_acc:         f32,
    swipe_done:        bool,
    /// Same-thread sources (keyboard, touch) push here.
    events:            Vec<Event>,
    /// Off-thread sources (MIDI, later HID/serial) send here; drained per frame.
    event_rx:          mpsc::Receiver<Event>,
    /// Deck state mirrored to control-surface LEDs; refreshed every frame.
    indicators:        Arc<surface::Indicators>,
    /// A network load in progress: the fetch thread's result channel and the
    /// name being loaded.  The deck keeps running until the bytes arrive.
    fetch_rx:          Option<mpsc::Receiver<LoadMsg>>,
    /// Where a LINK load finds a peer's services (players: always the
    /// standard ports; tests: loopback servers on free ports).
    link_ports:        LinkPorts,
    /// The stems job for the loaded track (see `stems.rs`).
    stems_rx:          Option<mpsc::Receiver<Result<Option<Arc<stems::StemBank>>>>>,
    /// The loaded track has no prepared stems and the stem model is still
    /// downloading: split it once the model is in.
    stems_await_model: bool,
    /// This device could not give a split the memory it needs.
    stems_no_memory: bool,
    /// A split has been started (or refused) for the loaded track.
    stems_split_tried: bool,
    /// A split loaded the stem model and nothing has released it yet.
    stems_model_held: bool,
    /// When the STEMS panel was last seen closed with the model held.
    stems_model_idle: Option<Instant>,
    /// iOS memory warnings already acted on.
    mem_warnings_seen: i32,
    /// MENU footer addresses and when they were looked up.
    ip_cache: (Option<Instant>, String),
    /// An on-device split in progress (progress, cancel), see `separate.rs`.
    stems_job:         Option<Arc<separate::Job>>,
    /// What the enlarged waveform shows now: the stem mix of (bank, gains,
    /// column count), or None for the track's own.
    stem_wave_key:     Option<(usize, [u32; 3], usize)>,
    pub loading:       Option<String>,
    /// Counts LOADs; an in-flight load stops when it is no longer the latest.
    load_gen:          Arc<AtomicU64>,
    play_on_load:      bool,      // dev autoload: start playback once the load lands
    /// VINYL-mode drag began while playing: resume on release.
    jog_hold_resume:   bool,
    /// Jog nudge: a temporary speed offset that snaps back when the wheel stops.
    jog_offset:        f32,
    jog_until:         Option<Instant>,
    /// The enlarged waveform is being dragged and the transport was held for it.
    wave_hold_resume:  bool,
    /// Memory points (interleaved sample indices, sorted): rekordbox's from the
    /// ANLZ on load, plus any set with MEMORY.  CALL ◀▶ steps through them;
    /// DELETE removes the one the deck is cued at.  In-session for now.
    memory_cues:       Vec<u64>,
    /// The loaded track's own tags (ID3 etc.) — title/artist for the title bar
    /// and the INFO screen.
    track_tags:        opendeck_decode::TrackTags,
    /// Hot cues A–H (interleaved sample index, or empty): rekordbox's from the
    /// ANLZ on load, plus any set from the PERFORM pads.  In-session for now.
    hot_cues:          [Option<u64>; 8],
    /// What rekordbox says about each cue beyond its position: colour and
    /// comment (hot cues A–H by slot; memory points by position).  A cue set
    /// on the deck has none.
    cue_looks:         CueLooks,
    /// The loaded track's phrases (WAVEFORM DIVISIONS → PHRASE) and where
    /// they came from: the stick's rekordbox analysis, else our own.
    phrases:           Vec<phrases::PhraseSpan>,
    phrases_src:       Option<phrases::Source>,
    /// PERFORM screen state: pad mode, which bank the four pads show (0 = A–D,
    /// 1 = E–H), and whether DELETE –CALL is armed (next pad tap deletes).
    perform_mode:      PerformMode,
    perform_bank:      u8,
    perform_delete:    bool,
    /// Beat length of the active BEAT LOOP (0 = a manual IN/OUT loop), so the
    /// matching pad lights.  The loop itself lives on `audio.loop_*`.
    loop_beats:        f32,
    /// IN pressed since the last load or loop: OUT has a start to close from.
    loop_in_set:       bool,
    /// SLIP: while a loop / held hot cue is in progress with SLIP on, the
    /// playhead the track WOULD be at — (audible position when the action
    /// began, audio.source_consumed then).  Shadow = pos + consumed-since.
    /// Ending the action jumps there; a manual seek cancels it.
    slip_anchor:       Option<(f64, u64)>,
    /// SLIP for a held action (a hot cue held, the platter held in VINYL),
    /// where the audio stops counting: the shadow runs in wall time.
    slip_hold:         Option<SlipHold>,
    exit_after_capture: bool,
    /// Dev script: buttons held (`hold=`), and the lamp report / screenshot
    /// due this frame (`lamps=`, `shot=`).
    script_held: Vec<String>,
    /// CDJ-3000 panel keys held down on the sub-CPU (`surface::subucom`).
    panel_held: Vec<PanelHeld>,
    /// LCD touches from the panel (screen fractions, down), fed to egui as
    /// pointer events on the next frame.
    panel_touch: Vec<(f32, f32, bool)>,
    panel_touch_down: bool,
    /// A pop-up message and when it goes (the CDJ-3000 screen's notices).
    notice: Option<(String, Instant)>,
    /// Where the loaded track parked its cue on load (the auto cue): TRACK
    /// SEARCH |◀◀ goes back there.
    load_cue: u64,
    script_lamps: Option<String>,
    script_shot: Option<String>,

    /// Hosted beside other decks in one event loop (the plugin): closing
    /// this deck's window closes only this deck, not the loop.
    multi:       bool,
    /// Set when this deck's window was closed (multi only).
    closed:      bool,
    /// The servers and Link threads `run` starts for this deck; they stop
    /// when the deck is dropped.
    guards:      Vec<Box<dyn std::any::Any>>,
    // Created on first `resumed` (winit) or by the SDL loop.
    host:        Option<Host>,
    renderer:    Option<Box<dyn Renderer>>,
    egui_ctx:    egui::Context,
    /// Procedurally shaded faceplate sprites (jog, buttons), baked per size.
    chrome:         chrome::ChromeCache,

    /// Time of the last rendered frame, used to cap to FRAME_INTERVAL.
    last_render: Instant,
    /// Wall-clock cost of the previous frame's render_frame body, so a spike
    /// detector can split a long inter-frame gap into "our code was slow" vs
    /// "the scheduler/compositor didn't wake us".
    last_frame_total: Duration,
    /// Count of inter-frame gaps that exceeded the spike threshold.
    frame_spikes: u64,
    /// Start of the current frame-rate measurement window (heartbeat log).
    fps_window: Instant,
    /// OPENDECK_PACE=hybrid: add a safety-net timer so a late/missing compositor
    /// frame callback doesn't freeze the UI — we self-drive a frame instead.
    hybrid_pace: bool,
    /// True while the window is occluded (iOS background).  We stop rendering and
    /// stop requesting redraws so the app can quiesce and be suspended cleanly;
    /// see the WindowEvent::Occluded handler for the full rationale.
    occluded: bool,
    /// Frame pacing while nothing moves (paused, no touch, nothing loading):
    /// render at this rate instead of the display's.  `None` = always the
    /// display rate.  iOS defaults to 10 fps idle; OPENDECK_IDLE_FPS overrides
    /// (0 = off).  The deck's screen is static when paused apart from the
    /// flashing play lamp, and a phone drawing 60 frames a second of it for an
    /// hour is what made it warm.
    idle_fps: Option<f32>,
    /// What the last frame decided for the next: due at the display rate
    /// (playing, loading, input, egui animating) or at `idle_fps`.
    full_rate: bool,
    /// Last frame that saw pointer/touch input; full rate is held for a
    /// second after, so a tap's feedback and a scroll are never throttled.
    last_input: Instant,
    /// Whether the iOS auto-lock is currently held off (see `AWAKE_IDLE`).
    keep_awake: bool,
    /// The other player's waveform for the CDJ-3000 screen's waveform meter.
    remote: remotewave::Remote,
    /// Last-seen audio glitch counters, to log only on change.
    prev_underruns: u64,
    prev_drops:     u64,
    /// GROOVE: the X-PAD and SAMPLER pages and their tab bar (`groove/`).
    groove:         groove::Groove,
    /// The tab bar is shown (off on the bare CDJ-3000 LCD, or OPENDECK_GROOVE=0).
    groove_tabs:    bool,
    /// The CDJ player is part of the app (`cdj_enabled`).  Off: no DECK
    /// page, and nothing but GROOVE's keys reaches the deck.
    cdj:            bool,
}

/// Display/deck flags copied out of DeckApp so a snapshot can borrow only
/// `path`, `beat_grid` and `audio` — leaving `renderer` free to be borrowed
/// mutably in the same frame.
#[derive(Clone, Copy)]
struct UiFlags {
    key_lock: bool, jog_vinyl: bool, remain_mode: bool, auto_cue: bool, slip: bool, sync: bool, master: bool,
    zoom_grid_mode: bool, grid_edited: bool, cue_set: bool, sync_offset: f32, source_link: bool, phase_ticks_view: bool, linked: bool, master_player: u8,
    player: u8,
    cue_point: u64,
    hot_cues: [Option<u64>; 8],
    hot_rgb: [Option<(u8, u8, u8)>; 8],
    perform_mode: PerformMode, perform_bank: u8, perform_delete: bool,
    loop_active: bool, loop_start: u64, loop_end: u64, loop_beats: f32,
    tempo_range: f32, quantize: bool,
    slip_shadow: Option<u64>,
}

/// The LED-feedback view of the deck (`surface::Indicators`).
fn surface_bits(f: &UiFlags, playing: bool, cued: bool) -> u32 {
    use surface::bit::*;
    let mut b = 0;
    if playing       { b |= PLAYING; }
    if cued          { b |= CUED; }
    if f.sync        { b |= SYNC; }
    if f.master      { b |= MASTER; }
    if f.loop_active { b |= LOOP; }
    if f.slip        { b |= SLIP; }
    if f.key_lock    { b |= KEY_LOCK; }
    if f.jog_vinyl   { b |= VINYL; }
    if f.linked      { b |= LINKED; }
    for (i, c) in f.hot_cues.iter().enumerate() { if c.is_some() { b |= HOT_CUE0 << i; } }
    b
}

#[allow(clippy::too_many_arguments)]
fn make_snapshot<'a>(
    path: &'a std::path::Path, beat_grid: Option<&'a BeatGrid>, memory_cues: &'a [u64],
    tags: &'a opendeck_decode::TrackTags, audio: &AudioHandle, f: UiFlags,
    pos: u64, playing: bool, speed: f32, fader_speed: f32, beat2_bpm: f32, beat2_phase_beats: f32, beat2_beat_in_bar: u8,
) -> DeckSnapshot<'a> {
    DeckSnapshot {
        // Title bar shows the tagged title when the file has one (as the unit
        // does), else the filename.
        title:         if path.as_os_str().is_empty() { "NO TRACK" }
                       else { tags.title.as_deref()
                                .unwrap_or_else(|| path.file_name().and_then(|n| n.to_str()).unwrap_or("unknown")) },
        loading:       None,
        notice:        None,
        stems:         snapshot::StemsView::default(),
        tags,
        file:          path.file_name().and_then(|n| n.to_str()).unwrap_or(""),
        position:      pos,
        sample_rate:   audio.sample_rate,
        channels:      audio.channels,
        total_samples: audio.len() as u64,
        cue_point:     f.cue_point,
        memory_cues,
        phrases:       &[],
        divisions:     Default::default(),
        hot_cues:      f.hot_cues,
        hot_rgb:       f.hot_rgb,
        perform_mode:  f.perform_mode,
        perform_bank:  f.perform_bank,
        perform_delete: f.perform_delete,
        loop_active:   f.loop_active,
        loop_start:    f.loop_start,
        loop_end:      f.loop_end,
        loop_beats:    f.loop_beats,
        tempo_range:   f.tempo_range,
        quantize:      f.quantize,
        slip_shadow:   f.slip_shadow,
        playing, speed, fader_speed,
        key_lock:      f.key_lock,
        jog_vinyl:     f.jog_vinyl,
        remain_mode:   f.remain_mode,
        auto_cue:      f.auto_cue,
        slip:          f.slip,
        sync:          f.sync,
        master:        f.master,
        zoom_grid_mode: f.zoom_grid_mode,
        grid_edited:   f.grid_edited,
        cue_set:       f.cue_set,
        sync_offset:   f.sync_offset,
        source_link:   f.source_link,
        phase_ticks_view: f.phase_ticks_view,
        linked:        f.linked,
        master_player: f.master_player,
        player:        f.player,
        link_addr:     String::new(),
        ip_line:       String::new(),
        link_peers:    String::new(),
        cols_visible:  ZOOM_LEVELS[ZOOM_DEFAULT],
        local_wave: None, remote_wave: None, peers: Vec::new(), info_player: 0, remote_info: None,
        beat_grid,
        beat2_bpm,
        beat2_phase_beats,
        beat2_beat_in_bar,
        key_shift:     audio.key_shift.load(Ordering::Relaxed) as i8,
    }
}

// ── Render-thread phase profiler (debug only) ─────────────────────────────────
// Accumulates per-phase timings on the render thread and logs a rolling average
// every 120 frames, so we can see whether the egui closure, tessellation, or GPU
// submit dominates — without per-frame log spam skewing the numbers.
thread_local! {
    static PERF: std::cell::RefCell<std::collections::BTreeMap<&'static str, (f64, u32)>> =
        std::cell::RefCell::new(std::collections::BTreeMap::new());
    static PERF_N: std::cell::Cell<u32> = std::cell::Cell::new(0);
}
pub fn perf_accum(phase: &'static str, dt: std::time::Duration) {
    if !log::log_enabled!(log::Level::Debug) { return; }
    PERF.with(|m| {
        let mut m = m.borrow_mut();
        let e = m.entry(phase).or_insert((0.0, 0));
        e.0 += dt.as_secs_f64() * 1000.0; e.1 += 1;
    });
}
pub fn perf_tick() {
    if !log::log_enabled!(log::Level::Debug) { return; }
    let n = PERF_N.with(|c| { let v = c.get() + 1; c.set(v); v });
    if n % 120 != 0 { return; }
    PERF.with(|m| {
        let mut m = m.borrow_mut();
        let parts: Vec<String> = m.iter()
            .map(|(k, (sum, cnt))| format!("{k} {:.2}ms", if *cnt > 0 { sum / *cnt as f64 } else { 0.0 }))
            .collect();
        log::debug!("perf: {}", parts.join("  "));
        m.clear();
    });
}

impl DeckApp {
    fn new(
        path:         PathBuf,
        browse_root:  Option<PathBuf>,
        waveform:     WaveformCache,
        mut audio:    AudioHandle,
        beat_grid:    Option<BeatGrid>,
        fader_speed:  Arc<AtomicU32>,
        beat2_bpm:    Arc<AtomicU32>,
        _beat2_anchor: Arc<AtomicU64>,
        beat2_player: Arc<AtomicU32>,
        beat2_bib:    Arc<AtomicU32>,
        link:         Arc<prodj::LinkState>,
        link_grid:    Arc<arc_swap::ArcSwap<Option<BeatGrid>>>,
        link_send:    Arc<AtomicBool>,
        event_rx:     mpsc::Receiver<Event>,
        indicators:   Arc<surface::Indicators>,
        settings:     settings::Settings,
    ) -> Self {
        let mut browser = Browser::new(browse_root.as_deref().unwrap_or(&path), std::sync::Arc::clone(&link));
        browser.load_positions();
        let loaded = path.is_file().then(|| Load::Local { path: std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone()), analyze: None });
        let mut browser = browser;
        if let Some(l) = &loaded { browser.note_played(l); }
        let tag_list = taglist::TagList::open();
        {
            #[cfg(test)]
            let _gain = audio::GAIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            audio::set_output_gain_db(settings.output_gain_db);
        }
        let full_deck = settings.full_deck;
        let cue_point = std::env::var("OPENDECK_CUE").ok().and_then(|v| v.parse::<f64>().ok())
            .map(|secs| (secs * audio.sample_rate as f64 * audio.channels as f64) as u64).unwrap_or(0);
        // AUTO CUE (on by default, as the unit): with no explicit cue, the
        // startup track cues at its first audible sound rather than 0:00 — the
        // same rule finish_load applies to tracks loaded from the browser.
        let cue_point = if cue_point == 0 {
            first_sound(audio.samples.load().as_slice(), audio.channels as usize, settings.auto_cue_level_db)
        } else { cue_point };
        // Dev: OPENDECK_MEMORY_CUES=1.5,4.0 seeds memory points (seconds) on the
        // startup track — exercises MEMORY/CALL/DELETE and the overview markers
        // headlessly, where no rekordbox ANLZ supplies them.
        let sr_ch = audio.sample_rate as f64 * audio.channels as f64;
        let mut memory_cues: Vec<u64> = std::env::var("OPENDECK_MEMORY_CUES").ok()
            .map(|v| v.split(',').filter_map(|s| s.trim().parse::<f64>().ok())
                     .map(|secs| ((secs * sr_ch) as u64 / audio.channels as u64) * audio.channels as u64)
                     .collect())
            .unwrap_or_default();
        memory_cues.sort_unstable();
        // Dev: OPENDECK_HOT_CUES=1.5,,4.0 seeds hot cues A.. (seconds; blank =
        // empty slot) on the startup track, for exercising the PERFORM pads.
        let mut hot_cues: [Option<u64>; 8] = [None; 8];
        if let Ok(v) = std::env::var("OPENDECK_HOT_CUES") {
            for (i, s) in v.split(',').take(8).enumerate() {
                if let Ok(secs) = s.trim().parse::<f64>() {
                    hot_cues[i] = Some(((secs * sr_ch) as u64 / audio.channels as u64) * audio.channels as u64);
                }
            }
        }
        let track_tags = audio.tags.clone();
        // A grid corrected by hand on an earlier run wins over the analysis.
        let grids = grids::GridStore::open();
        let grid_orig = beat_grid.clone();
        let beat_grid = match grids.get(&path.to_string_lossy()) {
            Some(g) => { log::info!("grid: hand-adjusted (grids.json)"); Some(g.clone()) }
            None => beat_grid,
        };
        link_grid.store(Arc::new(beat_grid.clone()));
        let cdj = cdj_enabled();
        let groove = groove::Groove::new(audio.groove.take().expect("every AudioHandle carries a GROOVE engine"), cdj, Some(Arc::clone(&link)));
        // Without the CDJ player the tab bar is the app's only navigation.
        let groove_tabs = !cdj || (!cdjface::bare_screen() && std::env::var("OPENDECK_GROOVE").as_deref() != Ok("0"));
        Self {
            groove,
            groove_tabs,
            cdj,
            path,
            waveform,
            audio,
            beat_grid,
            grid_orig,
            grids,
            screen_mode: match std::env::var("OPENDECK_SCREEN").as_deref() {
                Ok("browse")  => ScreenMode::Browse,
                Ok("info")    => ScreenMode::Info,
                Ok("perform") => ScreenMode::Perform,
                Ok("taglist") => ScreenMode::TagList,
                Ok("menu")    => ScreenMode::Menu,
                Ok("source")  => ScreenMode::Source,
                Ok("history") => ScreenMode::History,
                _             => ScreenMode::Playback,
            },
            browser,
            tag_list,
            settings,
            menu_cursor:       0,
            about:             false,
            source_cursor:     0,
            loaded,
            // Dev: OPENDECK_HISTORY=a.mp3:b.mp3 seeds LOAD PREVIOUS TRACK.
            history:           std::env::var("OPENDECK_HISTORY").ok().map(|v| std::env::split_paths(&v)
                .map(|p| Load::Local { path: std::fs::canonicalize(&p).unwrap_or(p), analyze: None }).collect())
                .unwrap_or_default(),
            history_cursor:    None,
            cue_set:           false,
            script:            devscript::Script::from_env().map(|s| (s, Instant::now())),
            fader_speed,
            beat2_bpm,
            beat2_player,
            beat2_bib,
            link,
            link_grid,
            link_send,
            prev_beat2_bpm:    0.0,
            beat2_phase:       prodj::PeerPhase::new(),
            prev_pos:          0,
            smoothed_pos:      0.0,
            resync_frames:     0,
            refresh_interval:  FRAME_INTERVAL,
            frame_count:       0,
            remain_mode:       false,   // the reference unit was in TIME mode
            key_lock:          true,
            jog_hold_resume:   false,
            auto_cue:          true,
            slip:              false,
            zoom_level:        ZOOM_DEFAULT,
            zoom_grid_mode:    std::env::var("OPENDECK_GRID_ADJUST").map(|v| v == "1").unwrap_or(false),   // dev: start in GRID ADJUST
            // Dev: OPENDECK_PHASE_VIEW=ticks starts in the alignment view (for captures).
            phase_ticks_view:  std::env::var("OPENDECK_PHASE_VIEW").map(|v| v == "ticks").unwrap_or(false),
            // The full deck (jog, keys, fader around the screen): the DECK
            // VIEW setting, on by default on the Mac and Windows, where
            // nothing else gives the controls; screen-only elsewhere (the Pi
            // appliance's panel).  OPENDECK_FACEPLATE=1/0 (--faceplate /
            // --screen-only) overrides it for one run; F flips it.
            faceplate:         std::env::var("OPENDECK_FACEPLATE").map(|v| v == "1").unwrap_or(full_deck),
            portrait:          std::env::var("OPENDECK_PORTRAIT").map(|v| v == "1").unwrap_or(false),
            phone:             std::env::var("OPENDECK_PHONE").map(|v| v == "1").unwrap_or(false),
            phone_controls:    std::env::var("OPENDECK_PHONE_PAGE").map(|v| v == "controls").unwrap_or(false),
            swipe_acc:         0.0,
            swipe_done:        false,
            events:            Vec::new(),
            event_rx,
            indicators,
            fetch_rx: None,
            link_ports: LinkPorts::default(),
            stems_rx: None,
            stems_await_model: false,
            stems_no_memory: false,
            stems_split_tried: false,
            stems_model_held: false,
            stems_model_idle: None,
            mem_warnings_seen: memory_warnings(),
            ip_cache: (None, String::new()),
            stems_job: None,
            stem_wave_key: None,
            loading: None,
            load_gen: Arc::new(AtomicU64::new(0)),
            play_on_load: false,
            jog_offset:        0.0,
            jog_until:         None,
            wave_hold_resume:  false,
            transport:         Transport::new(cue_point),
            memory_cues,
            track_tags,
            hot_cues,
            cue_looks:         CueLooks::default(),
            phrases:           Vec::new(),
            phrases_src:       None,
            perform_mode:      PerformMode::HotCue,
            perform_bank:      0,
            perform_delete:    false,
            loop_beats:        0.0,
            loop_in_set:       false,
            slip_anchor:       None,
            slip_hold:         None,
            exit_after_capture: false,
            script_held: Vec::new(),
            panel_held: Vec::new(),
            panel_touch: Vec::new(),
            panel_touch_down: false,
            notice: None,
            load_cue: cue_point,
            script_lamps: None,
            script_shot: None,
            multi:       false,
            closed:      false,
            guards:      Vec::new(),
            host:        None,
            renderer:    None,
            egui_ctx:    egui::Context::default(),
            chrome:         chrome::ChromeCache::default(),
            last_render: Instant::now(),
            last_frame_total: Duration::ZERO,
            frame_spikes: 0,
            fps_window: Instant::now(),
            // iOS defaults to the hybrid pacer.  The plain path relies entirely
            // on the platform calling us back after request_redraw; where that
            // callback doesn't arrive the UI simply stops until the next touch,
            // with no fallback.  The safety-net timer costs nothing when the
            // callback is on time and turns a freeze into a self-driven frame.
            hybrid_pace: std::env::var("OPENDECK_PACE")
                .map(|v| v == "hybrid")
                .unwrap_or(cfg!(any(target_os = "ios", target_os = "android"))),
            prev_underruns: 0,
            prev_drops:     0,
            occluded:       false,
            idle_fps: match std::env::var("OPENDECK_IDLE_FPS").ok().and_then(|v| v.parse::<f32>().ok()) {
                Some(f) if f > 0.0 => Some(f),
                Some(_)            => None,
                None               => cfg!(any(target_os = "ios", target_os = "android")).then_some(10.0),
            },
            full_rate:      true,
            last_input:     Instant::now(),
            keep_awake:     true,
            remote:         remotewave::Remote::default(),
        }
    }

    /// The only place input changes deck state.  Every source — keyboard,
    /// touch, later MIDI and scripts — ends up here.
    fn apply(&mut self, ev: Event) {
        log::debug!("event: {ev:?}");
        match ev {
            Event::Load { path, play } => match self.load_track(&path, None) {
                Ok(()) => self.play_on_load = play,
                Err(e) => log::warn!("load {}: {e:#}", path.display()),
            },
            Event::Deck(ControlEvent::Play)  => { self.lock_in_play(); log::info!("playing"); }
            Event::Deck(ControlEvent::Pause) => { self.audio.playing.store(false, Ordering::Relaxed); log::info!("paused"); }
            Event::Deck(ControlEvent::PlayPause) => {
                // The rules decide (including the XDJ latch during a CUE preview);
                // this just carries out the result.
                let playing  = self.audio.playing.load(Ordering::Relaxed);
                let latching = self.transport.preview;
                let outcome  = self.transport.play_pause(playing);
                self.apply_transport(outcome);
                log::info!("{}", if latching { "play locked in from cue preview" } else if playing { "paused" } else { "playing" });
            }
            Event::Deck(ControlEvent::TempoNudge { delta }) => {
                // `delta` is tempo: +0.01 = 1 % faster.  The fader runs the
                // other way (down = faster, 9897300), so the step is
                // subtracted from its position.
                let range = self.settings.tempo_range;
                let step = delta / (2.0 * range);
                let f = input::speed_to_fader(f32::from_bits(self.fader_speed.load(Ordering::Relaxed)), range);
                self.apply(Event::Deck(ControlEvent::TempoFader { position: f - step }));
            }
            Event::Deck(ControlEvent::JogModeToggle) => {
                self.settings.jog_vinyl = !self.settings.jog_vinyl;
                self.settings.save();
                log::info!("jog mode {}", if self.settings.jog_vinyl { "VINYL" } else { "CDJ" });
            }
            Event::Deck(ControlEvent::JogTouch { touched }) => {
                // VINYL mode while playing: the platter counts as pressed for the
                // whole drag (no push sensor on glass), so hold the transport
                // while the finger is down and let go when it lifts — the
                // playhead follows the drag in between (JogDelta below).  There
                // is no scrub audio yet, so this is a silent scratch.
                let vinyl = self.settings.jog_vinyl;
                if touched && vinyl && self.audio.playing.load(Ordering::Relaxed) {
                    self.slip_hold_begin(self.smoothed_pos, None);   // SLIP: the track runs on under the scratch
                    self.audio.playing.store(false, Ordering::Relaxed);
                    self.jog_hold_resume = true;
                    log::debug!("jog touch: holding transport (VINYL)");
                } else if !touched && self.jog_hold_resume {
                    self.jog_hold_resume = false;
                    self.slip_hold_end(None);
                    self.lock_in_play();
                    log::debug!("jog release: transport resumes");
                }
            }
            Event::Deck(ControlEvent::JogDelta { delta, .. }) => {
                // JOG MODE decides what a drag does while PLAYING: CDJ → nudge,
                // VINYL → direct manipulation (the playhead follows the wheel).
                // Paused, the wheel scrubs in either mode.
                if self.audio.playing.load(Ordering::Relaxed) && !self.settings.jog_vinyl {
                    // PLAYING (CDJ) → nudge: a temporary speed offset that snaps
                    // back when the wheel goes idle.  Overrides SYNC's phase nudge
                    // while active, as a CDJ does when you touch the jog synced.
                    const NUDGE_PER_TICK: f32 = 0.002;
                    self.jog_offset = (self.jog_offset + delta as f32 * NUDGE_PER_TICK).clamp(-0.5, 0.5);
                    self.jog_until  = Some(Instant::now() + Duration::from_millis(150));
                    // Synced: tell SYNC to leave the phase where the nudge puts it.
                    if self.link.sync.load(Ordering::Relaxed) {
                        let ms = self.link.epoch.elapsed().as_millis() as u64 + 150;
                        self.link.jog_nudge_ms.store(ms, Ordering::Relaxed);
                    }
                    let f = f32::from_bits(self.fader_speed.load(Ordering::Relaxed));
                    let spd = (f + self.jog_offset).clamp(0.25, 4.0);
                    self.audio.speed.store(spd.to_bits(), Ordering::Relaxed);
                    log::debug!("jog nudge {delta:+} → {spd:.3}×");
                } else {
                    // PAUSED, or VINYL while playing (the platter holds the
                    // transport) → the wheel scrubs the playhead through the
                    // track, and you hear the audio under it, its pitch
                    // following the wheel; a playing deck carries on from
                    // wherever the wheel leaves it.
                    let sr_ch = self.audio.sample_rate as f64 * self.audio.channels as f64;
                    let step  = (sr_ch * crate::input::JOG_SECS_PER_TICK) as i64;
                    let cur   = self.audio.position.load(Ordering::Relaxed) as i64;
                    let new   = (cur + delta as i64 * step).clamp(0, self.audio.len() as i64) as u64;
                    if self.audio.playing.load(Ordering::Relaxed) {
                        self.seek_to(new);
                    } else {
                        self.scrub_to(cur as u64, new);
                    }
                    self.transport.searched();
                    log::debug!("jog vinyl {delta:+} → {:.2}s", new as f64 / sr_ch);
                }
            }
            Event::Deck(ControlEvent::WaveTouch { touched }) => {
                // Grabbing the enlarged waveform: always direct manipulation
                // (there is no nudge reading of "drag the waveform"), so the
                // transport is held while the finger is down regardless of
                // JOG MODE, and resumes when it lifts.  Same plumbing as the
                // VINYL platter touch, its own flag.
                if touched && self.audio.playing.load(Ordering::Relaxed) {
                    self.audio.set_playing(false);
                    self.wave_hold_resume = true;
                    log::debug!("wave grab: holding transport");
                } else if !touched && self.wave_hold_resume {
                    self.wave_hold_resume = false;
                    self.lock_in_play();
                    log::debug!("wave release: transport resumes");
                }
            }
            Event::Deck(ControlEvent::WaveDrag { samples }) => {
                // The finger moved the waveform by `samples`; the playhead
                // stays under the centre line, so the track moves the other
                // way.  Frame-aligned, like every seek.
                let ch  = self.audio.channels as i64;
                let cur = self.audio.position.load(Ordering::Relaxed) as i64;
                let new = ((cur - samples) / ch * ch).clamp(0, self.audio.len() as i64) as u64;
                self.seek_to(new);
                self.transport.searched();
            }
            Event::Deck(ControlEvent::Cue { pressed }) => {
                // Momentary CDJ CUE.  PRESS: playing → return to the cue and pause;
                // paused → set the cue here and preview (play) while held.
                // RELEASE (while previewing) → jump back to the cue and pause.
                // The rules are in `crates/transport`, verified against
                // `specs/xdj-1000mk2/`; what's left here is the audio plumbing.
                //
                // The cue is captured at the *displayed* playhead, not the raw
                // decoder cursor: `position` sits ~in_flight (≈93 ms) ahead of what
                // is heard and drawn (`smoothed_pos ≈ position − in_flight`), so the
                // raw cursor stored the cue past the transient under the playhead
                // and playing from it skipped the kick.  Frame-aligned so channels
                // stay interleaved.
                let sr_ch = self.audio.sample_rate as f64 * self.audio.channels as f64;
                let audible = self.quantized(self.smoothed_pos);
                let playing = self.audio.playing.load(Ordering::Relaxed);
                let was_preview = self.transport.preview;
                let outcome = self.transport.cue(pressed, playing, audible);
                let cue_s = self.transport.cue_point as f64 / sr_ch;
                if let Some(at) = outcome.cue_point {
                    log::info!("cue: set + preview at {:.2}s", at as f64 / sr_ch);
                } else if pressed && playing {
                    log::info!("cue: return to {cue_s:.2}s");
                } else if pressed {
                    log::debug!("cue: preview from {cue_s:.2}s");
                } else if was_preview {
                    log::debug!("cue: release → back to cue");
                }
                self.apply_transport(outcome);
            }
            // ── Memory points (MEMORY / CALL ◀▶ / DELETE) ──────────────────────
            // Matching uses a small tolerance so a point set from a paused cue
            // and one read from an ANLZ (ms-quantised) still count as the same.
            Event::Deck(ControlEvent::MemoryCueSet) => {
                let ch  = self.audio.channels as u64;
                let tol = ch * 64;
                let c   = self.transport.cue_point;
                if self.audio.len() == 0 {
                    log::info!("memory: no track");
                } else if memory_at(&self.memory_cues, c, tol).is_some() {
                    log::info!("memory: point already set here");
                } else if self.memory_cues.len() >= 10 {
                    log::info!("memory: full (10 points)");
                } else {
                    self.memory_cues.push(c);
                    self.memory_cues.sort_unstable();
                    let sr_ch = self.audio.sample_rate as f64 * ch as f64;
                    log::info!("memory: set at {:.2}s ({} points)", c as f64 / sr_ch, self.memory_cues.len());
                    self.serve_deck_cues();
                }
            }
            Event::Deck(ControlEvent::MemoryCueCall { next }) => {
                // Jump to the previous / next memory point from the playhead and
                // cue there (paused), as CALL does on the unit.
                let ch  = self.audio.channels as u64;
                let tol = ch * 64;
                let pos = self.smoothed_pos.max(0.0) as u64;
                let target = if next { memory_next(&self.memory_cues, pos, tol) }
                             else    { memory_prev(&self.memory_cues, pos, tol) };
                match target {
                    Some(m) => {
                        self.audio.playing.store(false, Ordering::Relaxed);
                        self.transport.preview = false;
                        self.transport.arrived_at_cue(m);
                        self.cue_set = true;
                        self.seek_to(m);
                        // A memory loop: it becomes the loop RELOOP enters.
                        if let Some(&(a, b)) = self.cue_looks.memory_loops.iter().find(|(a, _)| *a == m) {
                            self.exit_loop();
                            self.audio.loop_start.store(a, Ordering::Relaxed);
                            self.audio.loop_end.store(b, Ordering::Relaxed);
                            self.loop_beats = 0.0;
                        }
                        let sr_ch = self.audio.sample_rate as f64 * ch as f64;
                        log::info!("call {}: cued at {:.2}s", if next { "▶" } else { "◀" }, m as f64 / sr_ch);
                    }
                    None => log::info!("call {}: no memory point that way", if next { "▶" } else { "◀" }),
                }
            }
            Event::Deck(ControlEvent::MemoryCueDelete) => {
                let ch  = self.audio.channels as u64;
                let tol = ch * 64;
                let c   = self.transport.cue_point;
                match memory_at(&self.memory_cues, c, tol) {
                    Some(i) => {
                        self.memory_cues.remove(i);
                        log::info!("memory: deleted point at cue ({} left)", self.memory_cues.len());
                        self.serve_deck_cues();
                    }
                    None => log::info!("memory: no point at the cue to delete"),
                }
            }
            // ── Hot cues A–H (PERFORM pads) ─────────────────────────────────────
            Event::Deck(ControlEvent::HotCueSet { slot }) => {
                let s = slot as usize;
                if s < 8 && self.audio.len() > 0 {
                    let ch  = self.audio.channels as u64;
                    let pos = self.quantized(self.smoothed_pos);
                    self.hot_cues[s] = Some(pos);
                    self.cue_looks.hot[s] = CueLook::default();
                    self.cue_looks.hot_loop_end[s] = None;
                    let sr_ch = self.audio.sample_rate as f64 * ch as f64;
                    log::info!("hot cue {}: set at {:.2}s", (b'A' + slot) as char, pos as f64 / sr_ch);
                    self.serve_deck_cues();
                }
            }
            Event::Deck(ControlEvent::HotCueRelease { slot }) => self.slip_hold_end(Some(slot)),
            Event::Deck(ControlEvent::HotCueTrigger { slot, held }) => {
                // A hot cue is jump + play (latching), unlike momentary CUE.
                if let Some(pos) = self.hot_cues.get(slot as usize).copied().flatten() {
                    // SLIP: while the pad is held the track runs on from here;
                    // letting go returns to where it would be.
                    let (from, playing) = (self.smoothed_pos, self.audio.playing.load(Ordering::Relaxed));
                    self.seek_to(pos);
                    // A hot loop (rekordbox's): the pad starts the loop.
                    let loop_end = self.cue_looks.hot_loop_end.get(slot as usize).copied().flatten().filter(|&e| e > pos);
                    if let Some(end) = loop_end { self.set_loop(pos, end, 0.0); }
                    if held && playing { self.slip_hold_begin(from, Some(slot)); }
                    self.lock_in_play();
                    log::info!("hot cue {}: play{}", (b'A' + slot) as char, if loop_end.is_some() { " (loop)" } else { "" });
                } else {
                    log::info!("hot cue {}: empty", (b'A' + slot) as char);
                }
            }
            Event::Deck(ControlEvent::HotCueDelete { slot }) => {
                if let Some(c) = self.hot_cues.get_mut(slot as usize) {
                    *c = None;
                    self.cue_looks.hot[slot as usize] = CueLook::default();
                    self.cue_looks.hot_loop_end[slot as usize] = None;
                    log::info!("hot cue {}: deleted", (b'A' + slot) as char);
                    self.serve_deck_cues();
                }
                self.perform_delete = false;
            }
            // ── Beat jump (PERFORM pads in BEAT JUMP mode) ───────────────────────
            Event::Deck(ControlEvent::BeatJump { beats }) => {
                match &self.beat_grid {
                    Some(g) if g.bpm > 0.0 => {
                        let ch  = self.audio.channels as f64;
                        let per_beat = self.audio.sample_rate as f64 * 60.0 / g.bpm * ch;
                        let cur = self.smoothed_pos.max(0.0);
                        let new = (cur + beats as f64 * per_beat).clamp(0.0, self.audio.len() as f64);
                        let new = ((new as u64) / ch as u64) * ch as u64;
                        self.seek_to(new);   // playing state is untouched: jump in place
                        log::info!("beat jump {beats:+}: → {:.2}s", new as f64 / (self.audio.sample_rate as f64 * ch));
                    }
                    _ => log::info!("beat jump: no beat grid"),
                }
            }
            Event::Deck(ControlEvent::NeedleSearch { position }) => {
                let total = self.audio.len() as f64;
                // Land on a frame boundary so channels stay interleaved.
                let ch = self.audio.channels as u64;
                let target = ((position.clamp(0.0, 1.0) as f64 * total) as u64 / ch) * ch;
                self.seek_to(target);
                self.transport.searched();   // no longer sitting on the cue
            }
            Event::Deck(ControlEvent::TempoFader { position }) => {
                let s = input::fader_to_speed(position, self.settings.tempo_range);
                self.fader_speed.store(s.to_bits(), Ordering::Relaxed);
                self.audio.speed_store(s);
                // debug: host automation moves the fader every few ms.
                log::debug!("tempo {:+.2}%", (s - 1.0) * 100.0);
            }
            Event::Deck(ControlEvent::KeyShift { semitones }) => {
                // KEY SHIFT: the key moves, the tempo does not (CDJ-3000:
                // ±1 semitone per tap, RESET).  A new track starts unshifted.
                let s = semitones.clamp(-KEY_SHIFT_MAX, KEY_SHIFT_MAX);
                self.audio.key_shift.store(s as i32, Ordering::Relaxed);
                log::info!("key shift {s:+}");
            }
            Event::Deck(ControlEvent::KeyLockToggle) => {
                // Master Tempo: on = key lock (time-stretch, pitch held); off =
                // varispeed (pitch tracks speed). The processor reads this flag.
                self.key_lock = !self.key_lock;
                self.audio.key_lock.store(self.key_lock, Ordering::Relaxed);
                log::info!("master tempo {}", if self.key_lock { "ON (key lock)" } else { "OFF (varispeed)" });
            }
            Event::Deck(ControlEvent::SlipToggle) => {
                self.slip = !self.slip;
                if self.slip {
                    // Engaged mid-loop: start shadowing from here.
                    if self.audio.loop_active.load(Ordering::Relaxed) { self.slip_begin(); }
                } else {
                    self.slip_anchor = None;   // disengaged: no jump, just stop shadowing
                    self.slip_hold = None;
                }
                log::info!("slip {}", if self.slip { "on" } else { "off" });
            }
            Event::Deck(ControlEvent::SyncToggle) => {
                let on = !self.link.sync.load(Ordering::Relaxed);
                // The CDJ-3000 will not sync with nobody to follow: it says so
                // and stays off.
                if on && self.settings.skin == settings::Skin::Cdj3000 && self.link.peers.lock().map(|p| p.is_empty()).unwrap_or(true) {
                    self.notify("No LINKED Players found.\nPlease check player connections.");
                    log::info!("sync: no players to follow");
                    return;
                }
                self.link.sync.store(on, Ordering::Relaxed);
                if !on {
                    // Leaving SYNC: keep the tempo we ended on, drop any nudge.
                    let f = self.fader_speed.load(Ordering::Relaxed);
                    self.audio.speed.store(f, Ordering::Relaxed);
                }
                log::info!("sync {}", if on { "on" } else { "off" });
            }
            Event::Deck(ControlEvent::MasterRequest) => {
                // As SYNC: the CDJ-3000 will not take master alone.
                if self.settings.skin == settings::Skin::Cdj3000 && !self.link.master.load(Ordering::Relaxed)
                    && self.link.peers.lock().map(|p| p.is_empty()).unwrap_or(true) {
                    self.notify("No LINKED Players found.\nPlease check player connections.");
                    log::info!("master: no players linked");
                    return;
                }
                if self.link.master.load(Ordering::Relaxed) {
                    // MASTER again hands the role to a playing player, as
                    // the unit does (it stays master when no one plays).
                    self.link.hand_off_master("MASTER pressed while master");
                } else {
                    // Enable Link sending: you can't lead without broadcasting
                    // beats/status. Off by default (pure follower) until MASTER.
                    if !self.link_send.swap(true, Ordering::Relaxed) {
                        log::info!("ProDJ Link send enabled (needed to take master)");
                    }
                    self.link.want_master.store(true, Ordering::Relaxed);
                    log::info!("requesting master");
                }
            }
            Event::Deck(ControlEvent::BrowseEncoderDelta { delta }) => {
                match self.screen_mode {
                    ScreenMode::Browse  => self.browser.move_selection(delta),
                    ScreenMode::TagList => self.tag_list.move_selection(delta),
                    ScreenMode::History => self.history_cursor = nav::step_history_cursor(self.history_cursor, delta, self.history.len()),
                    ScreenMode::Source  => self.source_cursor = nav::step_cursor(self.source_cursor, delta, self.browser.sources().len()),
                    ScreenMode::Menu    => {
                        let last = settings::MENU.len() as i32 - 1;
                        self.menu_cursor = (self.menu_cursor as i32 + delta).clamp(0, last) as usize;
                    }
                    // Outside a list the selector nudges zoom — or, in GRID
                    // ADJUST, slides the grid 1/64 beat per detent.
                    _ if self.zoom_grid_mode => {
                        if let Some(g) = self.beat_grid.as_mut() {
                            let per = grids::period_frames(g, self.audio.sample_rate);
                            grids::shift(g, (delta as f64 * per / 64.0).round() as i64, per);
                            self.grid_changed();
                        }
                    }
                    _ => self.apply(Event::Ui(UiEvent::ZoomStep(delta.signum()))),
                }
            }
            Event::Deck(ControlEvent::Load) => {
                match self.screen_mode {
                    ScreenMode::Browse => match self.browser.enter() {
                        Enter::Folder  => {}                       // descended; stay in browser
                        Enter::Nothing => {}
                        Enter::Track(load) => match self.load_selected(load) {
                            Ok(())  => self.screen_mode = ScreenMode::Playback,
                            Err(e)  => log::warn!("load failed: {e:#}"),
                        },
                    },
                    ScreenMode::TagList => {
                        if let Some(e) = self.tag_list.selected_entry().cloned() {
                            match self.load_selected(e.load) {
                                Ok(())  => self.screen_mode = ScreenMode::Playback,
                                Err(e)  => log::warn!("load failed: {e:#}"),
                            }
                        }
                    }
                    // LOAD PREVIOUS TRACK: reload the highlighted track.
                    ScreenMode::History => {
                        if let Some(l) = self.history_cursor.and_then(|i| self.history.get(i)).cloned() {
                            match self.load_selected(l) {
                                Ok(())  => self.screen_mode = ScreenMode::Playback,
                                Err(e)  => log::warn!("load failed: {e:#}"),
                            }
                        }
                    }
                    // SOURCE: open the highlighted source in BROWSE.
                    ScreenMode::Source => {
                        self.browser.open_source(self.source_cursor);
                        self.screen_mode = ScreenMode::Browse;
                    }
                    // In MENU the selector's press steps the highlighted setting.
                    ScreenMode::Menu => self.cycle_setting(settings::MENU[self.menu_cursor].0),
                    // On a CDJ-3000 the press does nothing on the playback
                    // screen (BROWSE is its own key).
                    ScreenMode::Playback if self.settings.skin == settings::Skin::Cdj3000 => {}
                    _ => {
                        self.screen_mode = ScreenMode::Browse;
                        self.browser.refresh();
                    }
                }
            }
            Event::Deck(ControlEvent::Back) => {
                match self.screen_mode {
                    // The CDJ-3000 stays in SEARCH on BACK (its SEARCH key leaves).
                    ScreenMode::Browse if self.settings.skin == settings::Skin::Cdj3000 && self.browser.in_search() => {}
                    ScreenMode::Browse  => self.browser.back(),
                    ScreenMode::Menu if self.about => self.about = false,
                    ScreenMode::TagList | ScreenMode::Menu | ScreenMode::Source | ScreenMode::History => self.screen_mode = ScreenMode::Playback,
                    _ => {}
                }
            }
            Event::Ui(UiEvent::CycleSetting(setting)) => self.cycle_setting(setting),
            Event::Ui(UiEvent::TrackSearch { next }) => self.track_search(next),
            Event::Ui(UiEvent::MenuTap(i)) => {
                if i < settings::MENU.len() {
                    self.menu_cursor = i;
                    self.cycle_setting(settings::MENU[i].0);
                }
            }
            Event::Ui(UiEvent::TagTrack) => {
                // TAG TRACK / REMOVE: in BROWSE toggle the highlighted track's
                // tag; on the TAG LIST screen drop the highlighted track.
                match self.screen_mode {
                    ScreenMode::Browse => {
                        if let Some(e) = self.browser.selected_entry() {
                            if let Some(load) = e.load() {
                                let entry = taglist::TagEntry { name: e.name.clone(), artist: e.artist.clone(), load: load.clone() };
                                let tagged = self.tag_list.toggle(entry);
                                log::info!("tag list: {} {}", if tagged { "tagged" } else { "removed" }, e.name);
                            } else {
                                log::info!("tag list: {:?} is not a track, nothing to tag", e.name);
                            }
                        } else {
                            log::info!("tag list: nothing highlighted to tag");
                        }
                    }
                    ScreenMode::TagList => {
                        if let Some(e) = self.tag_list.remove_selected() {
                            log::info!("tag list: removed {}", e.name);
                        }
                    }
                    // Anywhere else (the playback screen, as on the unit):
                    // tag, or untag, the track on the deck.
                    ScreenMode::Playback | ScreenMode::Info | ScreenMode::Perform => match self.loaded.clone() {
                        Some(load) => {
                            let name = self.track_tags.title.clone()
                                .unwrap_or_else(|| self.path.file_stem().and_then(|n| n.to_str()).unwrap_or("").to_string());
                            let entry = taglist::TagEntry { name: name.clone(), artist: self.track_tags.artist.clone(), load };
                            let tagged = self.tag_list.toggle(entry);
                            log::info!("tag list: {} {} (loaded track)", if tagged { "tagged" } else { "removed" }, name);
                        }
                        None => log::info!("tag list: no loaded track to tag"),
                    },
                    _ => {}
                }
            }
            // ── Loops ───────────────────────────────────────────────────────────
            Event::Deck(ControlEvent::BeatLoop { beats, .. }) => {
                let Some(per_beat) = self.samples_per_beat() else {
                    log::info!("beat loop: no beat grid"); return;
                };
                let active = self.audio.loop_active.load(Ordering::Relaxed);
                if active && (self.loop_beats - beats).abs() < 1e-3 {
                    self.exit_loop_slip();                  // same pad again = exit
                } else {
                    // A new length re-uses the running loop's start; a fresh
                    // loop starts at the beat the playhead is in.
                    let start = if active { self.audio.loop_start.load(Ordering::Relaxed) }
                                else { self.beat_floor(self.smoothed_pos) };
                    let ch  = self.audio.channels as u64;
                    let len = (((beats as f64 * per_beat) as u64) / ch) * ch;
                    self.set_loop(start, start + len, beats);
                }
            }
            Event::Deck(ControlEvent::LoopIn) => {
                // IN/CUE: start a manual loop here (OUT closes it; any running
                // loop ends), and set the cue point here too, as the unit's
                // IN/CUE does, so CUE afterwards returns to the loop's start.
                let ch = self.audio.channels as u64;
                let pos = self.quantized(self.smoothed_pos);
                self.exit_loop();
                self.audio.loop_start.store(pos, Ordering::Relaxed);
                self.audio.loop_end.store(pos, Ordering::Relaxed);
                self.loop_beats = 0.0;
                self.loop_in_set = true;
                if self.audio.playing.load(Ordering::Relaxed) {
                    self.transport.cue_point = pos;
                    self.transport.cued = false;
                } else {
                    self.transport.arrived_at_cue(pos);
                }
                self.cue_set = true;
                log::info!("loop in: {:.2}s", pos as f64 / (self.audio.sample_rate as f64 * ch as f64));
            }
            Event::Deck(ControlEvent::LoopOut) => {
                let pos = self.quantized(self.smoothed_pos);
                let start = self.audio.loop_start.load(Ordering::Relaxed);
                // Only after an IN (or on a running loop, to move its end):
                // OUT on its own used to loop from 0:00.
                if !self.loop_in_set && !self.audio.loop_active.load(Ordering::Relaxed) {
                    log::info!("loop out: no IN point — ignored");
                } else if pos > start { self.set_loop(start, pos, 0.0); self.loop_in_set = false; }
                else { log::info!("loop out: before the in point — ignored"); }
            }
            Event::Deck(ControlEvent::LoopToggle) | Event::Deck(ControlEvent::Reloop) => {
                // RELOOP/EXIT: leave a running loop, or jump back into the last
                // one and run it again.
                if self.audio.loop_active.load(Ordering::Relaxed) {
                    self.exit_loop_slip();
                } else {
                    let (s, e) = (self.audio.loop_start.load(Ordering::Relaxed), self.audio.loop_end.load(Ordering::Relaxed));
                    if e > s {
                        let beats = self.loop_beats;
                        // With SLIP the shadow starts where we ARE, not at the
                        // loop start we're jumping back to.
                        let anchor = self.slip.then(|| (self.smoothed_pos.max(0.0), self.audio.source_consumed.load(Ordering::Relaxed)));
                        self.seek_to(s);
                        self.set_loop(s, e, beats);
                        if anchor.is_some() { self.slip_anchor = anchor; }
                        log::info!("reloop");
                    } else {
                        log::info!("reloop: no loop stored");
                    }
                }
            }
            Event::Deck(other) => log::info!("unhandled deck event {other:?}"),

            Event::Ui(UiEvent::TimeMode) => {
                self.remain_mode = !self.remain_mode;
                log::info!("time display → {}", if self.remain_mode { "REMAIN" } else { "TIME" });
            }
            Event::Ui(UiEvent::AutoCue) => {
                self.auto_cue = !self.auto_cue;
                log::info!("auto cue {}", if self.auto_cue { "on" } else { "off" });
                // Turning it on applies to the loaded track too when it's cued at
                // 0:00 and paused: re-cue to the first sound so the change shows
                // immediately (turning it off leaves an existing cue alone, as
                // the unit does — AUTO CUE otherwise governs future loads).
                if self.auto_cue && self.transport.cue_point == 0 && !self.audio.playing.load(Ordering::Relaxed) {
                    let ch = self.audio.channels as usize;
                    let lvl = self.settings.auto_cue_level_db;
                    let fs = { let s = self.audio.samples.load(); first_sound(s.as_slice(), ch, lvl) };
                    if fs > 0 { self.seek_to(fs); self.transport.arrived_at_cue(fs); }
                }
            }
            // WAVEFORM COLOR, saved: BLUE → RGB → 3BAND.
            Event::Ui(UiEvent::CycleColor) => self.cycle_setting(settings::Setting::WaveColor),
            Event::Ui(UiEvent::ZoomStep(d)) => {
                let n = ZOOM_LEVELS.len() as i32;
                // Positive = zoom in = fewer columns visible.
                self.zoom_level = (self.zoom_level as i32 - d).clamp(0, n - 1) as usize;
                let cols = self.cols_visible();
                if let Some(r) = &mut self.renderer { r.set_cols_visible(cols); }
                log::info!("zoom {cols} cols");
            }
            Event::Ui(UiEvent::ZoomGridMode) => { self.zoom_grid_mode = !self.zoom_grid_mode; }
            Event::Ui(UiEvent::GridAdjust(op)) => {
                use input::GridAdjust::*;
                match op {
                    Reset => {
                        self.beat_grid = self.grid_orig.clone();
                        self.grids.remove(&self.path.to_string_lossy());
                        self.link_grid.store(Arc::new(self.beat_grid.clone()));
                        self.serve_deck_grid();
                        log::info!("grid: reset to analysed");
                    }
                    ShiftSync => {
                        let held = f32::from_bits(self.link.sync_offset.swap(0.0f32.to_bits(), Ordering::Relaxed)) as f64;
                        if let (Some(g), true) = (self.beat_grid.as_mut(), held != 0.0) {
                            // We sit `held` beats past each grid beat when the
                            // master's lands: move the beats there.
                            let per = grids::period_frames(g, self.audio.sample_rate);
                            grids::shift_by_beats(g, held, per);
                            self.grid_changed();
                            log::info!("grid: SHIFT GRID by {held:+.3} beat");
                        }
                    }
                    HalfBeat { forward } => {
                        if let Some(g) = self.beat_grid.as_mut() {
                            let per = grids::period_frames(g, self.audio.sample_rate);
                            let half = (per / 2.0).round() as i64;
                            grids::shift(g, if forward { half } else { -half }, per);
                            self.grid_changed();
                        }
                    }
                    SnapCue | ShiftCue => {
                        let frame = self.transport.cue_point / self.audio.channels as u64;
                        if let Some(g) = self.beat_grid.as_mut() {
                            let per = grids::period_frames(g, self.audio.sample_rate);
                            grids::snap_to(g, frame, per, op == ShiftCue);
                            self.grid_changed();
                        }
                    }
                }
            }
            Event::Ui(UiEvent::PhonePageFlip) => {
                self.phone_controls = !self.phone_controls;
                log::info!("phone: {} page", if self.phone_controls { "CONTROLS" } else { "SCREEN" });
                self.release_held_controls();
            }
            Event::Ui(UiEvent::DeckView) => {
                self.settings.cycle(settings::Setting::DeckView, 1);
                self.apply_deck_view();
            }
            Event::Ui(UiEvent::PhaseMeterView) => { self.phase_ticks_view = !self.phase_ticks_view; log::info!("phase meter → {}", if self.phase_ticks_view { "alignment" } else { "beat display" }); }
            // Source keys: open the browser on that source — LINK lists the
            // linked players, FILE the local root.
            Event::Ui(UiEvent::Source(src))  => {
                match src { Source::Link => self.browser.go_link(), Source::Usb => self.browser.go_root() }
                self.screen_mode = ScreenMode::Browse;
                log::info!("source {src:?}");
            }
            Event::Ui(UiEvent::Search(edit)) => {
                use input::SearchEdit as S;
                match edit {
                    // The CDJ-3000's SEARCH key toggles: pressed in SEARCH it
                    // closes it (back to the list it came from) and goes to
                    // the playback screen.
                    S::Open if self.settings.skin == settings::Skin::Cdj3000
                        && self.screen_mode == ScreenMode::Browse && self.browser.in_search() => {
                        self.browser.back();
                        self.screen_mode = ScreenMode::Playback;
                    }
                    S::Open => {
                        if self.screen_mode != ScreenMode::Browse { self.browser.refresh(); }
                        self.screen_mode = ScreenMode::Browse;
                        self.browser.begin_search();
                    }
                    S::Char(c) => { let mut q = self.browser.search_query().to_string(); q.push(c); self.browser.set_search_query(q); }
                    S::Backspace => { let mut q = self.browser.search_query().to_string(); q.pop(); self.browser.set_search_query(q); }
                    S::Clear => self.browser.set_search_query(String::new()),
                }
            }
            Event::Ui(UiEvent::BrowseDetail) => self.browser.cycle_detail(),
            Event::Ui(UiEvent::BrowseFont) => self.browser.cycle_font(),
            Event::Ui(UiEvent::BrowsePreview) => self.browser.toggle_previews(),
            Event::Ui(UiEvent::BrowseInfo) => if self.screen_mode == ScreenMode::Browse { self.browser.toggle_info() },
            Event::Ui(UiEvent::BrowseRow(i)) => self.browser.pick_row(i),
            Event::Ui(UiEvent::BrowseCategory(i)) => {
                self.browser.open_rb_category(i);
                self.screen_mode = ScreenMode::Browse;
            }
            Event::Ui(UiEvent::PanelKey { key, pressed }) => self.panel_key(key, pressed),
            Event::Ui(UiEvent::PanelTouch { x, y, down }) => self.panel_touch.push((x, y, down)),
            Event::Ui(UiEvent::ShowBrowse(on)) => {
                if let Some(m) = nav::follow_browse_level(self.screen_mode, on) {
                    if m == ScreenMode::Browse { self.browser.refresh(); }
                    self.screen_mode = m;
                    log::info!("screen → {:?}", self.screen_mode);
                }
            }
            Event::Ui(UiEvent::Screen(sc)) => match sc {
                TopScreen::Browse => {
                    self.screen_mode = if self.screen_mode == ScreenMode::Browse {
                        ScreenMode::Playback
                    } else {
                        self.browser.refresh();
                        ScreenMode::Browse
                    };
                    log::info!("screen → {:?}", self.screen_mode);
                }
                TopScreen::Playlist => {
                    // PLAY LIST: the playlists of the source being browsed,
                    // else of the stick the last track came from.
                    if self.browser.open_playlists() {
                        self.screen_mode = ScreenMode::Browse;
                        log::info!("screen → {:?} (playlists)", self.screen_mode);
                    } else {
                        self.notify("NO SOURCE LOADED");
                    }
                }
                TopScreen::Info => {
                    // INFO: the loaded track's details, in the middle band.
                    self.screen_mode = if self.screen_mode == ScreenMode::Info {
                        ScreenMode::Playback
                    } else {
                        ScreenMode::Info
                    };
                    log::info!("screen → {:?}", self.screen_mode);
                }
                TopScreen::TagList => {
                    // TAG LIST: the on-the-fly playlist, browse-style.
                    self.screen_mode = if self.screen_mode == ScreenMode::TagList {
                        ScreenMode::Playback
                    } else {
                        ScreenMode::TagList
                    };
                    log::info!("screen → {:?}", self.screen_mode);
                }
                TopScreen::History => {
                    // LOAD PREVIOUS TRACK: a CDJ-3000 pop-up over the waveform
                    // screen. The XDJ-1000MK2 has none.
                    let m = nav::toggle_history(self.screen_mode, self.settings.skin);
                    if m == ScreenMode::History { self.history_cursor = None; }
                    self.screen_mode = m;
                    log::info!("screen → {:?}", self.screen_mode);
                }
                TopScreen::Source => {
                    // SOURCE: the media list, opened on the loaded track's source.
                    if self.screen_mode == ScreenMode::Source {
                        self.screen_mode = ScreenMode::Playback;
                    } else {
                        self.source_cursor = nav::source_start(&self.browser.sources(), self.loaded.as_ref());
                        self.screen_mode = ScreenMode::Source;
                    }
                    log::info!("screen → {:?}", self.screen_mode);
                }
                TopScreen::Menu => {
                    // MENU / UTILITY: the settings list.
                    self.about = false;
                    self.screen_mode = if self.screen_mode == ScreenMode::Menu {
                        ScreenMode::Playback
                    } else {
                        ScreenMode::Menu
                    };
                    log::info!("screen → {:?}", self.screen_mode);
                }
                TopScreen::Perform => {
                    // PERFORM: hot-cue / beat-jump pads over a compact waveform.
                    self.screen_mode = if self.screen_mode == ScreenMode::Perform {
                        ScreenMode::Playback
                    } else {
                        ScreenMode::Perform
                    };
                    self.perform_delete = false;
                    log::info!("screen → {:?}", self.screen_mode);
                }
            },
            Event::Ui(UiEvent::StemGain { stem, gain }) => {
                if self.settings.stems && stem < 3 { self.audio.stems.set_gain(stem, gain); }
            }
            Event::Ui(UiEvent::StemsFullMix) => self.audio.stems.full_mix(),
            Event::Ui(UiEvent::PerformMode(m)) => {
                self.perform_mode   = m;
                self.perform_delete = false;
                log::info!("perform pads → {m:?}");
            }
            Event::Ui(UiEvent::PerformBank) => {
                self.perform_bank ^= 1;
                log::info!("perform bank → {}", if self.perform_bank == 0 { "A–D" } else { "E–H" });
            }
            Event::Ui(UiEvent::PerformDelete) => {
                self.perform_delete = !self.perform_delete;
                log::info!("perform delete {}", if self.perform_delete { "armed" } else { "off" });
            }
        }
    }

    /// Move the playhead to a source-sample position, keeping the visual
    /// playhead and the audible-position estimate in sync so it tracks crisply
    /// (used by vinyl-scrub and CUE).  in_flight is zeroed — while paused
    /// nothing is queued, and on resume the processor re-derives it.
    /// Latch continuous playback, cancelling any momentary CUE preview.  After
    /// this, releasing CUE no longer jumps back to the cue point — the deck just
    /// keeps playing (the XDJ "hold CUE, tap PLAY to lock in" gesture).  Also the
    /// plain PLAY action, which should always mean sustained play.
    fn lock_in_play(&mut self) {
        let outcome = self.transport.play();
        self.apply_transport(outcome);
    }

    /// Carry out what the transport rules asked for: pause, then seek, then play.
    /// That order is what each case needs — returning to the cue stops before
    /// seeking, a preview seeks before starting.  Starting goes through
    /// `set_playing` so the parked processor thread wakes at once (0.2.1).
    fn apply_transport(&mut self, outcome: transport::Outcome) {
        if outcome.cue_point.is_some() { self.cue_set = true; }
        if outcome.playing == Some(false) {
            self.audio.set_playing(false);
        }
        if let Some(to) = outcome.seek_to {
            self.seek_to(to);
        }
        if outcome.playing == Some(true) {
            self.audio.set_playing(true);
        }
    }

    // ── Loop helpers ─────────────────────────────────────────────────────────

    /// Interleaved samples per beat from the beat grid; None without a grid.
    /// Serve the grid the deck plays to for a local file (see [`serve_grid`]).
    fn serve_deck_grid(&self) {
        // Only a served local file has a row (`served` is keyed by local path).
        let frames = self.audio.len() as u64 / self.audio.channels.max(1) as u64;
        serve_grid(&self.link, &self.path, self.beat_grid.as_ref(), self.audio.sample_rate, frames);
        self.serve_deck_cues();
    }

    /// Serve the loaded track's hot and memory cues (see [`served_cues`]).
    fn serve_deck_cues(&self) {
        let cues = served_cues(&self.hot_cues, &self.memory_cues, &self.cue_looks, self.audio.sample_rate, self.audio.channels as u32);
        update_served(&self.link, &self.path, |t| t.cues = cues);
    }

    /// After a GRID ADJUST edit: the Link sender follows the new grid, and it
    /// is remembered for this track.
    fn grid_changed(&mut self) {
        self.link_grid.store(Arc::new(self.beat_grid.clone()));
        self.serve_deck_grid();
        if let Some(g) = &self.beat_grid {
            self.grids.set(&self.path.to_string_lossy(), g);
            log::info!("grid: anchor {} frames, downbeat offset {}", g.anchor_sample, g.downbeat_offset);
        }
    }

    fn samples_per_beat(&self) -> Option<f64> {
        let g = self.beat_grid.as_ref()?;
        if g.bpm <= 0.0 { return None; }
        Some(self.audio.sample_rate as f64 * 60.0 / g.bpm * self.audio.channels as f64)
    }

    /// The start of the beat the position is in (floor to the grid), frame-
    /// aligned — where a BEAT LOOP begins, so it includes what's playing now.
    fn beat_floor(&self, pos: f64) -> u64 {
        let ch = self.audio.channels as u64;
        let snapped = match (self.beat_grid.as_ref(), self.samples_per_beat()) {
            (Some(g), Some(per_beat)) => {
                let anchor = g.anchor_sample as f64 * ch as f64;   // frames → interleaved
                let n = ((pos - anchor) / per_beat).floor();
                (anchor + n * per_beat).max(0.0)
            }
            _ => pos.max(0.0),
        };
        ((snapped as u64) / ch) * ch
    }

    /// A point the DJ just set (CUE, hot cue, LOOP IN/OUT): the nearest beat on
    /// the grid when QUANTIZE is on, else the exact position; frame-aligned.
    fn quantized(&self, pos: f64) -> u64 {
        let ch = self.audio.channels as u64;
        let p = match (self.settings.quantize, self.beat_grid.as_ref(), self.samples_per_beat()) {
            (true, Some(g), Some(per_beat)) => {
                let anchor = g.anchor_sample as f64 * ch as f64;
                let n = ((pos - anchor) / per_beat).round();
                (anchor + n * per_beat).max(0.0)
            }
            _ => pos.max(0.0),
        };
        ((p as u64) / ch) * ch
    }

    /// Arm the loop [start, end) — the processor wraps inside its blocks.
    fn set_loop(&mut self, start: u64, end: u64, beats: f32) {
        let end = end.min(self.audio.len() as u64);
        if end <= start { return; }
        self.audio.loop_start.store(start, Ordering::Relaxed);
        self.audio.loop_end.store(end, Ordering::Relaxed);
        let was_active = self.audio.loop_active.swap(true, Ordering::Relaxed);
        self.loop_beats = beats;
        if !was_active { self.slip_begin(); }
        let sr_ch = self.audio.sample_rate as f64 * self.audio.channels as f64;
        log::info!("loop: {:.2}s → {:.2}s ({})", start as f64 / sr_ch, end as f64 / sr_ch,
                   if beats > 0.0 { format!("{beats} beats") } else { "in/out".into() });
    }

    /// Leave the loop; its bounds stay for RELOOP.  (No SLIP jump — a manual
    /// seek out of a loop goes where the DJ pointed.)
    fn exit_loop(&mut self) {
        if self.audio.loop_active.swap(false, Ordering::Relaxed) {
            log::info!("loop: exit");
        }
    }

    /// Leave the loop by the pad / RELOOP: with SLIP engaged, jump to where the
    /// track would have been had it never looped.
    fn exit_loop_slip(&mut self) {
        self.exit_loop();
        self.slip_end();
    }

    // ── SLIP ─────────────────────────────────────────────────────────────────

    /// Where the track would be now if the slip action had never happened.
    fn slip_shadow(&self) -> Option<f64> {
        let (pos, consumed_then) = self.slip_anchor?;
        let consumed = self.audio.source_consumed.load(Ordering::Relaxed);
        Some((pos + consumed.saturating_sub(consumed_then) as f64).min(self.audio.len() as f64))
    }

    /// Start shadowing (SLIP on, and not already shadowing).
    fn slip_begin(&mut self) {
        if self.slip && self.slip_anchor.is_none() {
            self.slip_anchor = Some((self.smoothed_pos.max(0.0), self.audio.source_consumed.load(Ordering::Relaxed)));
            log::info!("slip: shadowing from {:.2}s", self.smoothed_pos / (self.audio.sample_rate as f64 * self.audio.channels as f64));
        }
    }

    /// SLIP on and a held action starts at `from` (interleaved samples):
    /// shadow from there at the fader's speed.
    fn slip_hold_begin(&mut self, from: f64, hot: Option<u8>) {
        if !self.slip || self.slip_hold.is_some() { return; }
        let speed = f32::from_bits(self.fader_speed.load(Ordering::Relaxed)) as f64;
        let per_sec = self.audio.sample_rate as f64 * self.audio.channels as f64 * speed;
        self.slip_anchor = None;
        self.slip_hold = Some(SlipHold { pos: from.max(0.0), since: Instant::now(), per_sec, hot });
        log::info!("slip: shadowing from {:.2}s ({})", from / (self.audio.sample_rate as f64 * self.audio.channels as f64),
                   hot.map_or("scratch".to_string(), |s| format!("hot cue {}", (b'A' + s) as char)));
    }

    /// The held action `hot` (None: the platter) let go: back to the shadow.
    fn slip_hold_end(&mut self, hot: Option<u8>) {
        let Some(h) = self.slip_hold.filter(|h| h.hot == hot) else { return };
        let ch = self.audio.channels as u64;
        let target = ((h.shadow(Instant::now()).min(self.audio.len() as f64) as u64) / ch) * ch;
        self.seek_to(target);
        log::info!("slip: back to {:.2}s", target as f64 / (self.audio.sample_rate as f64 * ch as f64));
    }

    /// The slip action ended: snap to the shadow and stop shadowing.
    fn slip_end(&mut self) {
        if let Some(shadow) = self.slip_shadow() {
            let ch = self.audio.channels as u64;
            let target = ((shadow as u64) / ch) * ch;
            self.slip_anchor = None;
            self.seek_to(target);
            log::info!("slip: back to {:.2}s", target as f64 / (self.audio.sample_rate as f64 * ch as f64));
        }
    }

    /// A paused jog move: as `seek_to`, but the audio scrubs to the spot
    /// (audible, pitch following the wheel) instead of jumping there.
    /// Once a frame: the wheel has been still past its window, so a nudge
    /// snaps back to the pitch fader's speed.
    fn jog_idle(&mut self) {
        let now = Instant::now();
        if let Some(until) = self.jog_until {
            if now >= until {
                self.jog_offset = 0.0;
                self.jog_until  = None;
                let f = self.fader_speed.load(Ordering::Relaxed);
                self.audio.speed.store(f, Ordering::Relaxed);
            }
        }
    }

    fn scrub_to(&mut self, from: u64, pos: u64) {
        let pos = pos.min(self.audio.len() as u64);
        if self.audio.loop_active.load(Ordering::Relaxed) {
            let (s, e) = (self.audio.loop_start.load(Ordering::Relaxed), self.audio.loop_end.load(Ordering::Relaxed));
            if pos < s || pos >= e { self.exit_loop(); }
        }
        self.slip_anchor = None;
        self.audio.scrub_to(from, pos);
        self.smoothed_pos = pos as f64;
        self.prev_pos     = pos;
    }

    fn seek_to(&mut self, pos: u64) {
        let pos = pos.min(self.audio.len() as u64);
        // Jumping out of an active loop leaves it (bounds kept for RELOOP), as
        // a hot cue or needle search does on the unit.  A seek also cancels
        // any SLIP shadow: the DJ pointed somewhere, go there.
        if self.audio.loop_active.load(Ordering::Relaxed) {
            let (s, e) = (self.audio.loop_start.load(Ordering::Relaxed), self.audio.loop_end.load(Ordering::Relaxed));
            if pos < s || pos >= e { self.exit_loop(); }
        }
        self.slip_anchor = None;
        self.slip_hold = None;
        // The seek_request channel is what the processor actually acts on; it
        // can't be clobbered by the processor's own progress store (which lost
        // seeks and made CUE sometimes not return).  `position` is set too, as
        // an immediate UI hint and so a paused cue-set reads the sought spot.
        self.audio.seek(pos);
        self.smoothed_pos = pos as f64;
        self.prev_pos     = pos;
    }

    /// Convert a rekordbox ANLZ file into a constant BeatGrid (anchored on its
    /// first beat) and a start-cue sample index (first memory cue, interleaved).
    /// Returns None if the file has no beat grid.
    fn grid_from_anlz(anlz: &std::path::Path, deck_sr: u32, ch: u8) -> Option<AnlzLoad> {
        let a = opendeck_rekordbox::read_anlz(anlz)
            .map_err(|e| log::warn!("ANLZ {}: {e:#}", anlz.display())).ok()?;
        Self::anlz_to_grid(a, deck_sr, ch)
    }

    /// A grid and cues from what a dbserver serves (rekordbox over LINK): its
    /// beat grid and its cue list, as an ANLZ file would give them.  None
    /// without a beat grid.
    fn grid_from_db(beats: &[opendeck_dbserver::GridBeat], cues: &[opendeck_dbserver::Cue], deck_sr: u32, ch: u8) -> Option<AnlzLoad> {
        let rb = |c: &opendeck_dbserver::Cue| opendeck_rekordbox::RbCue {
            time_ms: c.ms, is_loop: c.loop_end_ms.is_some(), loop_ms: c.loop_end_ms.unwrap_or(0),
            hot_cue: (c.hot != 0).then_some(c.hot as u32), color_code: c.color_code, rgb: c.rgb, comment: c.comment.clone(),
        };
        let mut memory_cues: Vec<_> = cues.iter().filter(|c| c.hot == 0).map(rb).collect();
        memory_cues.sort_by_key(|c| c.time_ms);
        let a = opendeck_rekordbox::RbAnalysis {
            beats: beats.iter().map(|b| opendeck_rekordbox::RbBeat { time_ms: b.time_ms, bpm: b.bpm, beat_in_bar: b.beat_in_bar }).collect(),
            memory_cues, hot_cues: cues.iter().filter(|c| c.hot != 0).map(rb).collect(), preview: Vec::new(), phrases: Vec::new(),
        };
        Self::anlz_to_grid(a, deck_sr, ch)
    }

    /// Same as `grid_from_anlz` but from ANLZ bytes read over the network.
    fn grid_from_anlz_bytes(bytes: &[u8], ext: Option<&[u8]>, deck_sr: u32, ch: u8) -> Option<AnlzLoad> {
        let mut a = opendeck_rekordbox::read_anlz_from(&mut std::io::Cursor::new(bytes.to_vec()))
            .map_err(|e| log::warn!("ANLZ (link): {e:#}")).ok()?;
        if let Some(ext) = ext {
            if let Err(e) = opendeck_rekordbox::merge_ext(&mut a, &mut std::io::Cursor::new(ext.to_vec())) { log::warn!("ANLZ .EXT (link): {e:#}"); }
        }
        Self::anlz_to_grid(a, deck_sr, ch)
    }

    fn anlz_to_grid(a: opendeck_rekordbox::RbAnalysis, deck_sr: u32, ch: u8) -> Option<AnlzLoad> {
        log::info!("rekordbox analysis: {} beats, {} hot cues ({} loops), {} memory points ({} loops), phrases {} bytes",
                   a.beats.len(), a.hot_cues.len(), a.hot_cues.iter().filter(|c| c.is_loop).count(),
                   a.memory_cues.len(), a.memory_cues.iter().filter(|c| c.is_loop).count(), a.phrases.len());
        let first = *a.beats.first()?;
        let anchor = (first.time_ms as u64 * deck_sr as u64) / 1000;      // frames
        let mut grid = BeatGrid::new_constant(anchor, first.bpm as f64);
        grid.downbeat_offset = first.beat_in_bar.saturating_sub(1) % 4;
        grid.confidence = 1.0;
        // All memory points, as interleaved sample indices (already sorted by
        // the reader); the first doubles as the load cue.
        let to_samples = |ms: u32| (ms as u64 * deck_sr as u64) / 1000 * ch as u64;
        let memory_cues: Vec<u64> = a.memory_cues.iter().map(|c| to_samples(c.time_ms)).collect();
        let cue = memory_cues.first().copied().unwrap_or(0);
        // rekordbox numbers hot cues from 1 (A); the deck's slots from 0.
        let mut hot_cues = [None; 8];
        let mut looks = CueLooks::default();
        for c in &a.hot_cues {
            if let Some(n @ 1..=8) = c.hot_cue {
                let s = n as usize - 1;
                hot_cues[s] = Some(to_samples(c.time_ms));
                looks.hot[s] = CueLook::of(c);
            }
        }
        looks.memory = a.memory_cues.iter().map(|c| (to_samples(c.time_ms), CueLook::of(c)))
            .filter(|(_, l)| *l != CueLook::default()).collect();
        // rekordbox's loops: a cue with an end after its start.
        for c in &a.hot_cues {
            if let (Some(n @ 1..=8), true) = (c.hot_cue, c.is_loop && c.loop_ms > c.time_ms) {
                looks.hot_loop_end[n as usize - 1] = Some(to_samples(c.loop_ms));
            }
        }
        looks.memory_loops = a.memory_cues.iter().filter(|c| c.is_loop && c.loop_ms > c.time_ms)
            .map(|c| (to_samples(c.time_ms), to_samples(c.loop_ms))).collect();
        // The stick's phrases (the .EXT's PSSI), on its own beat grid.
        let phrases = phrases::spans(&a.phrases, |n| a.beats.get((n as usize).checked_sub(1)?).map(|b| b.time_ms), u64::MAX, deck_sr, ch as u16);
        Some(AnlzLoad { grid, cue, memory_cues, hot_cues, looks, phrases })
    }

    /// Dispatch a browser selection: a local file, or a track on a linked player.
    fn load_selected(&mut self, load: Load) -> Result<()> {
        let r = self.load_selected_inner(load.clone());
        if r.is_ok() {
            self.note_loaded(load);
            // BROWSE opens here next time, this launch or the next.
            self.browser.save_positions();
        }
        r
    }

    /// Record a load: the track it replaces goes to the top of the history,
    /// and the new one leaves it (the CDJ lists only earlier tracks).
    /// Dev: apply the OPENDECK_SCRIPT actions that are due (once per frame).
    fn run_script(&mut self) {
        use devscript::Action as A;
        let Some((script, t0)) = self.script.as_mut() else { return };
        let now = t0.elapsed().as_secs_f64();
        let (due, jog) = script.step(now);
        let mut later = Vec::new();
        for a in due {
            log::info!("script: {a:?}");
            match a {
                A::Sync(on) => self.link.sync.store(on, Ordering::Relaxed),
                A::Play => self.lock_in_play(),
                A::JogVinyl(v) => self.settings.jog_vinyl = v,
                A::Jog { .. } => {}
                A::ShiftSync => self.apply(Event::Ui(UiEvent::GridAdjust(input::GridAdjust::ShiftSync))),
                A::SnapGrid => self.apply(Event::Ui(UiEvent::GridAdjust(input::GridAdjust::ShiftCue))),
                A::GridReset => self.apply(Event::Ui(UiEvent::GridAdjust(input::GridAdjust::Reset))),
                A::Screen(s) => {
                    self.screen_mode = match s.as_str() {
                        "browse" => { self.browser.refresh(); ScreenMode::Browse }
                        "taglist" => ScreenMode::TagList,
                        "menu" => ScreenMode::Menu,
                        "source" => ScreenMode::Source,
                        "history" => ScreenMode::History,
                        "perform" => ScreenMode::Perform,
                        "perform-stems" => { self.perform_mode = PerformMode::Stems; ScreenMode::Perform }
                        _ => ScreenMode::Playback,
                    };
                }
                A::Open(name) => {
                    // Exact name, else the first row starting with it (LINK rows
                    // carry the device's address after its name).
                    let rows = self.browser.entries();
                    match rows.iter().position(|e| e.name == name).or_else(|| rows.iter().position(|e| e.name.starts_with(name.as_str()))) {
                        Some(i) => { self.browser.selected = i; self.apply(Event::Deck(ControlEvent::Load)); }
                        None => log::warn!("script: no row {name:?}"),
                    }
                }
                A::Source(label) => {
                    match self.browser.sources().iter().position(|r| r.label.starts_with(label.as_str())) {
                        Some(i) if self.browser.open_source(i) => { self.screen_mode = ScreenMode::Browse; }
                        _ => log::warn!("script: no source {label:?}"),
                    }
                }
                A::Select(i) => self.browser.selected = i.min(self.browser.entries().len().saturating_sub(1)),
                A::Category(i) => self.apply(Event::Ui(UiEvent::BrowseCategory(i))),
                A::Search(text) => {
                    self.apply(Event::Ui(UiEvent::Search(input::SearchEdit::Open)));
                    for c in text.chars() { self.apply(Event::Ui(UiEvent::Search(input::SearchEdit::Char(c)))); }
                }
                A::Press { button, ms } => {
                    if let Some(release) = self.script_press(&button, ms) {
                        later.push((now + ms as f64 / 1000.0, release));
                    }
                }
                A::Hold(b) => { if !self.script_held.contains(&b) { self.script_held.push(b); } }
                A::Release(b) => self.script_release(&b),
                A::Rotary(n) => self.apply(Event::Deck(ControlEvent::BrowseEncoderDelta { delta: n })),
                A::Lamps(p) => self.script_lamps = Some(p),
                A::Shot(p) => self.script_shot = Some(p),
                A::Stems(g) => { for (i, v) in g.iter().enumerate() { self.audio.stems.set_gain(i, *v); } log::info!("script: stems {g:?}"); }
                A::DeckView => self.events.push(Event::Ui(UiEvent::DeckView)),
                A::KeyShift(n) => self.apply(Event::Deck(ControlEvent::KeyShift { semitones: n })),
                A::Seek(secs) => {
                    let len_s = self.audio.len() as f64 / (self.audio.sample_rate as f64 * self.audio.channels as f64);
                    if len_s > 0.0 { self.apply(Event::Deck(ControlEvent::NeedleSearch { position: (secs / len_s).clamp(0.0, 1.0) as f32 })); }
                }
                A::Quit => { log::info!("script: quit"); log::logger().flush(); std::process::exit(0); }
            }
        }
        if let Some((script, _)) = self.script.as_mut() {
            for (at, a) in later { script.later(at, a); }
        }
        if let Some(d) = jog {
            self.apply(Event::Deck(ControlEvent::JogDelta { delta: d, velocity_rpm: 0.0 }));
        }
    }

    /// Dev script: press a CDJ-3000 button by cdj3k-emu's name, as the
    /// faceplate would. Returns the release to send `ms` later, if the
    /// button is momentary.
    fn script_press(&mut self, button: &str, ms: u32) -> Option<devscript::Action> {
        use devscript::Action as A;
        let release = || Some(A::Release(button.to_string()));
        match button {
            "PLAY" => self.apply(Event::Deck(ControlEvent::PlayPause)),
            "CUE" => { self.apply(Event::Deck(ControlEvent::Cue { pressed: true })); return release(); }
            "MASTER_TEMPO" => self.apply(Event::Deck(ControlEvent::KeyLockToggle)),
            "ROTARY_PRESS" => self.apply(Event::Deck(ControlEvent::Load)),
            _ if button.starts_with("HOT_") && button.len() == 5 => {
                let slot = button.as_bytes()[4].wrapping_sub(b'A');
                let set = self.hot_cues.get(slot as usize).copied().flatten().is_some();
                if set && self.script_held.iter().any(|h| h == "CALL_DELETE") {
                    self.apply(Event::Deck(ControlEvent::HotCueDelete { slot }));
                } else if set {
                    self.apply(Event::Deck(ControlEvent::HotCueTrigger { slot, held: true }));
                    return release();
                } else {
                    self.apply(Event::Deck(ControlEvent::HotCueSet { slot }));
                }
            }
            _ => {
                use cdjface::Key;
                let Some(k) = Key::from_emu_name(button) else {
                    log::warn!("script: no button {button:?}");
                    return None;
                };
                match k {
                    Key::CallDelete => { self.script_held.push(button.to_string()); return release(); }
                    Key::SearchPrev | Key::SearchNext => {
                        // Scan as far as the held key would.
                        let total = self.audio.len().max(1) as f64;
                        let per_sec = self.audio.sample_rate as f64 * self.audio.channels as f64;
                        let dir = if k == Key::SearchNext { 1.0 } else { -1.0 };
                        let at = (self.smoothed_pos + dir * cdjface::scan_distance(ms as f64 / 1000.0) * per_sec) / total;
                        self.apply(Event::Deck(ControlEvent::NeedleSearch { position: at.clamp(0.0, 1.0) as f32 }));
                    }
                    _ => {
                        let running = self.audio.loop_active.load(Ordering::Relaxed).then_some(self.loop_beats);
                        let ev = if ms >= 1000 { k.long().or_else(|| k.tap(running)) } else { k.tap(running) };
                        if matches!(k, Key::Loop4 | Key::Loop8) { cdj3000::open_panel(&self.egui_ctx, cdj3000::Panel::BeatLoop); }
                        match ev { Some(e) => self.apply(e), None => log::info!("script: {button} does nothing yet") }
                    }
                }
            }
        }
        None
    }

    /// The other edge of a [`Self::script_press`] that returned a release.
    fn script_release(&mut self, b: &str) {
        self.script_held.retain(|h| h != b);
        match b {
            "CUE" => self.apply(Event::Deck(ControlEvent::Cue { pressed: false })),
            _ if b.starts_with("HOT_") => {
                let slot = b.as_bytes()[4].wrapping_sub(b'A');
                self.apply(Event::Deck(ControlEvent::HotCueRelease { slot }));
            }
            _ => {}
        }
    }

    /// A key on the CDJ-3000's own panel (its sub-CPU), with real edges.
    /// Same behaviour as the faceplate and the dev script: most keys act on
    /// the press; MENU and TIME MODE wait for the release to tell a tap from
    /// a long press; SEARCH ◀◀ / ▶▶ scan while held (`panel_scan`).
    fn panel_key(&mut self, key: &'static str, pressed: bool) {
        use cdjface::Key;
        let k = Key::from_emu_name(key);
        if pressed {
            if self.panel_held.iter().any(|h| h.key == key) { return; }
            let deferred = matches!(k, Some(Key::SearchPrev | Key::SearchNext)) || k.and_then(|k| k.long()).is_some();
            let release = if deferred { false } else { self.script_press(key, 0).is_some() };
            self.panel_held.push(PanelHeld { key, since: Instant::now(), release, from: self.smoothed_pos });
            return;
        }
        let Some(i) = self.panel_held.iter().position(|h| h.key == key) else { return };
        let h = self.panel_held.remove(i);
        match k {
            Some(Key::SearchPrev | Key::SearchNext) => {}
            Some(k) if k.long().is_some() => { self.script_press(key, h.since.elapsed().as_millis() as u32); }
            _ if h.release => self.script_release(key),
            _ => {}
        }
    }

    /// SEARCH ◀◀ / ▶▶ held on the panel: move the playhead as far as the
    /// faceplate's scan would have by now, from where the press began.
    fn panel_scan(&mut self) {
        let total = self.audio.len().max(1) as f64;
        let per_sec = self.audio.sample_rate as f64 * self.audio.channels as f64;
        let scans: Vec<f64> = self.panel_held.iter().filter_map(|h| {
            let dir = match h.key { "SEARCH_NEXT" => 1.0, "SEARCH_PREV" => -1.0, _ => return None };
            Some((h.from + dir * cdjface::scan_distance(h.since.elapsed().as_secs_f64()) * per_sec) / total)
        }).collect();
        for at in scans {
            self.apply(Event::Deck(ControlEvent::NeedleSearch { position: at.clamp(0.0, 1.0) as f32 }));
        }
    }

    /// Show a pop-up on the CDJ-3000 screen for three seconds.
    fn notify(&mut self, msg: &str) {
        self.notice = Some((msg.to_string(), Instant::now() + Duration::from_secs(3)));
    }

    /// TRACK SEARCH: |◀◀ goes back to the start of the track (from more
    /// than a second in), else to the previous track in the folder the
    /// browser shows; ▶▶| loads the next one there. Both wrap round.
    fn track_search(&mut self, next: bool) {
        let ch = self.audio.channels.max(1) as f64;
        let secs_in = self.smoothed_pos.max(0.0) / ch / self.audio.sample_rate.max(1) as f64;
        if !next && secs_in > 1.0 {
            // As the unit's reload: the loop goes, the deck stops at the
            // track's start cue, and the BEAT LOOP panel closes.
            self.exit_loop();
            self.audio.loop_start.store(0, Ordering::Relaxed);
            self.audio.loop_end.store(0, Ordering::Relaxed);
            self.loop_in_set = false;
            self.audio.set_playing(false);
            self.transport.arrived_at_cue(self.load_cue);
            self.cue_set = false;
            self.seek_to(self.load_cue);
            cdj3000::open_panel(&self.egui_ctx, cdj3000::Panel::None);
            log::info!("track search: back to the start");
            return;
        }
        let entries = self.browser.entries();
        let Some(here) = self.loaded.as_ref().and_then(|l| entries.iter().position(|e| e.load() == Some(l))) else {
            log::info!("track search: the loaded track is not in the list shown");
            return;
        };
        // The next track row either way, wrapping round the list as the
        // unit does (|◀◀ on the first track loads the last).
        let n = entries.len();
        let load = (1..n).map(|k| if next { (here + k) % n } else { (here + n - k) % n })
            .find_map(|j| entries[j].load().cloned());
        match load {
            Some(l) => { if let Err(e) = self.load_selected(l) { log::warn!("track search: {e}"); } }
            None => log::info!("track search: no {} track", if next { "next" } else { "previous" }),
        }
    }

    fn note_loaded(&mut self, load: Load) {
        self.browser.note_played(&load);
        record_load(&mut self.history, &mut self.loaded, load);
    }

    fn load_selected_inner(&mut self, load: Load) -> Result<()> {
        match load {
            Load::Local { path, analyze } => self.load_track(&path, analyze.as_deref()),
            Load::Link { ip, rel_path, analyze_rel, .. } => self.load_track_link(ip, &rel_path, &analyze_rel),
            Load::Db { ip, id, title, rekordbox, sd } => self.load_track_db(ip, id, &title, rekordbox, sd),
        }
    }

    /// Load a local file.  Decode + analysis run on a loader thread; the frame
    /// loop swaps the track in when it is ready ([`poll_fetch`](Self::poll_fetch)).
    fn load_track(&mut self, path: &std::path::Path, analyze: Option<&std::path::Path>) -> Result<()> {
        let (path, analyze) = (path.to_path_buf(), analyze.map(|p| p.to_path_buf()));
        let prep = self.prep();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
        self.start_fetch(name, move |tx| Self::prepare_local(prep, path, analyze, tx))
    }

    fn prepare_local(prep: Prep, path: std::path::PathBuf, analyze: Option<std::path::PathBuf>, tx: &LoadTx) -> Result<()> {
        let t0 = Instant::now();
        log::info!("decoding {}", path.display());
        let dec = opendeck_decode::SymphoniaDecoder::open(&path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        // Grid: the rekordbox ANLZ next to the file, else what the media
        // server's analysis cached for it, else detect (and cache) it once
        // the whole track is in.  Known before a sample is decoded.
        let cached = opendeck_mediaserver::load_cached(&prep.cache_dir, &path).filter(|a| !a.beats.is_empty());
        let grid_cue = analyze.and_then(|p| Self::grid_from_anlz(&p, prep.deck_sr, prep.deck_ch))
            .or_else(|| cached.as_ref().and_then(|a| Self::grid_from_analysis(a, prep.deck_sr, prep.deck_ch)));
        let name = path.display().to_string();
        prep.stream(name, path, dec, grid_cue, t0, tx, Some(cached))
    }

    /// A grid from a cached media-server analysis (our own detector's beats,
    /// or a rekordbox grid a previous load resolved), as a load would take
    /// from an ANLZ file.
    fn grid_from_analysis(a: &opendeck_mediaserver::Analysis, deck_sr: u32, ch: u8) -> Option<AnlzLoad> {
        let rb = opendeck_rekordbox::RbAnalysis {
            beats: a.beats.iter().map(|&(bib, bpm, ms)| opendeck_rekordbox::RbBeat { time_ms: ms, bpm, beat_in_bar: bib }).collect(),
            memory_cues: Vec::new(), hot_cues: Vec::new(), preview: Vec::new(),
            // The cached analysis's phrases, so they show from the first frame.
            phrases: a.phrases.clone(),
        };
        Self::anlz_to_grid(rb, deck_sr, ch)
    }

    /// Load a track from a linked player over NFS: pull the audio + ANLZ off the
    /// wire, decode from memory.  All on the fetch thread.
    fn load_track_link(&mut self, ip: std::net::Ipv4Addr, rel_path: &str, analyze_rel: &str) -> Result<()> {
        let (rel_path, analyze_rel) = (rel_path.to_string(), analyze_rel.to_string());
        let name = rel_path.rsplit('/').next().unwrap_or(&rel_path).to_string();
        let prep = self.prep();
        let ports = self.link_ports;
        self.start_fetch(name.clone(), move |tx| {
            let t0 = Instant::now();
            let mut nfs = ports.nfs(ip, false)?;
            let root = nfs.mount_usb()?;
            let (fh, size) = nfs.lookup_path(&root, &rel_path)?;
            let audio = nfs.read_file(&fh, size)?;
            let grid = if analyze_rel.is_empty() { FetchedGrid::None } else {
                match nfs.lookup_path(&root, &analyze_rel).and_then(|(afh, asz)| nfs.read_file(&afh, asz)) {
                    Ok(bytes) => {
                        let ext_rel = std::path::Path::new(&analyze_rel).with_extension("EXT").to_string_lossy().into_owned();
                        let ext = nfs.lookup_path(&root, &ext_rel).and_then(|(efh, esz)| nfs.read_file(&efh, esz)).ok();
                        FetchedGrid::Anlz(bytes, ext)
                    }
                    Err(e) => { log::warn!("link ANLZ {analyze_rel}: {e:#}"); FetchedGrid::None }
                }
            };
            log::info!("LINK {ip}: read {size} bytes ({:.0} ms)", t0.elapsed().as_secs_f64() * 1e3);
            prep.complete(Fetched { name, path: rel_path, audio: AudioSrc::Bytes(audio), grid, t0, meta: None }, tx)
        })
    }

    /// Load a track a peer serves over dbserver: ask for the file path and
    /// beat grid, then read the audio over the peer's NFS export.  A player's
    /// portmapper is on 111 and exports "/C/"; rekordbox uses 50111 and "/".
    /// All of that runs on a fetch thread; see [`poll_fetch`](Self::poll_fetch).
    fn load_track_db(&mut self, ip: std::net::Ipv4Addr, id: u32, title: &str, rekordbox: bool, sd: bool) -> Result<()> {
        use opendeck_dbserver::{parse_beat_grid, Client, Slot};
        let slot = if rekordbox { Slot::Collection } else if sd { Slot::Sd } else { Slot::Usb };
        let device = if (1..=4).contains(&self.link.player()) { self.link.player() } else { 1 };
        let title = title.to_string();
        let prep = self.prep();
        // Ask on the browser's session when it is open to this player: a
        // second session from our player number makes a CDJ drop the first,
        // which left BROWSE on a dead session (only ALL TRACKS) and could
        // cut a download short when BROWSE reconnected.
        // The browser's session, asked from the loader thread: LOAD never
        // waits on the network either.
        let known = self.browser.db_track_caller(ip, slot, id);
        let ports = self.link_ports;
        self.start_fetch(title.clone(), move |tx| {
            let t0 = Instant::now();
            // rekordbox has no stick to read ANLZ files from: its cues come
            // over dbserver (a player's come from its stick, below).
            let (path, grid, meta, cues) = match known {
                Some((caller, meta)) => (caller.call(move |c, s| c.file_path(s, id))?, caller.call(move |c, s| c.beat_grid(s, id)), meta,
                                         if rekordbox { caller.call(move |c, s| c.cues(s, id)) } else { Ok(Vec::new()) }),
                None => {
                    let mut db = Client::discover_at(ip, ports.query, device)?;
                    (db.file_path(slot, id)?, db.beat_grid(slot, id), db.track_meta(slot, id).ok(),
                     if rekordbox { db.cues(slot, id) } else { Ok(Vec::new()) })
                }
            };
            let cues = cues.unwrap_or_else(|e| { log::info!("LINK {ip} cues {id}: {e:#}"); Vec::new() });
            let path = path.ok_or_else(|| anyhow::anyhow!("LINK {ip}: no file path for track {id}"))?;
            let beats = match grid {
                Ok(blob) => parse_beat_grid(&blob),
                Err(e) => { log::info!("LINK {ip} beat grid {id}: {e:#}"); Vec::new() }
            };
            log::info!("LINK {ip}: track {id} at {path:?}, {} grid beats, {} cues ({:.0} ms)", beats.len(), cues.len(), t0.elapsed().as_secs_f64() * 1e3);
            let mut nfs = ports.nfs(ip, rekordbox)?;
            // A player exports its USB as "/C/" and its SD as "/B/"; rekordbox
            // exports "/".  Take the slot's export when listed, else the first.
            let want = if rekordbox { "/" } else if sd { "/B/" } else { "/C/" };
            let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect() };
            let exports = nfs.exports()?;
            let (fh, size) = nfs_resolve(&mut nfs, &exports, &utf16(want), &path)?;
            // Cues, their colours and comments, loops and phrases: a player
            // serves none of them over dbserver (a CDJ-3000 answers its cue
            // requests with "no data"); they are in the stick's ANLZ files,
            // which it reads over NFS, as we do here.  Without them the
            // dbserver's beat grid is all there is.
            let grid = match (!rekordbox).then(|| player_anlz(&mut nfs, &exports, &utf16(want), ip, id)).flatten() {
                Some((dat, ext)) => FetchedGrid::Anlz(dat, ext),
                None => FetchedGrid::Beats(beats, cues),
            };
            // The download runs on its own thread while the decoder reads the
            // front of the file as it arrives: the deck is playable after the
            // first seconds, not after the whole file.
            let t_read = Instant::now();
            let (reader, feed) = opendeck_decode::growing::growing(size as u64);
            std::thread::Builder::new().name("nfs-read".into()).spawn(move || {
                match nfs.read_file_with(&fh, size, |b| feed.push(b)) {
                    Ok(_) => {
                        let rs = t_read.elapsed().as_secs_f64().max(1e-3);
                        log::info!("LINK {ip}: read {size} bytes in {:.1} s ({:.2} MB/s); {:.0} ms since the load began", rs, size as f64 / 1e6 / rs, t0.elapsed().as_secs_f64() * 1e3);
                    }
                    Err(e) => { log::info!("LINK {ip}: read stopped: {e:#}"); feed.fail(format!("{e:#}")); }
                }
            })?;
            let name = if title.is_empty() { path.rsplit('/').next().unwrap_or(&path).to_string() } else { title };
            prep.complete(Fetched { name, path, audio: AudioSrc::Stream(reader), grid, t0, meta }, tx)
        })
    }

    /// Phone page flip: a two-finger vertical swipe (egui's multi-touch
    /// gesture) of more than `SWIPE_PT` flips once per gesture — fingers up
    /// brings the controls page, down the screen page.  While two fingers
    /// are down the first finger's drag must not also scrub the jog or move
    /// the fader, so those events are dropped for the frame.
    fn phone_swipe(&mut self, touch: &mut Vec<Event>) {
        const SWIPE_PT: f32 = 60.0;
        match self.egui_ctx.input(|i| i.multi_touch()) {
            Some(mt) if mt.num_touches >= 2 => {
                self.swipe_acc += mt.translation_delta.y;
                let flipped = !self.swipe_done && self.swipe_acc.abs() > SWIPE_PT;
                if flipped {
                    self.phone_controls = self.swipe_acc < 0.0;
                    self.swipe_done = true;
                    log::info!("phone: {} page", if self.phone_controls { "CONTROLS" } else { "SCREEN" });
                }
                touch.retain(|e| !matches!(e, Event::Deck(ControlEvent::JogDelta { .. }) | Event::Deck(ControlEvent::WaveDrag { .. }) | Event::Deck(ControlEvent::TempoFader { .. })));
                if flipped { self.release_held_controls(); }
            }
            _ => { self.swipe_acc = 0.0; self.swipe_done = false; }
        }
    }

    /// Step a MENU setting and apply whatever it controls at runtime.
    fn cycle_setting(&mut self, s: settings::Setting) {
        // ABOUT is a screen, not a value: the row opens it, BACK closes it.
        if s == settings::Setting::About { self.about = true; log::info!("screen → ABOUT"); return; }
        let old_range = self.settings.tempo_range;
        self.settings.cycle(s, 1);
        if s == settings::Setting::TempoRange {
            // The fader stays put; the tempo follows the new range.
            let speed = f32::from_bits(self.fader_speed.load(Ordering::Relaxed));
            let speed = input::speed_after_range_change(speed, old_range, self.settings.tempo_range);
            self.fader_speed.store(speed.to_bits(), Ordering::Relaxed);
            self.audio.speed_store(speed);
            log::info!("tempo range {} → tempo {:+.2}%", settings::Settings::range_label(self.settings.tempo_range), (speed - 1.0) * 100.0);
        }
        cpumeter::set_file_log(self.settings.perf_log);
        if s == settings::Setting::DeckView { self.apply_deck_view(); }
        if s == settings::Setting::WaveColor { self.apply_wave_color(); }
        if s == settings::Setting::OutputGain { audio::set_output_gain_db(self.settings.output_gain_db); }
        if s == settings::Setting::Stems {
            // On: look for the loaded track's stems now.  Off: drop them,
            // back to the plain track, and leave the STEMS pad mode.
            if self.settings.stems {
                let track = self.audio.current();
                if !track.is_empty() { self.start_stems(&track, self.audio.channels as usize); }
            } else {
                self.stop_stems();
                self.audio.stems.reset();
                if self.perform_mode == input::PerformMode::Stems { self.perform_mode = input::PerformMode::HotCue; }
            }
        }
    }

    /// The stem controls' state for the snapshot.
    fn stems_view(&self) -> snapshot::StemsView {
        use snapshot::StemsState as S;
        let state = if !self.settings.stems { S::Off }
            else if let Some(b) = self.audio.stems.bank().filter(|b| b.is_for(&self.audio.current())) {
                if b.complete() || b.prepared { S::Ready } else {
                    return snapshot::StemsView { state: S::Splitting(b.percent()), gains: self.audio.stems.gains(), split: b.split_map() };
                }
            }
            else if self.stems_rx.is_some() { S::Loading }
            else if self.stems_no_memory { S::NoMemory }
            else if self.stems_await_model {
                match modelfetch::state() {
                    modelfetch::Fetch::Unsupported => S::NoMemory,
                    modelfetch::Fetch::Failed(_) => S::Waiting,
                    modelfetch::Fetch::Unpacking | modelfetch::Fetch::Ready => S::Preparing,
                    f => f.percent().map_or(S::None, S::Downloading),
                }
            }
            else { S::None };
        snapshot::StemsView { state, gains: self.audio.stems.gains(), split: snapshot::SplitMap::FULL }
    }

    /// Let go of anything a finger was holding when the phone page flips.
    ///
    /// A two-finger swipe starts as one finger, and on the CONTROLS page that
    /// finger lands on the platter (VINYL: the transport is held while it is
    /// down) or on CUE (held: previewing).  Their releases come from the
    /// widgets' own drag-stop, and once the page has flipped the widgets are
    /// no longer drawn, so the release never arrives — the transport just
    /// stayed stopped after a swipe back to the SCREEN page.  Flipping the
    /// page is the finger lifting.
    fn release_held_controls(&mut self) {
        if self.jog_hold_resume  { self.apply(Event::Deck(ControlEvent::JogTouch  { touched: false })); }
        if self.wave_hold_resume { self.apply(Event::Deck(ControlEvent::WaveTouch { touched: false })); }
        if self.transport.preview    { self.apply(Event::Deck(ControlEvent::Cue { pressed: false })); }
    }

    /// Once a frame: USB sticks inserted / removed → SOURCE rows.  The stick
    /// being browsed was pulled: back to SOURCE, as a CDJ does.  A loaded
    /// track keeps playing (it is in memory).  docs/testing/usb-stick-pull.md
    fn poll_media(&mut self) {
        self.browser.poll_media();
        if self.browser.take_browsed_gone() && self.screen_mode == ScreenMode::Browse {
            self.screen_mode = ScreenMode::Source;
        }
    }

    /// What the loader thread needs to know about the deck to prepare a track.
    fn prep(&self) -> Prep {
        Prep {
            deck_sr: self.audio.sample_rate, deck_ch: self.audio.channels,
            auto_cue: self.auto_cue, auto_cue_level_db: self.settings.auto_cue_level_db,
            cache_dir: link_cache_dir(),
            link: Some(Arc::clone(&self.link)),
            // start_fetch bumps the counter to this number as it spawns.
            gen: self.load_gen.load(Ordering::Relaxed) + 1,
            load_gen: Arc::clone(&self.load_gen),
        }
    }

    /// Run `load` on a thread and remember its result channel.  The deck keeps
    /// playing; the frame loop swaps the track in when it is ready.  A newer
    /// load supersedes an older one still in flight (its result is dropped).
    fn start_fetch(&mut self, name: String, load: impl FnOnce(&LoadTx) -> Result<()> + Send + 'static) -> Result<()> {
        // LOAD again on the track already loading: keep the load in flight.
        if self.loading.as_deref() == Some(name.as_str()) {
            log::info!("loading {name:?}: already in progress");
            return Ok(());
        }
        self.load_gen.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().name("track-load".into()).spawn(move || {
            if let Err(e) = load(&tx) { let _ = tx.send(LoadMsg::Failed(e)); }
        })?;
        log::info!("loading {name:?} in the background");
        self.loading = Some(name);
        self.fetch_rx = Some(rx);
        Ok(())
    }

    /// Take what the loader thread has sent: the playable start of the
    /// track (swap it in), then longer buffers until the whole track is in.
    fn poll_fetch(&mut self) {
        loop {
            let Some(rx) = &self.fetch_rx else { return };
            let msg = match rx.try_recv() {
                Ok(m) => m,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => LoadMsg::Failed(anyhow::anyhow!("load thread died")),
            };
            match msg {
                LoadMsg::Ready(p) => {
                    self.loading = None;
                    match self.apply_prepared(p) {
                        Ok(()) => if std::mem::take(&mut self.play_on_load) {
                            self.audio.set_playing(true);
                            log::info!("autoload ok");
                        },
                        Err(e) => { self.fetch_rx = None; self.play_on_load = false; log::warn!("load failed: {e:#}"); }
                    }
                }
                LoadMsg::Grow(g) => {
                    let done = g.done;
                    self.apply_grow(g);
                    if done { self.fetch_rx = None; }
                }
                LoadMsg::Failed(e) => {
                    self.fetch_rx = None;
                    if self.loading.take().is_some() {
                        self.play_on_load = false;
                        log::warn!("load failed: {e:#}");
                        self.notify("COULD NOT LOAD THE TRACK");
                    } else if !self.audio.complete.load(Ordering::Relaxed) {
                        // The start played; the rest would not decode (a
                        // damaged tail).  The track ends where decoding did.
                        log::warn!("load: decoding stopped early, track ends at {:.1}s: {e:#}",
                                   self.audio.decoded_len() as f64 / (self.audio.sample_rate as f64 * self.audio.channels as f64));
                        self.audio.extend_samples(self.audio.current(), true);
                    }
                }
            }
        }
    }

    /// Our own phrase analysis of the loaded track (the one we serve), for
    /// WAVEFORM DIVISIONS → PHRASE, unless the stick's rekordbox phrases are
    /// already on the deck.
    fn own_phrases(&mut self, a: &opendeck_mediaserver::Analysis) {
        if self.phrases_src == Some(phrases::Source::Rekordbox) { return; }
        let (sr, ch) = (self.audio.sample_rate, self.audio.channels);
        self.phrases = phrases::spans(&a.phrases, |n| a.beats.get((n as usize).checked_sub(1)?).map(|b| b.2), self.audio.len() as u64, sr, ch as u16);
        self.phrases_src = (!self.phrases.is_empty()).then_some(phrases::Source::OpenDeck);
        log::info!("phrases: {} from OpenDeck's analysis", self.phrases.len());
    }

    /// More of a streaming track; with `done`, the whole track and what
    /// needed it: a detected grid, stems, the analysis we serve over LINK.
    fn apply_grow(&mut self, g: Grow) {
        self.audio.extend_samples(Arc::clone(&g.samples), g.done);
        if let Some(r) = self.renderer.as_mut() { r.set_waveform(&g.waveform); }
        self.stem_wave_key = None;
        self.waveform = g.waveform;
        if !g.done { return; }
        if let Some(grid) = g.grid {
            // Detected now (no rekordbox or cached grid): a hand-adjusted
            // grid from grids.json still wins.
            self.grid_orig = Some(grid.clone());
            if self.beat_grid.is_none() {
                self.beat_grid = Some(grid);
                self.link_grid.store(Arc::new(self.beat_grid.clone()));
            }
        }
        self.start_stems(&g.samples, self.audio.channels as usize);
        if let Some(a) = &g.link_analysis {
            let a = a.lock().map(|g| g.clone()).unwrap_or_default();
            serve_loaded(&self.link, &self.path, &a);
            self.serve_deck_grid();
            self.own_phrases(&a);
        }
        self.publish_track();
        log::info!("load: whole track in ({:.1}s, {} BPM)",
                   self.audio.len() as f64 / (self.audio.sample_rate as f64 * self.audio.channels as f64),
                   self.beat_grid.as_ref().map(|g| format!("{:.1}", g.bpm)).unwrap_or_else(|| "?".into()));
    }

    /// Look for prepared stems for the track just loaded, off the UI
    /// thread.  Local files only for now; LINK loads come in phase 4.
    /// `OPENDECK_STEMS=0` turns stems off.  A track without prepared stems
    /// is not split here: that waits for its STEMS panel ([`Self::stems_wanted`]).
    fn start_stems(&mut self, track: &Arc<Vec<f32>>, ch: usize) { self.start_stems_job(track, ch, false); }

    /// The stems job: prepared stems if the stick has them, else (with
    /// `split`) a split on the device, fetching the model first if needed.
    fn start_stems_job(&mut self, track: &Arc<Vec<f32>>, ch: usize, split: bool) {
        self.stop_stems();
        self.stems_split_tried = split;
        if !self.settings.stems || std::env::var("OPENDECK_STEMS").is_ok_and(|v| v == "0") { return; }
        // A local file, or a track from a linked player's USB / SD (its
        // stems are read over NFS); a rekordbox laptop's collection has none.
        let link = self.link_stick();
        if !self.path.is_file() && link.is_none() { return; }
        if split {
            // First use: fetch the stem model (iOS) in the background; the
            // split waits for it.
            modelfetch::ensure();
            self.stems_await_model = cfg!(target_os = "ios") && !separate::model::present();
        }
        let (tx, rx) = mpsc::channel();
        let (path, track, sr) = (self.path.clone(), Arc::clone(track), self.audio.sample_rate);
        // The split starts just ahead of the playhead and follows its jumps.
        let job = Arc::new(separate::Job { on_start: Some(split_start_trace), on_chunk: Some(split_chunk_trace),
                                           playhead: Some(Arc::clone(&self.audio.position)), ..Default::default() });
        if split { self.stems_model_held = true; }
        let j = Arc::clone(&job);
        let spawned = std::thread::Builder::new().name("stems-load".into()).spawn(move || {
            let found = match &link {
                // A player that went away or media without stems: none
                // prepared; the device can still split the track.
                Some(l) => stems::load_link(l, &track, sr, ch, Some(&j)).or_else(|e| {
                    log::info!("stems: {}: {e:#}", l.ip);
                    if split { Ok(None) } else { Err(e) }
                }),
                None => stems::load_local(&path, &track, sr, ch, Some(&j)),
            };
            let got = match found {
                // From another OpenDeck: it splits the track and we read
                // the stems as it goes (live stems); else split it here.
                Ok(None) if ch == 2 && split => match link.as_ref().map(|l| stems::load_live(l, &track, sr, &j)) {
                    Some(Ok(Some(b))) => Ok(Some(b)),
                    Some(Err(e)) if j.cancel.load(std::sync::atomic::Ordering::Relaxed) => Err(e),
                    other => {
                        if let Some(Err(e)) = other { log::info!("stems: live stems: {e:#}"); }
                        // A stemd server on the network (another OpenDeck, or
                        // stemd on a GPU): stems around the playhead first.
                        match stemdclient::server().map(|a| (a, stemdclient::load(a, &track, sr, &j))) {
                            Some((_, Ok(Some(b)))) => Ok(Some(b)),
                            Some((_, Err(e))) if j.cancel.load(std::sync::atomic::Ordering::Relaxed) => Err(e),
                            other => {
                                if let Some((a, Err(e))) = other { log::info!("stems: stemd {a}: {e:#}"); }
                                split_on_device(&path, &track, sr, &j)
                            }
                        }
                    }
                },
                r => r,
            };
            let _ = tx.send(got);
        });
        if spawned.is_ok() { self.stems_rx = Some(rx); self.stems_job = Some(job); }
    }

    /// Where the loaded track's stems would be when it came from a linked
    /// player's USB or SD: that player, export, path and rekordbox ID.
    fn link_stick(&self) -> Option<stems::LinkStick> {
        let rel = self.path.to_string_lossy().into_owned();
        match self.loaded.as_ref()? {
            browser::Load::Db { ip, id, rekordbox: false, sd, .. } =>
                Some(stems::LinkStick { ip: *ip, export: if *sd { "/B/" } else { "/C/" }, rel, id: Some(*id) }),
            browser::Load::Link { ip, id, .. } =>
                Some(stems::LinkStick { ip: *ip, export: "/C/", rel, id: (*id > 0).then_some(*id) }),
            _ => None,
        }
    }

    /// Drop the stems job for the old track; a split in progress stops at
    /// its next chunk.
    fn stop_stems(&mut self) {
        self.stems_rx = None;
        self.stems_await_model = false;
        self.stems_no_memory = false;
        if let Some(j) = self.stems_job.take() { j.cancel.store(true, std::sync::atomic::Ordering::Relaxed); }
    }

    /// The enlarged waveform follows the STEMS panel: the stems playing at
    /// their levels while the mix is changed, the track's own at full mix.
    /// Recomputed only when the bank, a level or the waveform changes.
    fn sync_stem_wave(&mut self) {
        let Some(r) = self.renderer.as_mut() else { return };
        let gains = self.audio.stems.gains();
        let n = self.waveform.columns.len();
        // A bank still being split has no stem waveforms yet: the track's own.
        let waves = self.audio.stems.bank()
            .filter(|b| b.is_for(&self.audio.current()) && gains.iter().any(|g| *g < 1.0))
            .filter(|b| b.waves.get().is_some());
        let want = waves.as_ref().map(|b| (Arc::as_ptr(b) as usize, gains.map(f32::to_bits), n));
        if want == self.stem_wave_key { return; }
        self.stem_wave_key = want;
        match waves.as_ref().and_then(|b| b.waves.get()) {
            Some(w) => r.set_detail(Some(&stems::mix_columns(w, gains, n))),
            None => r.set_detail(None),
        }
        self.request_redraw();
    }

    /// Hand a finished stems job to the processor, if its track is still
    /// the one playing.
    /// The MENU footer's addresses, looked up at most every 2 s (a network
    /// change shows while MENU is open).
    /// (Fields, not `&mut self`: the frame holds the renderer borrowed.)
    fn ip_line(cache: &mut (Option<Instant>, String), link: &prodj::LinkState) -> String {
        if cache.0.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
            let ifs: Vec<(String, std::net::Ipv4Addr)> = if_addrs::get_if_addrs().unwrap_or_default().into_iter()
                .filter_map(|i| match i.addr { if_addrs::IfAddr::V4(v) if !v.ip.is_loopback() => Some((i.name, v.ip)), _ => None })
                .collect();
            let link = link.own_addr.lock().ok().and_then(|a| a.split_whitespace().next().and_then(|ip| ip.parse().ok()));
            *cache = (Some(Instant::now()), format_ips(&ifs, link));
        }
        cache.1.clone()
    }

    /// The DJ is at the stems: the CDJ-3000 STEMS panel or the XDJ STEMS
    /// pad mode is open.  That is when a track without prepared stems is
    /// split, so nobody pays the download, heat or battery for stems they
    /// never asked for.
    fn stems_wanted(&self) -> bool {
        self.settings.stems
            && (cdj3000::panel(&self.egui_ctx) == cdj3000::Panel::Stems || self.perform_mode == input::PerformMode::Stems)
    }

    /// Unload the stem model once the STEMS panel has been closed for
    /// `MODEL_IDLE` and no split is running: it is big on iOS, and the deck
    /// should not carry it through a set nobody is splitting in.  Unloaded
    /// on a thread of its own, so the frame never waits on it.
    fn release_idle_model(&mut self) {
        const MODEL_IDLE: Duration = Duration::from_secs(10);
        // iOS says memory is short: with no split running, let the model
        // go now even with STEMS open (the next split loads it again);
        // during a split, only note it in the stems log, with the memory.
        let warnings = memory_warnings();
        if warnings != self.mem_warnings_seen {
            self.mem_warnings_seen = warnings;
            let (used, left) = separate::model::memory_mb();
            let busy = self.stems_rx.is_some();
            split_trace(&format!("  memory warning ({}) | mem {used} MB, {left} MB left", if busy { "during a split" } else if self.stems_model_held { "model released" } else { "no model" }));
            if self.stems_model_held && !busy {
                self.stems_model_held = false;
                self.stems_model_idle = None;
                let _ = std::thread::Builder::new().name("stem-model-release".into()).spawn(separate::model::release);
                return;
            }
        }
        if !self.stems_model_held { return; }
        if self.stems_wanted() || self.stems_rx.is_some() { self.stems_model_idle = None; return; }
        let since = *self.stems_model_idle.get_or_insert_with(Instant::now);
        if since.elapsed() >= MODEL_IDLE {
            self.stems_model_held = false;
            self.stems_model_idle = None;
            let _ = std::thread::Builder::new().name("stem-model-release".into()).spawn(separate::model::release);
            log::info!("stems: model released (STEMS closed)");
        }
    }

    fn poll_stems(&mut self) {
        self.release_idle_model();
        // The model just finished downloading: split the track that waited.
        if self.stems_await_model && self.stems_rx.is_none() && modelfetch::state() == modelfetch::Fetch::Ready {
            self.stems_await_model = false;
            let (t, ch) = (self.audio.current(), self.audio.channels as usize);
            if !t.is_empty() { self.start_stems_job(&t, ch, true); }
            return;
        }
        // The stems were opened for a track with none prepared: split it
        // (once per load; the stick lookup finishes first).
        // Only once the whole track is in: a split of the part streamed so
        // far is thrown away when the rest arrives (and a stemd server would
        // be asked twice).
        if !self.stems_split_tried && self.stems_rx.is_none() && self.stems_wanted()
            && self.audio.complete.load(Ordering::Relaxed)
            && self.audio.stems.bank().filter(|b| b.is_for(&self.audio.current())).is_none() {
            let (t, ch) = (self.audio.current(), self.audio.channels as usize);
            if !t.is_empty() { self.start_stems_job(&t, ch, true); }
            return;
        }
        // A split in progress: play the stems it has written so far.
        if let Some(b) = self.stems_job.as_ref().and_then(|j| j.bank.get()) {
            let have = self.audio.stems.bank().is_some_and(|h| Arc::ptr_eq(&h, b));
            if !have && b.is_for(&self.audio.current()) {
                self.audio.stems.set_bank(Some(Arc::clone(b)));
                self.request_redraw();
            }
        }
        let Some(rx) = &self.stems_rx else { return };
        let got = match rx.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("stems thread died")),
        };
        self.stems_rx = None;
        let job = self.stems_job.take();
        if got.is_err() {
            // A failed split: drop what it had written, back to the track.
            if let (Some(b), Some(h)) = (job.as_ref().and_then(|j| j.bank.get()), self.audio.stems.bank()) {
                if Arc::ptr_eq(b, &h) { self.audio.stems.set_bank(None); }
            }
        }
        match got {
            Ok(Some(bank)) if bank.is_for(&self.audio.current()) => {
                self.stems_await_model = false;
                self.audio.stems.set_bank(Some(bank));
                self.request_redraw();
            }
            Ok(Some(_)) => log::info!("stems: ready for a track no longer loaded; dropped"),
            Ok(None) => {}
            Err(e) => {
                if e.downcast_ref::<separate::NotEnoughMemory>().is_some() { self.stems_no_memory = true; }
                log::warn!("stems refused: {e:#}");
            }
        }
    }

    /// The UI-thread tail of a load: hand the prepared samples to the audio
    /// thread, upload the waveform, reset transport to the cue.  Cheap; every
    /// heavy step happened in [`Prep::finish`].
    /// Tell the Link sender which track is loaded and where it lives, so a
    /// peer can look up its title, artist and grid by ID: a file we serve is
    /// ours, a track from a player's media is that player's (as a CDJ reports
    /// a track loaded over LINK).
    fn publish_track(&self) {
        let t = self.loaded.as_ref().and_then(|l| track_ref(l, &self.link));
        log::info!("link: status track {t:?}");
        // One of ours: it goes in this session's HISTORY, as a player logs
        // what it plays from its own stick.
        if let Some(t) = t.filter(|t| t.player == 0 && t.id != 0) { note_history(&self.link, t.id); }
        let ours_unknown = opendeck_link::prodj::TrackRef { player: 0, slot: 3, kind: 1, id: 0 };
        if let Ok(mut g) = self.link.track.lock() { *g = Some(t.unwrap_or(ours_unknown)); }
    }

    fn apply_prepared(&mut self, p: Prepared) -> Result<()> {
        let deck_sr = self.audio.sample_rate;
        self.track_tags     = p.tags;
        self.path           = p.path;
        self.memory_cues    = p.memory_cues;
        self.hot_cues       = p.hot_cues;
        self.audio.key_shift.store(0, Ordering::Relaxed);
        self.cue_looks      = p.looks;
        // The stick's phrases; without them, our own arrive with the whole
        // track's analysis (`apply_grow`).
        self.phrases_src    = (!p.phrases.is_empty()).then_some(phrases::Source::Rekordbox);
        self.phrases        = p.phrases;
        self.perform_delete = false;
        if p.total > 0 { self.audio.load_streaming(Arc::clone(&p.samples), p.total, deck_sr, p.ch as u8)?; }
        else { self.audio.load_samples(Arc::clone(&p.samples), deck_sr, p.ch as u8)?; }
        if let Some(r) = self.renderer.as_mut() { r.set_waveform(&p.waveform); }
        self.stem_wave_key = None;
        self.waveform     = p.waveform;
        self.grid_orig    = p.beat_grid.clone();
        self.beat_grid    = match self.grids.get(&self.path.to_string_lossy()) {
            Some(g) => { log::info!("grid: hand-adjusted (grids.json)"); Some(g.clone()) }
            None => p.beat_grid,
        };
        // Keep the ProDJ Link sender's grid in step with the loaded track, so
        // SYNC divides the master BPM by the CURRENT track's BPM (not the one
        // loaded at startup) and we broadcast our real tempo.
        self.link_grid.store(Arc::new(self.beat_grid.clone()));
        self.smoothed_pos = 0.0;
        self.prev_pos     = 0;
        self.transport.preview = false;
        self.transport.arrived_at_cue(p.cue_pt);
        self.loop_in_set = false;
        self.load_cue = p.cue_pt;
        self.cue_set = false;
        // Park the deck at the cue (a CDJ sits at the cue after load) so PLAY
        // starts there — with AUTO CUE that's the first sound, not the leader.
        if p.cue_pt > 0 { self.seek_to(p.cue_pt); }
        // Stems and the served analysis wait for the whole track (apply_grow).
        self.stop_stems();
        self.publish_track();
        log::info!(
            "loaded {} in {:.2}s ({} BPM, {} grid, cue {:.2}s){}",
            p.name, p.t0.elapsed().as_secs_f32(),
            self.beat_grid.as_ref().map(|g| format!("{:.1}", g.bpm)).unwrap_or_else(|| "?".into()),
            p.grid_src, p.cue_pt as f64 / (deck_sr as f64 * p.ch as f64),
            if p.total > 0 { format!(", playable with {:.1}s decoded", p.samples.len() as f64 / (deck_sr as f64 * p.ch as f64)) } else { String::new() },
        );
        Ok(())
    }

    /// A key from either window backend, by physical position; true = quit.
    /// CUE is momentary: both edges arrive (playback mode), OS key-repeat is
    /// ignored.  Enter still means Load in the browser.
    fn key_input(&mut self, code: KeyCode, pressed: bool, repeat: bool) -> bool {
        use KeyCode::*;
        // GROOVE: F1 / F2 / F3 pick DECK / X-PAD / SAMPLER; on X-PAD the
        // digits 1–4 play the pads.  Every other key still drives the deck.
        if pressed && !repeat && self.groove_tabs {
            let tab = match code {
                F1 => Some(if self.cdj { groove::Tab::Deck } else { groove::Tab::Link }),
                F2 => Some(groove::Tab::XPad),
                F3 => Some(groove::Tab::Sampler),
                F4 => Some(groove::Tab::Link),
                _ => None,
            };
            if let Some(t) = tab { self.groove.set_tab(t); self.request_redraw(); return false; }
            if self.groove.tab == groove::Tab::XPad {
                let pad = match code { Digit1 => Some(0), Digit2 => Some(1), Digit3 => Some(2), Digit4 => Some(3), _ => None };
                if let Some(p) = pad { self.groove.hit(p); self.request_redraw(); return false; }
            }
        }
        // Every other key is the CDJ player's.
        if !self.cdj { return false; }
        // CUE is momentary: handle both edges (playback mode), ignore the
        // OS key-repeat.  Enter still means Load in the browser.
        if self.screen_mode == ScreenMode::Playback && matches!(code, Enter | NumpadEnter) {
            if !repeat {
                self.events.push(Event::Deck(ControlEvent::Cue { pressed }));
                self.request_redraw();
            }
            return false;
        }
        // Everything else acts on key-down only.
        if !pressed { return false; }
        // Phone preview: Tab flips SCREEN / CONTROLS (the swipe on device).
        if self.phone && code == Tab {
            self.phone_controls = !self.phone_controls;
            self.request_redraw();
            return false;
        }
        // SEARCH: the keyboard types; arrows/Enter pick, Esc leaves.
        if self.screen_mode == ScreenMode::Browse && self.browser.in_search() {
            let ev = match code {
                ArrowDown           => Some(Event::Deck(ControlEvent::BrowseEncoderDelta { delta: 1 })),
                ArrowUp             => Some(Event::Deck(ControlEvent::BrowseEncoderDelta { delta: -1 })),
                Enter | NumpadEnter => Some(Event::Deck(ControlEvent::Load)),
                Backspace           => Some(Event::Ui(UiEvent::Search(input::SearchEdit::Backspace))),
                // Esc leaves SEARCH: the SEARCH key's toggle on the CDJ skin.
                Escape if self.settings.skin == settings::Skin::Cdj3000 => Some(Event::Ui(UiEvent::Search(input::SearchEdit::Open))),
                Escape              => Some(Event::Deck(ControlEvent::Back)),
                c => search_char(c).map(|ch| Event::Ui(UiEvent::Search(input::SearchEdit::Char(ch)))),
            };
            if let Some(ev) = ev {
                self.events.push(ev);
                self.request_redraw();
            }
            return false;
        }
        if code == Slash {
            self.events.push(Event::Ui(UiEvent::Search(input::SearchEdit::Open)));
            self.request_redraw();
            return false;
        }
        // In a list screen (BROWSE / TAG LIST) the keys navigate the
        // list, not the transport.  G = TAG TRACK / REMOVE.
        if matches!(self.screen_mode, ScreenMode::Browse | ScreenMode::TagList | ScreenMode::Menu | ScreenMode::Source | ScreenMode::History) {
            let here = match self.screen_mode {
                ScreenMode::Browse => TopScreen::Browse, ScreenMode::TagList => TopScreen::TagList,
                ScreenMode::Source => TopScreen::Source, ScreenMode::History => TopScreen::History, _ => TopScreen::Menu,
            };
            let ev = match code {
                ArrowDown           => Some(Event::Deck(ControlEvent::BrowseEncoderDelta { delta: 1 })),
                ArrowUp             => Some(Event::Deck(ControlEvent::BrowseEncoderDelta { delta: -1 })),
                Enter | NumpadEnter => Some(Event::Deck(ControlEvent::Load)),
                Backspace           => Some(Event::Deck(ControlEvent::Back)),
                KeyG                => Some(Event::Ui(UiEvent::TagTrack)),
                KeyB | Escape       => Some(Event::Ui(UiEvent::Screen(here))),   // toggle off
                KeyL                => Some(Event::Ui(UiEvent::Screen(TopScreen::TagList))),
                KeyU                => Some(Event::Ui(UiEvent::Screen(TopScreen::Menu))),
                KeyO                => Some(Event::Ui(UiEvent::Screen(TopScreen::Source))),
                KeyH                => Some(Event::Ui(UiEvent::Screen(TopScreen::History))),
                _ => None,
            };
            if let Some(ev) = ev {
                self.events.push(ev);
                self.request_redraw();
            }
            return false;
        }
        let playing = self.audio.playing.load(Ordering::Relaxed);
        let total   = self.audio.len().max(1) as f32;
        let frac    = self.audio.position.load(Ordering::Relaxed) as f32 / total;
        let ten_s   = (self.audio.sample_rate as f32 * self.audio.channels as f32 * 10.0) / total;
        let ev = match code {
            Space      => Some(Event::Deck(if playing { ControlEvent::Pause } else { ControlEvent::Play })),
            ArrowRight => Some(Event::Deck(ControlEvent::NeedleSearch { position: (frac + ten_s).min(1.0) })),
            ArrowLeft  => Some(Event::Deck(ControlEvent::NeedleSearch { position: (frac - ten_s).max(0.0) })),
            // ±1 % per press, as the DJ2Go buttons.
            Equal | NumpadAdd      => Some(Event::Deck(ControlEvent::TempoNudge { delta:  0.01 })),
            Minus | NumpadSubtract => Some(Event::Deck(ControlEvent::TempoNudge { delta: -0.01 })),
            Digit0 | Numpad0       => Some(Event::Deck(ControlEvent::TempoFader { position: 0.5 })),
            KeyK => Some(Event::Deck(ControlEvent::KeyLockToggle)),
            KeyV => Some(Event::Deck(ControlEvent::JogModeToggle)),
            // Memory points: N sets one at the cue, [ / ] CALL ◀ / ▶, Delete removes.
            KeyN         => Some(Event::Deck(ControlEvent::MemoryCueSet)),
            BracketLeft  => Some(Event::Deck(ControlEvent::MemoryCueCall { next: false })),
            BracketRight => Some(Event::Deck(ControlEvent::MemoryCueCall { next: true })),
            Delete       => Some(Event::Deck(ControlEvent::MemoryCueDelete)),
            KeyS => Some(Event::Deck(ControlEvent::SlipToggle)),
            KeyY => Some(Event::Deck(ControlEvent::SyncToggle)),
            KeyM => Some(Event::Deck(ControlEvent::MasterRequest)),
            KeyT => Some(Event::Ui(UiEvent::TimeMode)),
            KeyB => Some(Event::Ui(UiEvent::Screen(TopScreen::Browse))),
            // The CDJ-3000's screen buttons (the XDJ has them as touch keys too).
            KeyL => Some(Event::Ui(UiEvent::Screen(TopScreen::TagList))),
            KeyI => Some(Event::Ui(UiEvent::Screen(TopScreen::Info))),
            KeyU => Some(Event::Ui(UiEvent::Screen(TopScreen::Menu))),
            KeyO => Some(Event::Ui(UiEvent::Screen(TopScreen::Source))),
            KeyH => Some(Event::Ui(UiEvent::Screen(TopScreen::History))),
            Comma  => Some(Event::Deck(ControlEvent::JogDelta { delta: -4, velocity_rpm: 0.0 })),
            Period => Some(Event::Deck(ControlEvent::JogDelta { delta:  4, velocity_rpm: 0.0 })),
            KeyP => Some(Event::Ui(UiEvent::PhaseMeterView)),
            KeyF => Some(Event::Ui(UiEvent::DeckView)),
            KeyA => Some(Event::Ui(UiEvent::ZoomGridMode)),   // GRID ADJUST (knob = arrows)
            KeyC => Some(Event::Ui(UiEvent::CycleColor)),
            KeyZ => Some(Event::Ui(UiEvent::ZoomStep(1))),
            KeyX => Some(Event::Ui(UiEvent::ZoomStep(-1))),
            Escape | KeyQ => return true,
            _ => None,
        };
        if let Some(ev) = ev {
            self.events.push(ev);
            self.request_redraw();
        }
        false
    }

    fn request_redraw(&self) { if let Some(h) = &self.host { h.request_redraw(); } }

    /// Draw the waveforms in the saved WAVEFORM COLOR (at start-up, once a
    /// renderer exists, and on every change).
    pub(crate) fn apply_wave_color(&mut self) {
        use renderer::ColorMode as M;
        let mode = match self.settings.wave_color {
            settings::WaveColor::Blue => M::Blue, settings::WaveColor::Rgb => M::Rgb, settings::WaveColor::ThreeBand => M::ThreeBand,
        };
        cdj3000::set_wave_mode(mode as u8);
        if let Some(r) = &mut self.renderer { r.set_color_mode(mode); }
    }

    /// DECK VIEW changed: draw the whole deck or the screen alone, and
    /// resize the window to the new shape (fitted to its monitor, as at
    /// launch), so neither ends up letterboxed in the other's window.
    /// Desktop only: the iPad always shows the deck, the phone its pages.
    fn apply_deck_view(&mut self) {
        if cfg!(any(target_os = "ios", target_os = "android")) || self.phone || self.portrait { return; }
        self.faceplate = self.settings.full_deck;
        log::info!("deck view → {}", if self.faceplate { "full deck" } else { "screen only" });
        let (w, h) = self.initial_window_size();
        if let Some(Host::Winit { window, .. }) = &self.host {
            let (w, h) = fit_to_monitor(window.current_monitor(), w as f64, h as f64);
            let _ = window.request_inner_size(winit::dpi::LogicalSize::new(w, h));
            window.request_redraw();
        }
    }

    /// Screen-only is the 7" panel; the faceplate window matches the deck
    /// photo's aspect (the image is aspect-fit inside it).  Dev:
    /// OPENDECK_WINDOW=WxH overrides (App Store screenshots want the iPad 13"
    /// panel's exact 2064x2752).
    fn initial_window_size(&self) -> (u32, u32) {
        let (win_w, win_h) = if !self.cdj && !self.phone { (1376u32, 1032u32) }   // GROOVE: iPad 13" landscape
                             else if self.phone { (932u32, 430u32) }        // iPhone 6.9" landscape, points
                             else if self.portrait { (966u32, 1288u32) }   // iPad 13" portrait (0.75)
                             else if self.faceplate && self.settings.skin == settings::Skin::Cdj3000 {
                                 // The CDJ-3000's top panel, at the deck's own aspect.
                                 ((1090.0 * cdjface::DECK_ASPECT.x / cdjface::DECK_ASPECT.y).round() as u32, 1090u32)
                             }
                             else if self.faceplate { (860u32, 1090u32) }
                             else if self.settings.skin == settings::Skin::Cdj3000 && cdjface::bare_screen() { (1280u32, 720u32) }
                             else if self.settings.skin == settings::Skin::Cdj3000 && cdjface::top_keys() {
                                 (cdjface::TOP_ASPECT.x as u32, cdjface::TOP_ASPECT.y as u32)
                             }
                             else if self.settings.skin == settings::Skin::Cdj3000 { (cdjface::SIDE_ASPECT.x as u32, 720u32) }
                             else { (1024u32, 600u32) };
        std::env::var("OPENDECK_WINDOW").ok()
            .and_then(|v| v.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))))
            .unwrap_or((win_w, win_h))
    }

    /// Columns across the enlarged waveform at the current zoom step. The
    /// CDJ-3000's waveform spans the whole screen and its default view is
    /// about 34 s wide (18 px per beat at 128 BPM on the unit), about 5.3× the
    /// XDJ's, so the same steps are scaled for it.
    /// The waveform meter's data: this deck's waveform, and the other
    /// player's (fetched from its database while the meter slot shows
    /// WAVEFORM, positioned from its Absolute Position packets).
    fn fill_waves<'a>(snap: &mut snapshot::DeckSnapshot<'a>, wave: &'a opendeck_analysis::waveform::WaveformCache,
                      link: &prodj::LinkState, remote: &remotewave::Remote, db: Option<dbsession::Handle>,
                      ctx: &egui::Context, info_open: bool) {
        snap.local_wave = Some(wave);
        // INFO's tabs: who is on the network, and what the selected one has loaded.
        if info_open {
            let statuses = link.peer_status.lock().map(|m| m.clone()).unwrap_or_default();
            let heard: Vec<u8> = link.peers.lock().map(|m| m.keys().copied().collect()).unwrap_or_default();
            snap.peers = heard.iter().map(|&p| match statuses.get(&p) {
                Some(s) => snapshot::PeerBrief { player: p, playing: s.playing, master: s.master, loaded: s.track_loaded },
                None => snapshot::PeerBrief { player: p, playing: false, master: false, loaded: false },
            }).collect();
            let sel = cdj3000::info_player(ctx, snap.player);
            snap.info_player = sel;
            if sel != snap.player {
                if let (Some(st), Some(ip)) = (statuses.get(&sel), link.peers.lock().ok().and_then(|m| m.get(&sel).copied())) {
                    if let Some(d) = remote.infos.get(ip, link.player(), st.track, db.clone(), remotewave::fetch_info) {
                        let m = &d.meta;
                        let color = link.media(st.track.player).into_iter().find(|x| x.slot == st.track.slot).map_or(0, |x| x.color);
                        let length_s = link.positions.lock().ok().and_then(|p| p.get(&sel).map(|(a, _)| a.track_len_s)).filter(|l| *l > 0);
                        snap.remote_info = Some(snapshot::RemoteInfoView {
                            tags: opendeck_decode::TrackTags {
                                title: m.title.clone(), artist: m.artist.clone(), album: m.album.clone(), genre: m.genre.clone(),
                                key: m.key.clone(), bpm: m.bpm, comment: m.comment.clone(),
                                year: m.year.clone().or_else(|| m.added.clone()),
                                artwork: d.art.as_ref().map(|b| (if b.starts_with(&[0x89, b'P']) { "image/png" } else { "image/jpeg" }.to_string(), b.clone())),
                                ..Default::default()
                            },
                            bpm: st.bpm, length_s,
                            badge: (st.track.player != 0).then_some((st.track.player, color)),
                        });
                    }
                }
            }
        }
        // WAVEFORM view: the tempo master's waveform, as on the unit (which
        // fetches it as soon as that player is master).  None when there is
        // no master, or when we are it (the slot reads MASTER PLAYER).
        if !cdj3000::waveform_view(ctx) { return; }
        let Some(p) = wave_view_player(link) else { return };
        let Some(st) = link.peer_status.lock().ok().and_then(|m| m.get(&p).copied()) else { return };
        let Some(ip) = link.peers.lock().ok().and_then(|m| m.get(&p).copied()) else { return };
        let Some(data) = remote.waves.get(ip, link.player(), st.track, db, remotewave::fetch_wave) else { return };
        let Some(bpm) = st.bpm.filter(|b| *b > 0.0) else { return };
        let Some((pos, at)) = link.positions.lock().ok().and_then(|m| m.get(&p).copied()) else { return };
        // Between packets (about 30 ms apart) the playhead runs on at the pitch.
        let run = if st.playing { at.elapsed().as_secs_f64() * pos.pitch as f64 } else { 0.0 };
        snap.remote_wave = Some(snapshot::RemoteWaveView {
            data, bpm, pitch: pos.pitch.max(0.1),
            playhead_s: remote.smooth_playhead(p, pos.playhead_ms as f64 / 1000.0 + run, pos.pitch as f64, st.playing),
            active_loop: st.active_loop.filter(|l| l.end_ms > l.start_ms).map(|l| (l.start_ms / 1000.0, l.end_ms / 1000.0)),
        });
    }

    fn cols_visible(&self) -> f32 { Self::cols_for(self.settings.skin, self.zoom_level) }

    fn cols_for(skin: settings::Skin, zoom_level: usize) -> f32 {
        let scale = if skin == settings::Skin::Cdj3000 { 5.3 } else { 1.0 };
        ZOOM_LEVELS[zoom_level] * scale
    }

    /// Mirror the deck onto a CDJ in Control Mode (`surface::lanhid`): the
    /// live status every frame, the track's display assets only when the
    /// track, its grid or its cues change. Positions here are interleaved
    /// samples; the grid is in frames; the CDJ wants milliseconds.
    fn feed_cdj(feed: &surface::lanhid::Feed, waveform: &WaveformCache, snap: &DeckSnapshot) {
        use std::hash::{Hash, Hasher};
        let ch = snap.channels.max(1) as u64;
        let sr = snap.sample_rate.max(1) as u64;
        let ms = |s: u64| (s / ch * 1000 / sr) as u32;
        let loaded = snap.total_samples > 0;
        feed.publish_live(surface::lanhid::Live {
            loaded,
            playing: snap.playing,
            position_ms: ms(snap.position),
            duration_ms: ms(snap.total_samples),
            rate: snap.fader_speed,
            track_bpm: snap.beat_grid.map(|g| g.bpm).unwrap_or(0.0),
            cue_ms: loaded.then(|| ms(snap.cue_point)),
            loop_ms: snap.loop_active.then(|| (snap.loop_beats, ms(snap.loop_start), ms(snap.loop_end))),
            tempo_range: snap.tempo_range,
            key_lock: snap.key_lock,
            vinyl: snap.jog_vinyl,
            quantize: snap.quantize,
        });
        if !loaded { return; }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (snap.file, snap.title, snap.total_samples, waveform.columns.len(), snap.hot_cues).hash(&mut h);
        if let Some(g) = snap.beat_grid {
            (g.anchor_sample, g.bpm.to_bits(), g.downbeat_offset, g.beats.len()).hash(&mut h);
        }
        feed.publish_assets(h.finish(), || surface::lanhid::Assets {
            title: snap.title.to_string(),
            artist: snap.tags.artist.clone().unwrap_or_default(),
            columns: waveform.columns.clone(),
            hop: waveform.hop_size,
            sample_rate: snap.sample_rate,
            total_frames: snap.total_samples / ch,
            grid: snap.beat_grid.cloned(),
            hot_cues_ms: snap.hot_cues.map(|c| c.map(ms)),
        });
    }

    /// The audible position: the decoder's cursor less what is still queued
    /// in the ring.  Inside an active loop the cursor has already wrapped
    /// while the loop's tail is still in flight, so walk back MODULO the loop
    /// (otherwise the estimate lands before loop_start and the playhead
    /// lurches).
    fn heard_pos(&self, raw_pos: u64, in_flight: u64) -> f64 {
        let loop_active = self.audio.loop_active.load(Ordering::Relaxed);
        let (ls, le) = (self.audio.loop_start.load(Ordering::Relaxed), self.audio.loop_end.load(Ordering::Relaxed));
        let h = raw_pos as i64 - in_flight as i64;
        if loop_active && le > ls && h < ls as i64 {
            let len = (le - ls) as i64;
            (ls as i64 + ((h - ls as i64) % len + len) % len) as f64
        } else { h.max(0) as f64 }
    }

    fn render_frame(&mut self) {
        // While occluded (iOS background) don't touch the GPU: the surface is
        // invalid and any acquire/present risks the background scene-update
        // watchdog.  A stray redraw in this state is a no-op until Occluded(false)
        // reconfigures and resumes.
        if self.occluded { return; }
        // Dev: OPENDECK_AUTOLOAD=path loads that track once at ~frame 150, to
        // exercise the runtime reload path headlessly (before any borrows).
        if self.frame_count == 150 {
            if let Ok(path) = std::env::var("OPENDECK_AUTOLOAD") {
                match self.load_track(std::path::Path::new(&path), None) {
                    Ok(())  => self.play_on_load = true,
                    Err(e)  => log::error!("autoload failed: {e:#}"),
                }
            }
        }
        self.run_script();
        let frame_start = Instant::now();
        let frame_dt    = frame_start.duration_since(self.last_render);
        self.last_render = frame_start;

        // ── Frame-spike detector ──────────────────────────────────────────────
        // A UI hitch is an inter-frame gap much longer than the display period.
        // Split it: `last_frame_total` is how long our render body took last
        // frame; the rest of the gap is idle time the OS didn't schedule us.
        // That distinguishes "our code / the GPU stalled" from "the scheduler or
        // compositor didn't wake us" (the OS-level cause the user suspects).
        // Always on (INFO) but only fires on a genuine spike, so a normal run is
        // quiet and a hitch prints one attributed line.
        let refresh = self.refresh_interval.as_secs_f64();
        let dt_s    = frame_dt.as_secs_f64();
        if self.frame_count > 60 && self.full_rate && dt_s > refresh * 2.5 {
            self.frame_spikes += 1;
            let ours = self.last_frame_total.as_secs_f64();
            let idle = (dt_s - ours).max(0.0);
            let verdict = if ours > refresh * 1.5 {
                "STALL INSIDE render (our code / GPU submit / present)"
            } else {
                "stall OUTSIDE render (scheduler / compositor / vsync miss)"
            };
            log::info!(
                "frame spike #{}: gap {:.1}ms (~{:.1} refreshes)  prev-render {:.1}ms  idle {:.1}ms → {}",
                self.frame_spikes, dt_s * 1000.0, dt_s / refresh, ours * 1000.0, idle * 1000.0, verdict,
            );
        }

        // ── Audio-integrity watch ─────────────────────────────────────────────
        // Surface RT-path glitches the moment they happen.  An underrun is a
        // real dropout (the callback played silence because the ring was empty);
        // a dropped frame is the producer overrunning a full ring.  Either is a
        // click a performance deck must never hide — logged at WARN on change.
        let underruns = self.audio.stats.underrun_events.load(Ordering::Relaxed);
        if underruns != self.prev_underruns {
            let samples = self.audio.stats.underrun_samples.load(Ordering::Relaxed);
            let ms = samples as f64 / (self.audio.sample_rate as f64 * self.audio.channels as f64) * 1000.0;
            log::warn!(
                "AUDIO UNDERRUN: {} events, {} samples of silence ({:.1} ms total) — ring starved",
                underruns, samples, ms,
            );
            self.prev_underruns = underruns;
        }
        let drops = self.audio.stats.dropped_frames.load(Ordering::Relaxed);
        if drops != self.prev_drops {
            log::warn!("AUDIO OVERRUN: producer dropped {} frames (ring full)", drops);
            self.prev_drops = drops;
        }

        let slip_shadow = self.slip_shadow().map(|v| v as u64);
        if self.host.is_none() || self.renderer.is_none() { return; }

        let raw_pos      = self.audio.position.load(Ordering::Relaxed);
        let in_flight    = self.audio.in_flight.load(Ordering::Relaxed);
        let playing      = self.audio.playing.load(Ordering::Relaxed);
        let speed        = self.audio.speed_load();

        // ── Smooth, latency-compensated playhead ──────────────────────────────
        // `position` is the decoder's cursor: it advances in BLOCK_FRAMES steps
        // on a thread whose wake-up is scheduler-dependent.  Sampling it once
        // per frame makes the waveform freeze for a frame then lurch several
        // blocks — measured at 37% of frames showing zero movement, with jumps
        // quantised to multiples of 11.6 ms.  The shader interpolates between
        // columns perfectly well; the input was the staircase.
        //
        // So free-run a local playhead at the true playback rate and phase-lock
        // it to the decoder, correcting a fraction of the error each frame.
        // Motion becomes continuous and the audio thread only has to supply a
        // reference, not a per-frame value.
        //
        // `in_flight` is what has been decoded but is still queued in the ring
        // buffer and stretcher, so subtracting it puts the playhead on what the
        // listener actually hears rather than ~93 ms ahead of it.
        let sr_ch  = self.audio.sample_rate as f64 * self.audio.channels as f64;
        // Audible position.  Inside an active loop the processor's cursor has
        // already wrapped while the loop's tail is still in flight, so walk the
        // in-flight distance back MODULO the loop — otherwise the estimate lands
        // before loop_start and the playhead lurches.
        let loop_active = self.audio.loop_active.load(Ordering::Relaxed);
        let (ls, le) = (self.audio.loop_start.load(Ordering::Relaxed), self.audio.loop_end.load(Ordering::Relaxed));
        let heard = self.heard_pos(raw_pos, in_flight);
        // The audible wrap (end → start) is an EXPECTED backward jump: snap the
        // playhead to it instead of riding it out as a transient.
        let wrapped = loop_active && le > ls && (self.smoothed_pos - heard) > (le - ls) as f64 * 0.5;

        // A far-off reference is almost always a transient: `in_flight` is
        // sampled at decode-block boundaries and spikes for a frame whenever the
        // audio-proc thread wakes late, which momentarily craters
        // `heard = raw_pos - in_flight`.  Chasing that single sample is the
        // visible periodic "jump".  Genuine seeks don't come through here — they
        // reset smoothed_pos directly in seek_to — so the only thing this snap
        // ever follows is an unexpected jump we do NOT want on screen.  Require
        // the deviation to persist for a few frames before believing it; a
        // one-frame spike is ignored and the free-run carries through it.
        let far_off = (heard - self.smoothed_pos).abs() > sr_ch * 0.5;
        if far_off { self.resync_frames += 1; } else { self.resync_frames = 0; }
        if self.smoothed_pos <= 0.0 || self.resync_frames >= 4 || wrapped {
            // First frame, or a sustained desync — snap and reset the filter.
            self.smoothed_pos  = heard;
            self.resync_frames = 0;
        } else if far_off {
            // Transient outlier: hold the free-run, don't poison the reference.
            let period  = self.refresh_interval.as_secs_f64();
            let periods = (frame_dt.as_secs_f64() / period).round().max(1.0);
            if playing {
                self.smoothed_pos += periods * period * sr_ch * speed as f64;
                self.smoothed_pos  = self.smoothed_pos.max(self.prev_pos as f64);
            }
        } else {
            // The phase-lock only runs while PLAYING.  When paused the audio is
            // silent (the cpal callback fills zeros without draining the ring),
            // so the playhead must simply hold where it stopped — running the
            // low-pass + pull while paused made it ease toward the reference for
            // ~1–2 s after STOP, the visible "drift".  While paused, smoothed_pos
            // holds its value (and is moved directly by seek_to for scrub/cue).
            // A proper spin-down (vinyl brake) replaces the hold later — see
            // docs/design/varispeed-engine.md.
            if playing {
                // Free-run at the true playback rate.  Advance by whole display
                // periods, not measured wall-clock: each frame is shown for an
                // integer number of refreshes and the CPU-side frame_dt carries
                // ±2 ms of wake-up slop.  This is the velocity model.
                let period  = self.refresh_interval.as_secs_f64();
                let periods = (frame_dt.as_secs_f64() / period).round().max(1.0);
                self.smoothed_pos += periods * period * sr_ch * speed as f64;

                // Phase-correct toward the FRESH heard position.  The free-run
                // above already supplies the velocity, so this pull only has to
                // null a constant phase offset — which means it has *zero*
                // steady-state lag on the moving playhead.  (The old code pulled
                // toward a 0.05-LPF of `heard`, τ≈0.33 s, which dragged the whole
                // playhead ~0.33 s behind the audio — the perceptible beat-counter
                // delay.)  The low gain still averages `heard`'s ±35 ms block
                // jitter (0.08·35 ≈ 3 ms, sub-pixel) without adding lag, because
                // the averaging is of the *offset*, not the position.
                self.smoothed_pos += (heard - self.smoothed_pos) * 0.08;

                // Never run backwards during playback: a stall reads as a hitch,
                // a reversal as a glitch (worse).
                self.smoothed_pos = self.smoothed_pos.max(self.prev_pos as f64);
            }
        }
        // ── End of track ──────────────────────────────────────────────────────
        // The decoder pins at the end and the ring buffer drains, so the last
        // sample becomes audible; without this the playhead free-runs past the
        // end into blank forever (it is clamped monotonic and cannot return),
        // which reads as the deck "stuck" and still playing.  Stop and pin at
        // the end, as a CDJ does in SINGLE mode.
        let total = self.audio.len() as f64;
        let decoded_to_end = raw_pos >= self.audio.len() as u64;
        let heard_to_end   = heard >= total - sr_ch * 0.05;   // within ~50 ms of the end
        if decoded_to_end && heard_to_end {
            self.smoothed_pos = total;
            if playing {
                self.audio.playing.store(false, Ordering::Relaxed);
                log::info!("end of track — stopped");
            }
        } else {
            self.smoothed_pos = self.smoothed_pos.min(total);   // never overshoot the end
        }

        let pos = self.smoothed_pos.max(0.0) as u64;

        // Scroll-smoothness instrument: audio time advanced per frame should
        // track wall-clock time per frame.  Departure from ratio 1.0 is judder.
        if log::log_enabled!(log::Level::Debug) && self.prev_pos != 0 {
            let d_audio_ms = (pos as f64 - self.prev_pos as f64) / sr_ch * 1000.0;
            let d_wall_ms  = frame_dt.as_secs_f64() * 1000.0;
            log::debug!(
                "frame: dt {:5.2}ms  audio {:6.2}ms  ratio {:5.2}  lag {:5.1}ms",
                d_wall_ms, d_audio_ms,
                if d_wall_ms > 0.0 { d_audio_ms / d_wall_ms } else { 0.0 },
                in_flight as f64 / sr_ch * 1000.0,
            );
        }
        self.prev_pos = pos;
        let fader_speed  = f32::from_bits(self.fader_speed.load(Ordering::Relaxed));
        let mut beat2_bpm    = f32::from_bits(self.beat2_bpm.load(Ordering::Relaxed));
        let mut beat2_player = self.beat2_player.load(Ordering::Relaxed);
        let mut beat2_bib_v  = self.beat2_bib.load(Ordering::Relaxed) as u8;

        // The peer on the top row must still be there: status arrives every
        // 200 ms even from a paused deck, so PEER_GONE_MS of silence on both
        // ports means it left (sleep, unplugged, app closed).  Drop the row
        // rather than free-run it at its last tempo forever.
        const PEER_GONE_MS: u64 = 3000;
        let now_ms  = self.link.now_ms();
        let seen_ms = self.link.beat2_seen_ms.load(Ordering::Relaxed);
        if beat2_player > 0 && seen_ms > 0 && now_ms.saturating_sub(seen_ms) > PEER_GONE_MS {
            log::info!("ProDJ: player {beat2_player} silent for {}s — dropping its beat row", PEER_GONE_MS / 1000);
            self.beat2_player.store(0, Ordering::Relaxed);
            self.beat2_bpm.store(0.0f32.to_bits(), Ordering::Relaxed);
            self.beat2_bib.store(0, Ordering::Relaxed);
            self.link.beat2_beat_ms.store(0, Ordering::Relaxed);
            beat2_player = 0; beat2_bpm = 0.0; beat2_bib_v = 0;
        }

        // Log when beat2_bpm changes (confirms ProDJ data is reaching the renderer).
        if (beat2_bpm - self.prev_beat2_bpm).abs() > 0.01 {
            log::info!("render: beat2_bpm updated {:.2} → {:.2}", self.prev_beat2_bpm, beat2_bpm);
            self.prev_beat2_bpm = beat2_bpm;
        }

        // Phase of the peer's row: a phase-locked free-run (see PeerPhase).
        let beat_ms = self.link.beat2_beat_ms.load(Ordering::Relaxed);
        let peer_playing = self.link.beat2_playing.load(Ordering::Relaxed);
        let beat2_bib_raw = beat2_bib_v;
        let (beat2_phase_beats, bib_drawn) = self.beat2_phase.advance(now_ms, beat_ms, beat2_bpm, beat2_bib_v, peer_playing, frame_dt.as_secs_f64());
        let beat2_bib_v = bib_drawn;

        // ── GROOVE's clock ────────────────────────────────────────────────────
        // Every frame, whichever page shows: lock the X-PAD / SAMPLER beat to
        // the Link master's beat packets, else to this deck's audible beat.
        // The deck only counts while it plays straight through: a deck loop,
        // a held cue or a jog nudge moves its bar phase, and the loops must
        // not jump with it (the clock free-runs meanwhile).
        {
            let master_p = self.link.master_player.load(Ordering::Relaxed);
            let we_master = self.link.master.load(Ordering::Relaxed);
            let link = (beat2_bpm > 0.0 && beat_ms > 0 && beat2_player > 0).then(|| groove::clock::LinkBeat {
                player:  beat2_player as u8,
                bpm:     beat2_bpm,
                at:      self.link.epoch + Duration::from_millis(beat_ms),
                bib:     beat2_bib_raw,
                playing: peer_playing,
                master:  !we_master && master_p != 0 && master_p == beat2_player,
            });
            let ch = self.audio.channels.max(1) as u64;
            let straight = playing && !loop_active && self.slip_hold.is_none() && self.jog_until.is_none() && !self.transport.preview;
            let deck = if straight { self.beat_grid.as_ref() } else { None }
                .filter(|g| g.bpm > 0.0)
                .map(|g| groove::clock::DeckBeat {
                    bpm:  g.bpm * speed as f64,
                    beat: g.beat_at_sample(pos / ch, self.audio.sample_rate) + g.downbeat_offset as f64,
                });
            self.groove.tick(&groove::clock::Inputs { now: Instant::now(), link, deck });
        }

        let flags = UiFlags {
            key_lock: self.key_lock, jog_vinyl: self.settings.jog_vinyl, remain_mode: self.remain_mode, auto_cue: self.auto_cue, slip: self.slip,
            sync: self.link.sync.load(Ordering::Relaxed), master: self.link.master.load(Ordering::Relaxed), zoom_grid_mode: self.zoom_grid_mode,
            grid_edited: self.grids.get(&self.path.to_string_lossy()).is_some(),
            cue_set: self.cue_set,
            sync_offset: f32::from_bits(self.link.sync_offset.load(Ordering::Relaxed)),
            source_link: self.browser.on_link(), phase_ticks_view: self.phase_ticks_view,
            linked: beat2_player > 0,
            // Master indicator (phase-ticks view): the real XDJ shows a flat
            // line (no number) when THIS deck is master, and another deck's
            // number only when following that deck.  So report 0 (→ "-") when we
            // hold master, else the tracked master player (also 0 → "-" if none).
            // No beat2_player fallback — that wrongly named the last-seen deck
            // (the XDJ) as master whenever master_player was 0.
            master_player: if self.link.master.load(Ordering::Relaxed) {
                0
            } else {
                self.link.master_player.load(Ordering::Relaxed) as u8
            },
            player: self.link.player(),
            cue_point: self.transport.cue_point,
            hot_cues: self.hot_cues, hot_rgb: self.cue_looks.hot_rgb(), perform_mode: self.perform_mode, perform_bank: self.perform_bank, perform_delete: self.perform_delete,
            loop_active: self.audio.loop_active.load(Ordering::Relaxed),
            loop_start: self.audio.loop_start.load(Ordering::Relaxed),
            loop_end: self.audio.loop_end.load(Ordering::Relaxed),
            loop_beats: self.loop_beats,
            tempo_range: self.settings.tempo_range, quantize: self.settings.quantize,
            slip_shadow,
        };
        let _t_snap = Instant::now();
        let ip_line = if self.screen_mode == ScreenMode::Menu { Self::ip_line(&mut self.ip_cache, &self.link) } else { String::new() };
        let mut snap = make_snapshot(&self.path, self.beat_grid.as_ref(), &self.memory_cues, &self.track_tags, &self.audio, flags, pos, playing, speed, fader_speed, beat2_bpm, beat2_phase_beats, beat2_bib_v);
        snap.cols_visible = Self::cols_for(self.settings.skin, self.zoom_level);
        snap.phrases      = &self.phrases;
        snap.divisions    = self.settings.divisions;
        if self.screen_mode == ScreenMode::Info {
            snap.link_addr  = self.link.own_addr.lock().map(|a| a.clone()).unwrap_or_default();
            snap.link_peers = self.link.peers_summary();
        }
        snap.ip_line = ip_line;
        snap.loading = self.loading.as_deref();
        Self::fill_waves(&mut snap, &self.waveform, &self.link, &self.remote, self.browser.db_handle(), &self.egui_ctx, self.screen_mode == ScreenMode::Info);
        snap.notice = self.notice.as_ref().filter(|(_, until)| Instant::now() < *until).map(|(m, _)| m.as_str());
        snap.stems = self.stems_view();
        if self.indicators.cdj.active() { Self::feed_cdj(&self.indicators.cdj, &self.waveform, &snap); }
        perf_accum("make_snapshot", _t_snap.elapsed());

        // Screen layout in logical points; the shader gets its two rects in pixels.
        let host = self.host.as_mut().expect("checked above");
        let ppp  = host.scale_factor();
        let (size_w, size_h) = host.size_px();
        let win  = egui::Rect::from_min_size(egui::Pos2::ZERO,
                       egui::Vec2::new(size_w as f32 / ppp, size_h as f32 / ppp));
        // Faceplate renders the screen into a sub-rect of the deck body; with
        // --faceplate off we fill the whole window, screen-only.
        // The faceplate's control fractions are measured off the deck photo, so
        // the layout needs a rect with the deck's proportions — but NOT the photo
        // itself, which is optional (not redistributable, so usually absent).
        // Deriving the rect from a fixed aspect when there is no photo keeps the
        // faceplate usable: the screen stays correctly proportioned inside the
        // window instead of stretching to it, and the transport stays reachable.
        // A phone (or a phone-sized window) gets the two-page layout instead
        // of any faceplate: the LCD page or the controls page.
        let phone = self.phone || (cfg!(any(target_os = "ios", target_os = "android")) && win.width().min(win.height()) < 600.0);
        self.settings.phone = phone;   // the CDJ-3000 screen is not offered on a phone yet
        let insets = host.insets(ppp, win);
        // GROOVE's tab bar takes a strip off the top and the deck lays out in
        // the rest; `full_win` stays the whole view (egui's screen, the
        // unit's LCD touches).  A GROOVE page replaces the deck's drawing (the
        // deck keeps playing) over the same area.
        let full_win = win;
        let side = if phone { (insets.0, insets.2) } else { (0.0, 0.0) };
        let tab_rect = self.groove_tabs.then(|| egui::Rect::from_min_max(
            egui::pos2(win.min.x + side.0, win.min.y), egui::pos2(win.max.x - side.1, win.min.y + groove::TAB_H)));
        let win = match tab_rect { Some(t) => egui::Rect::from_min_max(egui::pos2(win.min.x, t.max.y), win.max), None => win };
        let groove_tab = self.groove.tab;
        let on_deck = self.cdj && groove_tab == groove::Tab::Deck;
        let groove_rect = egui::Rect::from_min_max(egui::pos2(win.min.x + side.0, win.min.y),
            egui::pos2(win.max.x - side.1, win.max.y - if phone { insets.3 } else { 0.0 }));
        let phone_layout = phone.then(|| if self.phone_controls {
            let (f, strip) = screen::phone_controls_layout(win, insets);
            screen::PhoneLayout::Controls(f, strip)
        } else {
            screen::PhoneLayout::Screen(screen::phone_screen_layout(win, insets).1)
        });
        let chrome = !phone && (self.faceplate || self.portrait);
        let base = chrome.then(|| {
            if self.portrait {
                // Portrait chrome is synthesised (no fixed-aspect photo body to
                // preserve), so it should fill the whole screen.  On iOS the
                // window already IS the iPad — use it directly; fit_contain would
                // leave a thin letterbox border whenever the device aspect isn't
                // exactly PORTRAIT_ASPECT.  On desktop, letterbox to the iPad
                // aspect so the preview stays true to the device.
                if cfg!(any(target_os = "ios", target_os = "android")) { win } else { fit_contain(screen::PORTRAIT_ASPECT, win) }
            } else {
                fit_contain(screen::FACE_ASPECT, win)
            }
        });
        // CDJ-3000 skin: the unit's 16:9 screen with its own faceplate. Where
        // the XDJ draws its deck (iPad, --faceplate) that is the CDJ's whole
        // top panel; screen-only, the key columns either side of the screen.
        // A phone keeps the XDJ pages.
        let cdj = self.settings.skin == settings::Skin::Cdj3000 && !phone;
        // On the unit itself (OPENDECK_SUBUCOM: the real panel is attached)
        // the window is the 1280 x 720 LCD and nothing else.
        let cdj_face = cdj.then(|| {
            if cdjface::bare_screen() {
                (fit_contain(cdjface::SCREEN_ASPECT, win), None)
            } else if chrome {
                let b = if cfg!(any(target_os = "ios", target_os = "android")) { win } else { fit_contain(cdjface::DECK_ASPECT, win) };
                let (s, f) = cdjface::deck_layout(b);
                (s, Some(f))
            } else {
                let (s, f) = if cdjface::top_keys() { cdjface::top_layout(fit_contain(cdjface::TOP_ASPECT, win)) }
                             else { cdjface::side_layout(fit_contain(cdjface::SIDE_ASPECT, win)) };
                (s, Some(f))
            }
        });
        let base = if cdj { None } else { base };
        let (screen_rect, face) = match base {
            Some(b) => {
                let (s, f) = if self.portrait { screen::portrait_layout(b) } else { screen::faceplate_layout(b) };
                (s, Some(f))
            }
            None if phone => (screen::phone_screen_layout(win, insets).0, None),
            None if cdj => (cdj_face.as_ref().expect("cdj").0, None),
            None => (win, None),
        };
        let lay  = screen::layout(screen_rect);
        if cdj && self.frame_count == 0 { cdj3000::panel_from_env(&self.egui_ctx); }
        // A touch panel or GRID ADJUST's key row shrinks the waveform field.
        let lay3k = cdj.then(|| cdj3000::layout(screen_rect,
            cdj3000::panel(&self.egui_ctx) != cdj3000::Panel::None || self.zoom_grid_mode));
        let px   = |r: egui::Rect| [r.min.x * ppp, r.min.y * ppp, r.width() * ppp, r.height() * ppp];
        let perform = self.screen_mode == ScreenMode::Perform;
        // PERFORM shrinks the enlarged waveform to a strip above the pads.
        // The phone's controls page has no LCD: the shader gets empty rects.
        let none = egui::Rect::NOTHING;
        let (wave_rect, over_rect) = if let Some(l) = &lay3k {
            // INFO covers the waveform field; the lists also move the overview
            // into their status strip.
            match self.screen_mode {
                ScreenMode::Browse | ScreenMode::TagList | ScreenMode::Menu | ScreenMode::Source => (none, l.strip_overview),
                ScreenMode::Info => (none, l.overview),
                _ => (l.wave, l.overview),
            }
        } else {
            let wave = if phone && self.phone_controls { none } else if perform { screen::perform_layout(screen_rect).wave } else { lay.wave };
            (wave, if phone && self.phone_controls { none } else { lay.overview })
        };
        // A GROOVE page covers the deck: no waveforms under it.
        let (wave_rect, over_rect) = if on_deck { (wave_rect, over_rect) } else { (none, none) };
        let vp   = renderer::Viewports { wave: px(wave_rect), overview: px(over_rect), dim_played: self.remain_mode, cdj: lay3k.is_some(), light: self.settings.light };

        // Build egui overlay.
        let mut raw = host.take_egui_input();
        // egui-winit sizes its screen rect from `inner_size`, which on iOS is
        // the safe area; hit-testing must cover the whole view like the layout.
        if cfg!(any(target_os = "ios", target_os = "android")) { raw.screen_rect = Some(full_win); }
        // The unit's touch panel: the whole window is its LCD.
        for (fx, fy, down) in self.panel_touch.drain(..) {
            let pos = full_win.min + egui::vec2(fx * full_win.width(), fy * full_win.height());
            raw.events.push(egui::Event::PointerMoved(pos));
            if down {
                // A drag is moves after one press.
                if !self.panel_touch_down {
                    raw.events.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() });
                }
            } else {
                raw.events.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() });
                raw.events.push(egui::Event::PointerGone);
            }
            self.panel_touch_down = down;
        }
        let mut touch = Vec::new();
        let _t_run = Instant::now();
        cdj3000::set_source_badge(self.browser.source_badge(), self.browser.source_kind());
        {
            let (kind, badge) = self.loaded.as_ref().map_or((browser::SourceTile::None, None), |l| self.browser.load_tile(l));
            cdj3000::set_loaded_tile(badge, kind);
        }
        let view = match self.screen_mode {
            ScreenMode::Playback => screen::ScreenView::Playback,
            ScreenMode::Browse   => screen::ScreenView::Browse(&self.browser),
            ScreenMode::Info     => screen::ScreenView::Info,
            ScreenMode::Perform  => screen::ScreenView::Perform,
            ScreenMode::TagList  => screen::ScreenView::TagList,
            ScreenMode::Menu     => screen::ScreenView::Menu(&self.settings, self.menu_cursor, self.about),
            // The XDJ has no SOURCE screen (its source keys sit in BROWSE).
            ScreenMode::Source if !cdj => screen::ScreenView::Browse(&self.browser),
            ScreenMode::Source   => screen::ScreenView::Source(&self.browser, self.source_cursor, self.loaded.as_ref()),
            ScreenMode::History  => screen::ScreenView::History(&self.history, self.history_cursor),
        };
        if self.indicators.panel.active() {
            self.indicators.panel.publish(surface::subucom::mosi_frame(&snap, &view, self.transport.cued, surface::blink_phase()));
        }
        if let Some(path) = self.script_lamps.take() {
            let report = cdjface::lamp_report(&snap, &view, false);
            if let Err(e) = std::fs::write(&path, report) { log::warn!("script: lamps {path}: {e}"); }
        }
        let face_ref = face.as_ref();
        let phone_ref = phone_layout.as_ref();
        let chrome = &mut self.chrome;
        // CAPTURE on the SAMPLER page copies the deck's active loop.
        let deck_info = (self.cdj && groove_tab == groove::Tab::Sampler).then(|| groove::DeckInfo {
            track:       self.audio.current(),
            ch:          self.audio.channels as usize,
            sr:          self.audio.sample_rate,
            loop_region: self.audio.loop_active.load(Ordering::Relaxed).then(|| (
                self.audio.loop_start.load(Ordering::Relaxed), self.audio.loop_end.load(Ordering::Relaxed))),
            loop_beats:  self.loop_beats,
            grid_bpm:    self.beat_grid.as_ref().map(|g| g.bpm),
            title:       self.track_tags.title.clone()
                .unwrap_or_else(|| self.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "DECK".into())),
            dir:         self.path.parent().filter(|d| !d.as_os_str().is_empty()).map(|d| d.to_path_buf()),
        });
        let groove = &mut self.groove;
        let mut output = self.egui_ctx.run(raw, |ctx| {
            if on_deck {
                match &lay3k {
                    Some(l) => cdj3000::draw(ctx, &snap, l, &view, &self.tag_list, cdj_face.as_ref().and_then(|(_, f)| f.as_ref()), chrome, &mut touch),
                    None => screen::draw(ctx, &snap, &lay, view, &self.tag_list, face_ref, phone_ref, chrome, &mut touch),
                }
            } else {
                egui::CentralPanel::default().frame(egui::Frame::none())
                    .show(ctx, |ui| groove.page(ui, groove_rect, deck_info.as_ref()));
            }
            if let Some(tr) = tab_rect {
                egui::Area::new(egui::Id::new("groove-tab-bar")).order(egui::Order::Foreground).fixed_pos(tr.min)
                    .show(ctx, |ui| groove.tab_bar(ui, tr));
            }
        });
        perf_accum("egui_run", _t_run.elapsed());
        // LIGHT MODE: mirror the screen's lightness (the shader does the
        // waveforms).  The phone's controls page has no LCD.
        if on_deck && self.settings.light && !(phone && self.phone_controls) {
            let _t = Instant::now();
            theme::lighten(&mut output.shapes, lay3k.as_ref().map_or(lay.screen, |l| l.screen));
            perf_accum("lighten", _t.elapsed());
        }
        drop(snap);

        // ── Idle pacing decision for the next frame ──────────────────────────
        // Full rate while anything moves: audio, a load in flight, a CUE
        // preview, input in the last second, or egui asking to animate.
        let input_now = self.egui_ctx.input(|i| i.pointer.any_down() || !i.events.is_empty());
        if input_now { self.last_input = frame_start; }
        let egui_animating = output.viewport_output.values().any(|v| v.repaint_delay.is_zero());
        self.full_rate = self.idle_fps.is_none()
            || self.frame_count < 120
            || self.audio.playing.load(Ordering::Relaxed)
            || self.loading.is_some()
            || self.transport.preview
            || egui_animating
            || self.browser.db_pending()
            || self.groove.wants_full_rate()
            || frame_start.duration_since(self.last_input) < Duration::from_secs(1);
        // Hold the screen awake only while the deck is in use: playing, loading,
        // or touched in the last AWAKE_IDLE.  An idle deck on the desk then lets
        // iOS dim and lock the iPad (a lit screen at full brightness is most of
        // the battery drain and heat of an app sitting idle).  GROOVE playing
        // loops or rolls counts as in use.
        let awake = self.audio.playing.load(Ordering::Relaxed) || self.loading.is_some() || self.groove.busy()
            || frame_start.duration_since(self.last_input) < AWAKE_IDLE;
        if awake != self.keep_awake {
            self.keep_awake = awake;
            set_idle_timer_disabled(awake);
        }
        // The phone's two-finger page swipe is the deck's; on a GROOVE page
        // two fingers are a pad and the ROLL strip.
        if phone && on_deck { self.phone_swipe(&mut touch); }
        self.events.append(&mut touch);
        let mut pending = std::mem::take(&mut self.events);
        pending.extend(self.event_rx.try_iter());
        // Without the CDJ player nothing may drive the hidden deck.
        if self.cdj {
            for ev in pending {
                self.apply(ev);
            }
        }
        if !self.panel_held.is_empty() { self.panel_scan(); }
        self.poll_fetch();
        // The track given at launch never went through a LOAD: look for its
        // stems once, on the first frame.
        if self.frame_count == 1 && self.loading.is_none() {
            let track = self.audio.current();
            if !track.is_empty() { self.start_stems(&track, self.audio.channels as usize); }
        }
        self.poll_stems();
        self.sync_stem_wave();
        self.poll_media();
        if self.screen_mode == ScreenMode::Browse { self.browser.prefetch_meta(); }
        self.jog_idle();

        let platform_output = std::mem::take(&mut output.platform_output);
        let slip_shadow = self.slip_shadow().map(|v| v as u64);
        let stems_view = self.stems_view();
        let (renderer, host) = match (self.renderer.as_mut(), self.host.as_mut()) {
            (Some(r), Some(h)) => (r, h),
            _ => return,
        };
        host.handle_platform_output(platform_output);
        let flags = UiFlags {
            key_lock: self.key_lock, jog_vinyl: self.settings.jog_vinyl, remain_mode: self.remain_mode, auto_cue: self.auto_cue, slip: self.slip,
            sync: self.link.sync.load(Ordering::Relaxed), master: self.link.master.load(Ordering::Relaxed), zoom_grid_mode: self.zoom_grid_mode,
            grid_edited: self.grids.get(&self.path.to_string_lossy()).is_some(),
            cue_set: self.cue_set,
            sync_offset: f32::from_bits(self.link.sync_offset.load(Ordering::Relaxed)),
            source_link: self.browser.on_link(), phase_ticks_view: self.phase_ticks_view,
            linked: beat2_player > 0,
            // Master indicator (phase-ticks view): the real XDJ shows a flat
            // line (no number) when THIS deck is master, and another deck's
            // number only when following that deck.  So report 0 (→ "-") when we
            // hold master, else the tracked master player (also 0 → "-" if none).
            // No beat2_player fallback — that wrongly named the last-seen deck
            // (the XDJ) as master whenever master_player was 0.
            master_player: if self.link.master.load(Ordering::Relaxed) {
                0
            } else {
                self.link.master_player.load(Ordering::Relaxed) as u8
            },
            player: self.link.player(),
            cue_point: self.transport.cue_point,
            hot_cues: self.hot_cues, hot_rgb: self.cue_looks.hot_rgb(), perform_mode: self.perform_mode, perform_bank: self.perform_bank, perform_delete: self.perform_delete,
            loop_active: self.audio.loop_active.load(Ordering::Relaxed),
            loop_start: self.audio.loop_start.load(Ordering::Relaxed),
            loop_end: self.audio.loop_end.load(Ordering::Relaxed),
            loop_beats: self.loop_beats,
            tempo_range: self.settings.tempo_range, quantize: self.settings.quantize,
            slip_shadow,
        };
        self.indicators.store(surface_bits(&flags, playing, self.transport.cued));
        let ip_line = if self.screen_mode == ScreenMode::Menu { Self::ip_line(&mut self.ip_cache, &self.link) } else { String::new() };
        let mut snap = make_snapshot(&self.path, self.beat_grid.as_ref(), &self.memory_cues, &self.track_tags, &self.audio, flags, pos, playing, speed, fader_speed, beat2_bpm, beat2_phase_beats, beat2_bib_v);
        snap.cols_visible = Self::cols_for(self.settings.skin, self.zoom_level);
        snap.phrases      = &self.phrases;
        snap.divisions    = self.settings.divisions;
        if self.screen_mode == ScreenMode::Info {
            snap.link_addr  = self.link.own_addr.lock().map(|a| a.clone()).unwrap_or_default();
            snap.link_peers = self.link.peers_summary();
        }
        snap.ip_line = ip_line;
        snap.loading = self.loading.as_deref();
        Self::fill_waves(&mut snap, &self.waveform, &self.link, &self.remote, self.browser.db_handle(), &self.egui_ctx, self.screen_mode == ScreenMode::Info);
        snap.notice = self.notice.as_ref().filter(|(_, until)| Instant::now() < *until).map(|(m, _)| m.as_str());
        snap.stems = stems_view;
        if self.indicators.cdj.active() { Self::feed_cdj(&self.indicators.cdj, &self.waveform, &snap); }

        // Dev: OPENDECK_SCREENSHOT=path captures frame 90 (or
        // OPENDECK_SCREENSHOT_FRAME=n) and exits.
        self.frame_count += 1;
        if let Some(path) = self.script_shot.take() { renderer.request_capture(path.into()); }
        if self.frame_count == std::env::var("OPENDECK_SCREENSHOT_FRAME").ok().and_then(|v| v.parse().ok()).unwrap_or(90) {
            if let Ok(path) = std::env::var("OPENDECK_SCREENSHOT") {
                renderer.request_capture(path.into());
                self.exit_after_capture = true;
            }
        }
        let _t_render = Instant::now();
        renderer.set_cols_visible(snap.cols_visible);
        renderer.render(&snap, &vp, &self.egui_ctx, output);
        perf_accum("render_call", _t_render.elapsed());
        let total = frame_start.elapsed();
        self.last_frame_total = total;   // fed to next frame's spike detector
        perf_accum("FRAME_TOTAL", total);
        perf_tick();

        // Heartbeat: measured frame rate and playhead, every ~5s at 60fps.  The
        // spike detector only fires on gaps, so a UI that has stopped entirely
        // produces no output at all — which is indistinguishable in a log from a
        // UI that is running fine.  This says which.
        if self.frame_count % 300 == 0 {
            let fps = 300.0 / self.fps_window.elapsed().as_secs_f64();
            self.fps_window = Instant::now();
            log::info!(
                "frames: {} @ {:.1} fps, playhead {:.2}s, {} spikes",
                self.frame_count, fps, pos as f64 / sr_ch, self.frame_spikes,
            );
        }
    }
}

/// Keep the iPad screen awake while the deck is in the foreground — a locked
/// screen means no touch control, so DJ apps disable auto-lock while active.
/// iOS resets `idleTimerDisabled` to false on backgrounding, so we re-assert it
/// on every foreground.  Implemented in ios/freedj/main.m; a no-op elsewhere.
#[cfg(target_os = "ios")]
extern "C" {
    fn freedj_set_idle_timer_disabled(disabled: bool);
    fn freedj_is_phone() -> bool;
    fn freedj_memory_warnings() -> i32;
}

/// iOS memory warnings so far (ios/freedj/main.m counts them); 0 elsewhere.
fn memory_warnings() -> i32 {
    #[cfg(target_os = "ios")] { return unsafe { freedj_memory_warnings() }; }
    #[allow(unreachable_code)] 0
}
/// How long an idle deck (not playing, untouched) keeps the iPad awake.
const AWAKE_IDLE: Duration = Duration::from_secs(300);
fn set_idle_timer_disabled(disabled: bool) {
    #[cfg(target_os = "ios")]
    unsafe { freedj_set_idle_timer_disabled(disabled); }
    #[cfg(not(target_os = "ios"))]
    let _ = disabled;
}

/// What a rekordbox ANLZ contributes to a load: the beat grid, the load cue
/// (its first memory point), every memory point, and hot cues A–H — all as
/// interleaved samples.
/// KEY SHIFT reaches an octave either way.
pub(crate) const KEY_SHIFT_MAX: i8 = 12;

struct AnlzLoad { grid: BeatGrid, cue: u64, memory_cues: Vec<u64>, hot_cues: [Option<u64>; 8], looks: CueLooks, phrases: Vec<phrases::PhraseSpan> }

/// A cue's colour and comment from rekordbox (see [`opendeck_rekordbox::RbCue`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CueLook {
    /// rekordbox's colour code: a hot cue's palette index, a memory cue's 1–8.
    code: u8,
    /// A hot cue's colour; None = the CDJ default (green).
    rgb: Option<(u8, u8, u8)>,
    comment: String,
}

impl CueLook {
    fn of(c: &opendeck_rekordbox::RbCue) -> CueLook {
        CueLook { code: c.color_code, rgb: c.rgb, comment: c.comment.clone() }
    }
}

/// The loaded track's cue looks: hot cues by slot, memory points by
/// position; and rekordbox's loops (a hot cue or memory point with an end).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CueLooks {
    hot: [CueLook; 8],
    memory: Vec<(u64, CueLook)>,
    /// A hot loop's end, by slot: the pad starts the loop, not just a jump.
    hot_loop_end: [Option<u64>; 8],
    /// Memory loops: (start, end).  CALL onto one sets it as the loop
    /// RELOOP enters.
    memory_loops: Vec<(u64, u64)>,
}

impl CueLooks {
    fn hot_rgb(&self) -> [Option<(u8, u8, u8)>; 8] { std::array::from_fn(|i| self.hot[i].rgb) }
    fn memory_at(&self, pos: u64) -> Option<&CueLook> { self.memory.iter().find(|(p, _)| *p == pos).map(|(_, l)| l) }
}

/// A track fetched over the network by a background thread, ready to decode.
/// The fetched audio: all of it, or a file still downloading that the decoder
/// reads as it arrives.
enum AudioSrc {
    Bytes(Vec<u8>),
    Stream(opendeck_decode::growing::Growing),
    /// Tests: any source (one that fails like a pulled stick).
    #[cfg(test)]
    Source(Box<dyn opendeck_decode::MediaSource>),
}
struct Fetched { name: String, path: String, audio: AudioSrc, grid: FetchedGrid, t0: Instant,
    /// The serving library's title, artist, … (a player's database knows them
    /// when the file's own tags are missing or unread).
    meta: Option<opendeck_dbserver::TrackMeta> }
/// `Anlz`: the `.DAT`, and the `.EXT` beside it when there is one (cue
/// colours and comments).
enum FetchedGrid { None, Anlz(Vec<u8>, Option<Vec<u8>>), Beats(Vec<opendeck_dbserver::GridBeat>, Vec<opendeck_dbserver::Cue>) }

/// Find a file a player's library names, over NFS.  The player's own export
/// (`want`, "/C/" for its USB) goes first, then every other export it
/// advertises; within one, a name that is not there is looked up again in the
/// directory's listing, ignoring case.  Every miss is logged with what the
/// directory holds, so a path the library names but the volume does not have
/// shows what is actually there.
fn nfs_resolve(nfs: &mut opendeck_nfs::Nfs, exports: &[Vec<u8>], want: &[u8], path: &str) -> Result<(opendeck_nfs::Fh, u32)> {
    let show = |e: &[u8]| String::from_utf16_lossy(&e.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>());
    log::info!("LINK nfs: exports {:?}, want {:?}", exports.iter().map(|e| show(e)).collect::<Vec<_>>(), show(want));
    let mut order: Vec<Vec<u8>> = exports.iter().filter(|e| e.as_slice() == want).cloned().collect();
    order.extend(exports.iter().filter(|e| e.as_slice() != want).cloned());
    if order.is_empty() { order.push(want.to_vec()); }
    let mut last = anyhow::anyhow!("no export to mount");
    for export in order {
        let name = show(&export);
        let root = match nfs.mount(&export) {
            Ok(r) => r,
            Err(e) => { log::info!("LINK nfs: mount {name:?}: {e:#}"); last = e; continue; }
        };
        let (mut fh, mut size) = (root, 0u32);
        let mut here = String::from("/");
        let mut ok = true;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            let found = match nfs.lookup(&fh, comp) {
                Ok(f) => Some(f),
                Err(e) => {
                    let entries = nfs.readdir(&fh).unwrap_or_default();
                    let alt = entries.iter().find(|d| d.name.to_lowercase() == comp.to_lowercase());
                    let sample: Vec<&str> = entries.iter().take(25).map(|d| d.name.as_str()).collect();
                    log::info!("LINK nfs: {name:?}: {comp:?} not in {here:?} ({e:#}); {} entries, first {sample:?}; case-insensitive match {:?}",
                               entries.len(), alt.map(|d| d.name.as_str()));
                    match alt { Some(d) => nfs.lookup(&fh, &d.name).ok(), None => { last = e; None } }
                }
            };
            match found {
                Some((f, sz)) => { fh = f; size = sz; here = format!("{}{comp}/", here); }
                None => { ok = false; break; }
            }
        }
        if ok { log::info!("LINK nfs: {path:?} found on export {name:?}"); return Ok((fh, size)); }
    }
    Err(last)
}

/// A linked player's stick: its rekordbox export, read over NFS once per
/// player, export and file size (a different stick, or the same one
/// re-exported, reads again).
type ExportCache = std::collections::HashMap<(std::net::Ipv4Addr, Vec<u8>), (u32, Arc<opendeck_rekordbox::RbExport>)>;
fn export_cache() -> &'static std::sync::Mutex<ExportCache> {
    static C: std::sync::OnceLock<std::sync::Mutex<ExportCache>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// A track's rekordbox analysis on a linked player's stick, over NFS: the
/// ANLZ `.DAT` and the `.EXT` beside it, found through the stick's
/// `export.pdb` by rekordbox ID.  `None` (logged) when the stick has no
/// export, the track no analysis, or a file can't be read: the load then
/// goes on with the dbserver's beat grid.
fn player_anlz(nfs: &mut opendeck_nfs::Nfs, exports: &[Vec<u8>], want: &[u8], ip: std::net::Ipv4Addr, id: u32) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let t0 = Instant::now();
    let read = |nfs: &mut opendeck_nfs::Nfs, path: &str| -> Result<(u32, Vec<u8>)> {
        let (fh, size) = nfs_resolve(nfs, exports, want, path)?;
        Ok((size, nfs.read_file(&fh, size)?))
    };
    let (_, pdb_size) = match nfs_resolve(nfs, exports, want, "PIONEER/rekordbox/export.pdb") {
        Ok(f) => f,
        Err(e) => { log::info!("LINK {ip}: no export.pdb for cues ({e:#})"); return None; }
    };
    let key = (ip, want.to_vec());
    let cached = export_cache().lock().ok()?.get(&key).filter(|(sz, _)| *sz == pdb_size).map(|(_, e)| Arc::clone(e));
    let export = match cached {
        Some(e) => e,
        None => {
            let (_, bytes) = read(nfs, "PIONEER/rekordbox/export.pdb").map_err(|e| log::info!("LINK {ip}: export.pdb: {e:#}")).ok()?;
            let e = Arc::new(opendeck_rekordbox::read_export_from(&mut std::io::Cursor::new(bytes), PathBuf::from(format!("link://{ip}")))
                .map_err(|e| log::info!("LINK {ip}: export.pdb: {e:#}")).ok()?);
            if let Ok(mut c) = export_cache().lock() { c.insert(key, (pdb_size, Arc::clone(&e))); }
            e
        }
    };
    let track = export.tracks.iter().find(|t| t.id == id)?;
    if track.analyze_rel.is_empty() { log::info!("LINK {ip}: track {id} has no rekordbox analysis"); return None; }
    let (_, dat) = read(nfs, &track.analyze_rel).map_err(|e| log::info!("LINK {ip}: ANLZ {}: {e:#}", track.analyze_rel)).ok()?;
    let ext_rel = std::path::Path::new(&track.analyze_rel).with_extension("EXT").to_string_lossy().into_owned();
    let ext = read(nfs, &ext_rel).ok().map(|(_, b)| b);
    log::info!("LINK {ip}: track {id}'s analysis over NFS: .DAT {} bytes, .EXT {} ({:.0} ms)",
               dat.len(), ext.as_ref().map_or("none".into(), |e| format!("{} bytes", e.len())), t0.elapsed().as_secs_f64() * 1e3);
    Some((dat, ext))
}

/// The deck facts a loader thread needs; captured before the thread starts.
#[derive(Clone)]
struct Prep {
    deck_sr: u32, deck_ch: u8, auto_cue: bool, auto_cue_level_db: f32,
    /// The Link media cache (`linkcache/` in the app data dir): a local load
    /// takes its grid from there when the media server already analysed the
    /// file, and writes there when it had to analyse, so no track is
    /// analysed twice between the deck and the served library.
    cache_dir: std::path::PathBuf,
    /// For the key thread to update the served row (None in tests).
    link: Option<Arc<prodj::LinkState>>,
    /// The deck's load counter and this load's number in it: a newer LOAD
    /// bumps the counter, and this one stops at its next stage instead of
    /// finishing work nobody will use (on a slow CPU, a few presses of LOAD
    /// stacked up whole decodes and slowed the one that counted).
    load_gen: Arc<AtomicU64>,
    gen: u64,
}

impl Prep {
    /// A newer LOAD has started: give up.
    fn check_current(&self) -> Result<()> {
        if self.load_gen.load(Ordering::Relaxed) != self.gen { bail!("superseded by a newer load"); }
        Ok(())
    }
}

/// A track ready to swap in: decoded at the deck rate, waveform built, grid
/// and cues resolved.  Everything here was produced off the UI thread.
struct Prepared {
    name: String, path: std::path::PathBuf, tags: opendeck_decode::TrackTags,
    samples: Arc<Vec<f32>>, ch: usize, waveform: WaveformCache,
    beat_grid: Option<BeatGrid>, cue_pt: u64, memory_cues: Vec<u64>, hot_cues: [Option<u64>; 8], looks: CueLooks,
    /// The stick's phrases, when the track came with rekordbox analysis.
    phrases: Vec<phrases::PhraseSpan>,
    grid_src: &'static str, t0: Instant,
    /// Still decoding: the expected length in samples (the rest arrives as
    /// [`Grow`]s).  0 = `samples` is the whole track.
    total: u64,
}

/// What a loader thread sends: the playable start of the track, longer
/// buffers as decoding goes on, or why it failed.
enum LoadMsg { Ready(Prepared), Grow(Grow), Failed(anyhow::Error) }
type LoadTx = mpsc::Sender<LoadMsg>;

/// More of a streaming track.  `samples` starts with everything sent
/// before.  The last one (`done`) is the whole track, with what needed it.
struct Grow {
    samples: Arc<Vec<f32>>,
    waveform: WaveformCache,
    done: bool,
    /// Detected once the whole track was in (no rekordbox or cached grid).
    grid: Option<BeatGrid>,
    /// A local file's analysis as we serve it (from the cache, or built from
    /// this load), for [`serve_loaded`].  Shared with the key-detection
    /// thread, which fills the key in when the file had no tag.
    link_analysis: Option<SharedAnalysis>,
}

/// Seconds decoded past the cue before the deck is playable.  Decoding runs
/// many times faster than real time, so PLAY never catches up with it.
const PLAYABLE_SECS: f64 = 4.0;
/// How far AUTO CUE looks for the first sound before the deck is playable
/// anyway (cue at 0).
const AUTO_CUE_MAX_SECS: f64 = 60.0;

impl Prep {
    /// Decode fetched bytes and stream them in (loader thread).
    fn complete(self, f: Fetched, tx: &LoadTx) -> Result<()> {
        let ext = f.path.rsplit('.').next();
        let mut dec = match f.audio {
            AudioSrc::Bytes(b) => opendeck_decode::SymphoniaDecoder::open_bytes(b, ext),
            AudioSrc::Stream(r) => opendeck_decode::SymphoniaDecoder::open_growing(r, ext),
            #[cfg(test)]
            AudioSrc::Source(r) => opendeck_decode::SymphoniaDecoder::open_source(r, ext),
        }.context("failed to open the fetched audio")?;
        // The file's own tags win; the library fills what they lack.
        if let Some(m) = f.meta {
            let t = dec.tags_mut();
            if t.title.is_none()  { t.title  = m.title; }
            if t.artist.is_none() { t.artist = m.artist; }
            if t.album.is_none()  { t.album  = m.album; }
            if t.genre.is_none()  { t.genre  = m.genre; }
            if t.key.is_none()    { t.key    = m.key; }
            if t.year.is_none()   { t.year   = m.year; }
            if t.comment.is_none() { t.comment = m.comment; }
            if t.bpm.is_none()    { t.bpm    = m.bpm; }
        }
        let ch = self.deck_ch;
        let grid_cue = match f.grid {
            FetchedGrid::None => None,
            FetchedGrid::Anlz(bytes, ext) => DeckApp::grid_from_anlz_bytes(&bytes, ext.as_deref(), self.deck_sr, ch),
            FetchedGrid::Beats(beats, cues) => DeckApp::grid_from_db(&beats, &cues, self.deck_sr, ch),
        };
        self.stream(f.name, std::path::PathBuf::from(&f.path), dec, grid_cue, f.t0, tx, None)
    }

    /// Decode a track as a CDJ plays one: the deck becomes playable once the
    /// audio a few seconds past the cue is in ([`LoadMsg::Ready`]), and the
    /// rest streams in behind it ([`LoadMsg::Grow`]).  Resampling to the
    /// deck rate and the waveform run piece by piece as the audio arrives.
    /// The cue comes from rekordbox (known before decoding) or AUTO CUE (the
    /// first sound).  Work that needs the whole track — a grid detection
    /// when there is no rekordbox or cached grid, the served analysis, key
    /// detection, stems — runs once it is all in.
    ///
    /// `local`: a local file, with its cached analysis if any; its analysis
    /// is built (or taken from the cache) and served over LINK.
    #[allow(clippy::too_many_arguments)]
    fn stream(&self, name: String, path: std::path::PathBuf, mut dec: opendeck_decode::SymphoniaDecoder,
              grid_cue: Option<AnlzLoad>, t0: Instant, tx: &LoadTx,
              local: Option<Option<opendeck_mediaserver::Analysis>>) -> Result<()> {
        use opendeck_types::Decoder;
        let (deck_sr, ch) = (self.deck_sr, self.deck_ch as usize);
        if ch != 2 { bail!("the deck runs {ch} channels; tracks are converted to stereo"); }
        let tags = dec.tags().clone();
        let header_sr = dec.sample_rate();
        let file_ch = dec.channels() as usize;
        // Expected length at the deck rate, from the container (exact for
        // most formats, an estimate for a VBR MP3 without a header).
        let total_hint = dec.total_frames().map(|f| (f as f64 * deck_sr as f64 / header_sr.max(1) as f64).round() as u64 * ch as u64).unwrap_or(0);
        let per_sec = (deck_sr as usize * ch) as f64;

        let (beat_grid, rb_cue, memory_cues, hot_cues, (looks, rb_phrases), grid_src) = match grid_cue {
            Some(AnlzLoad { grid, cue, memory_cues, hot_cues, looks, phrases }) => (Some(grid), cue, memory_cues, hot_cues, (looks, phrases), "rekordbox"),
            None => (None, 0, Vec::new(), [None; 8], (CueLooks::default(), Vec::new()), "freedj"),
        };
        let grid_src = match (&local, grid_src) { (Some(Some(_)), "rekordbox") => "cache", (_, g) => g };
        // AUTO CUE only when rekordbox gave no cue: then the first sound.
        let auto = self.auto_cue && rb_cue == 0;
        let mut cue_pt = rb_cue;
        let mut cue_found = !auto;

        let mut out: Vec<f32> = Vec::with_capacity(if total_hint > 0 { total_hint as usize + 4096 } else { per_sec as usize * 300 });
        let mut buf = vec![0f32; 4096 * file_ch.max(1)];
        let mut rs: Option<audio::StreamResampler> = None;
        let mut src_sr: Option<u32> = None;
        let mut wb = WaveformBuilder::new(deck_sr);
        let mut sent_ready = false;
        let mut next_grow = 0usize;
        // The waveform so far, padded with empty columns to the expected
        // length: the overview keeps its scale (playhead, cue, needle) and
        // fills in left to right as the track decodes.
        let total_cols = (total_hint as usize / ch) / opendeck_analysis::waveform::HOP_SIZE;
        let partial = |wb: &WaveformBuilder| {
            let mut w = wb.snapshot();
            if w.columns.len() < total_cols { w.columns.resize(total_cols, [0; 4]); }
            w
        };
        // Dev: OPENDECK_LOAD_DELAY_MS=n sleeps n ms per decoded packet, to
        // see and test a slow CPU's streaming load on a fast machine.
        let delay = std::env::var("OPENDECK_LOAD_DELAY_MS").ok().and_then(|v| v.parse::<u64>().ok()).map(Duration::from_millis);
        loop {
            self.check_current()?;
            if let Some(d) = delay { std::thread::sleep(d); }
            let n = dec.decode(&mut buf).map_err(|e| anyhow::anyhow!("decode: {e}"))?;
            let eof = n == 0;
            let piece = if !eof {
                let (stereo, _) = audio::to_stereo(buf[..n * file_ch].to_vec(), file_ch);
                if src_sr.is_none() {
                    // The packets' rate wins over the header's (audio::true_rate).
                    let r = audio::pick_rate(header_sr, dec.decoded_rate());
                    src_sr = Some(r);
                    if r != deck_sr { rs = Some(audio::StreamResampler::new(r, deck_sr, ch)?); }
                }
                match rs.as_mut() { Some(r) => r.push(&stereo)?, None => stereo }
            } else {
                match rs.as_mut() { Some(r) => r.finish()?, None => Vec::new() }
            };
            if !cue_found {
                let at = out.len();
                let f = first_sound(&piece, ch, self.auto_cue_level_db);
                if f > 0 || piece.first().is_some_and(|&x| x.abs() > 10f32.powf(self.auto_cue_level_db / 20.0)) {
                    cue_pt = at as u64 + f; cue_found = true;
                } else if eof || out.len() as f64 >= AUTO_CUE_MAX_SECS * per_sec {
                    cue_pt = 0; cue_found = true;
                }
            }
            wb.push(&piece);
            out.extend_from_slice(&piece);

            if !sent_ready && cue_found && (eof || out.len() as f64 >= cue_pt as f64 + PLAYABLE_SECS * per_sec) {
                let total = if eof { 0 } else { total_hint.max(out.len() as u64 + 1) };
                let p = Prepared {
                    name: name.clone(), path: path.clone(), tags: tags.clone(),
                    samples: Arc::new(out.clone()), ch, waveform: if eof { wb.snapshot() } else { partial(&wb) },
                    beat_grid: beat_grid.clone(), cue_pt, memory_cues: memory_cues.clone(), hot_cues, looks: looks.clone(),
                    phrases: rb_phrases.clone(), grid_src, t0, total,
                };
                log::info!("load: playable in {} ms ({:.1}s decoded)", t0.elapsed().as_millis(), out.len() as f64 / per_sec);
                if tx.send(LoadMsg::Ready(p)).is_err() { return Ok(()); }
                sent_ready = true;
                next_grow = out.len() * 4;
            } else if sent_ready && !eof && out.len() >= next_grow {
                // Geometric steps: each is a copy of everything so far, so
                // the copies add up to about a third of the track.
                let g = Grow { samples: Arc::new(out.clone()), waveform: partial(&wb), done: false, grid: None, link_analysis: None };
                if tx.send(LoadMsg::Grow(g)).is_err() { return Ok(()); }
                next_grow = out.len() * 4;
            }
            if eof { break; }
        }
        log::info!("load: decoded in {} ms ({:.1}s{})", t0.elapsed().as_millis(), out.len() as f64 / per_sec,
                   match src_sr { Some(r) if r != deck_sr => format!(", resampled from {r} Hz"), _ => String::new() });
        let waveform = wb.finish();

        // The whole track is in: what needed it.
        let grid = if beat_grid.is_none() {
            self.check_current()?;
            let stage = Instant::now();
            let mut ba = BeatAnalyzerImpl::new(deck_sr);
            ba.push(&out, deck_sr);
            let g = ba.beat_grid().map(|g| (*g).clone());
            log::info!("load: beat grid detected in {} ms", stage.elapsed().as_millis());
            g
        } else { None };
        let samples = Arc::new(out);
        let link_analysis = match local {
            None => None,
            Some(Some(cached)) => Some(Arc::new(Mutex::new(cached))),
            Some(None) => {
                let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let frames = (samples.len() / ch) as u64;
                let a = opendeck_mediaserver::Analysis::from_deck(&tags, beat_grid.as_ref().or(grid.as_ref()), &waveform, frames, deck_sr, bytes);
                let shared = Arc::new(Mutex::new(a));
                // Key detection (untagged files) runs off the load path, then
                // caches, and re-serves the row once the load has published it.
                let (samples, cache_dir, link, path, sh) = (Arc::clone(&samples), self.cache_dir.clone(), self.link.clone(), path.clone(), Arc::clone(&shared));
                std::thread::spawn(move || {
                    // Detect on a copy: the lock is held only to read and to
                    // write the key.  Holding it through the detection (a pass
                    // over the whole track, ~100 ms on a desktop) stalled the
                    // UI thread, which reads this record to serve it.
                    let mut a = sh.lock().unwrap().clone();
                    a.detect_key_if_missing(&samples, ch, deck_sr);
                    sh.lock().unwrap().key = a.key.clone();
                    if let Err(e) = opendeck_mediaserver::store_cached(&cache_dir, &path, &a) { log::info!("link cache: {e:#}"); }
                    if let Some(link) = link { refresh_served(&link, &path, &a); }
                });
                Some(shared)
            }
        };
        if !sent_ready {
            // Never playable early (an empty file): one message with it all.
            bail!("{name}: no audio decoded");
        }
        let _ = tx.send(LoadMsg::Grow(Grow { samples, waveform, done: true, grid, link_analysis }));
        Ok(())
    }
}

// ── Memory-point lookup ────────────────────────────────────────────────────────
// `cues` is sorted, interleaved sample indices.  `tol` is the match tolerance
// (a paused cue and an ms-quantised ANLZ point must count as the same point,
// and CALL must not re-select the point the deck is already sitting on).

/// Index of the memory point at `at` (within `tol`), for DELETE / dedupe.
fn memory_at(cues: &[u64], at: u64, tol: u64) -> Option<usize> {
    cues.iter().position(|&m| m.abs_diff(at) <= tol)
}
/// The first memory point strictly after `pos` (beyond `tol`) — CALL ▶.
fn memory_next(cues: &[u64], pos: u64, tol: u64) -> Option<u64> {
    cues.iter().find(|&&m| m > pos.saturating_add(tol)).copied()
}
/// The last memory point strictly before `pos` (beyond `tol`) — CALL ◀.
fn memory_prev(cues: &[u64], pos: u64, tol: u64) -> Option<u64> {
    cues.iter().rev().find(|&&m| m.saturating_add(tol) < pos).copied()
}

/// A window of `w`×`h` points scaled down (aspect kept) to fit 90 % of the
/// monitor, when it would not: the full deck is 1090 high and a 13" MacBook
/// has ~950 points.  Unchanged when it fits or the monitor is unknown.
fn fit_to_monitor(m: Option<winit::monitor::MonitorHandle>, w: f64, h: f64) -> (f64, f64) {
    let Some(m) = m else { return (w, h) };
    let size = m.size().to_logical::<f64>(m.scale_factor());
    let fit = (size.height * 0.9 / h).min(size.width * 0.9 / w).min(1.0);
    if fit < 1.0 { log::info!("window: {w}x{h} scaled to fit the {}x{} screen", size.width, size.height); }
    ((w * fit).round(), (h * fit).round())
}

/// Interleaved index of the first sample louder than `level_db` (the AUTO CUE
/// LEVEL menu setting, -36…-78 dB), frame-aligned — where AUTO CUE places the
/// cue on load.  0 if silent.
fn first_sound(samples: &[f32], ch: usize, level_db: f32) -> u64 {
    let thr = 10f32.powf(level_db / 20.0);
    match samples.iter().position(|&s| s.abs() > thr) {
        Some(i) => ((i / ch) * ch) as u64,
        None => 0,
    }
}

impl DeckApp {
    /// Close: the whole app, or (hosted beside other decks) just this deck.
    fn quit(&mut self, event_loop: &ActiveEventLoop) {
        if self.multi { self.closed = true; } else { event_loop.exit(); }
    }

    fn window_id(&self) -> Option<winit::window::WindowId> {
        match &self.host { Some(Host::Winit { window, .. }) => Some(window.id()), _ => None }
    }
}

impl ApplicationHandler for DeckApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.host.is_some() {
            // Android: back from the background with a new native window.
            #[cfg(target_os = "android")]
            if let (Some(r), Some(h)) = (&mut self.renderer, &self.host) {
                r.resume_surface();
                self.occluded = false;
                h.request_redraw();
            }
            return;
        }

        let (win_w, win_h) = self.initial_window_size();
        let mut attrs = WindowAttributes::default().with_title("freedj-3000");
        // Only ask for a size where a window manager can grant one.  On iOS the
        // requested size is applied to the UIWindow, so asking for 860x1090 got
        // the deck drawn into a box that size in the corner of the iPad instead
        // of filling the display; the layout aspect-fits the screen it is given,
        // so letting it have the whole thing is both correct and what we want.
        #[cfg(not(target_os = "ios"))]
        {
            // A first window taller than the screen (the full deck is 1090
            // high; a 13" MacBook has ~950 points) is scaled down to fit,
            // aspect kept; an explicit OPENDECK_WINDOW is taken as given.
            let (w, h) = if std::env::var("OPENDECK_WINDOW").is_err() {
                fit_to_monitor(event_loop.primary_monitor().or_else(|| event_loop.available_monitors().next()), win_w as f64, win_h as f64)
            } else { (win_w as f64, win_h as f64) };
            attrs = attrs.with_inner_size(winit::dpi::LogicalSize::new(w, h));
            // OPENDECK_FULLSCREEN=1: the deck fills the display with no
            // window frame (a Pi that boots straight into OpenDeck; the SDL
            // backend reads the same variable).  The layout aspect-fits.
            if fullscreen() {
                attrs = attrs.with_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
                // Fill a panel of another shape: lay out in the design's
                // shape, draw squeezed (renderer::fill_layout).
                renderer::set_fill_aspect(win_w as f32 / win_h as f32);
            }
        }
        #[cfg(target_os = "ios")]
        let _ = (win_w, win_h);

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("failed to create window"),
        );
        // OPENDECK_HIDE_CURSOR=1: no mouse pointer over the deck (a Pi that
        // boots into it, played on its touch screen and controls; a mouse
        // still works, unseen).
        if hide_cursor() {
            window.set_cursor_visible(false);
        }

        // iOS claims a swipe that starts at the top edge (Control Center /
        // notifications) and at the bottom (home).  On the phone the BROWSE
        // knob sits at the top of the side column, so a downward turn on it
        // opened Control Center; the page-flip pill sits at the bottom.
        // Deferring those edges makes the system gesture take a second swipe
        // (the first shows the grab indicator), as games do.
        #[cfg(target_os = "ios")]
        {
            use winit::platform::ios::{ScreenEdge, WindowExtIOS};
            window.set_preferred_screen_edges_deferring_system_gestures(ScreenEdge::TOP | ScreenEdge::BOTTOM);
            window.set_prefers_home_indicator_hidden(true);
        }

        let sz = window_px(&window);
        log::info!("window {}x{} px, scale {:.2}", sz.width, sz.height, window.scale_factor());

        // The display's refresh period is the unit the playhead advances in.
        // On Wayland `current_monitor()` is None until the surface has entered
        // an output, which is after this point; fall back to the first monitor.
        let monitor = window.current_monitor().or_else(|| window.available_monitors().next());
        if let Some(mhz) = monitor.and_then(|m| m.refresh_rate_millihertz()) {
            self.refresh_interval = Duration::from_secs_f64(1000.0 / mhz as f64);
            log::info!("display refresh {:.3} Hz → {:.3} ms per frame",
                       mhz as f64 / 1000.0, self.refresh_interval.as_secs_f64() * 1000.0);
        } else {
            log::warn!("display refresh rate unknown — assuming 60 Hz");
        }

        let renderer =
            pollster::block_on(WgpuRenderer::new(Arc::clone(&window), &self.waveform))
                .expect("failed to create renderer");

        let egui_state = egui_winit::State::new(
            self.egui_ctx.clone(),
            self.egui_ctx.viewport_id(),
            &*window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );

        self.host     = Some(Host::Winit { window: Arc::clone(&window), egui_state });
        self.renderer = Some(Box::new(renderer));
        self.apply_wave_color();

        // Kick off the first redraw.
        window.request_redraw();

        // Foreground and active: hold the screen awake (cold-launch case; the
        // Occluded handler re-asserts it on every later foreground).
        set_idle_timer_disabled(true);
    }

    // Deliberately no `suspended()` teardown.  On winit's iOS backend Suspended
    // fires on `applicationWillResignActive` — every Control Center pull, banner,
    // or alert, not just a real background — so tearing the window/surface down
    // here would churn the UIWindow constantly and could leave us frozen on a
    // stale frame.  Background handling instead hangs off WindowEvent::Occluded
    // (applicationDidEnterBackground/willEnterForeground), which is the true,
    // stable foreground/background signal; see the Occluded arm below.
    //
    // Android is the other way round: Suspended is the native window being
    // destroyed, and a surface left on it is dead.  Drop it and stop drawing;
    // `resumed` builds a new one on the window that comes back.
    #[cfg(target_os = "android")]
    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        log::info!("suspended: dropping the surface");
        self.occluded = true;
        if let Some(r) = &mut self.renderer { r.suspend_surface(); }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id:  winit::window::WindowId,
        event:       WindowEvent,
    ) {
        // Forward all events to egui first.
        if let Some(Host::Winit { window, egui_state }) = &mut self.host {
            let resp = egui_state.on_window_event(window.as_ref(), &event);
            // egui-winit answers "repaint" to RedrawRequested itself; honouring
            // that here would request the next frame from inside every frame
            // and defeat the idle pacing below.  The frame loop owns that.
            if resp.repaint && !matches!(event, WindowEvent::RedrawRequested) {
                window.request_redraw();
            }
        }

        match event {
            WindowEvent::CloseRequested => self.quit(event_loop),

            WindowEvent::KeyboardInput {
                event: KeyEvent { physical_key: PhysicalKey::Code(code), state, repeat, .. },
                ..
            } => {
                if self.key_input(code, state == ElementState::Pressed, repeat) { self.quit(event_loop); }
            }

            WindowEvent::Resized(size) => {
                if let Some(r) = &mut self.renderer {
                    r.resize(size.width, size.height);
                }
            }

            // iOS background/foreground (Occluded true = went to background).
            // In background the CAMetalLayer surface is invalidated AND we must
            // not keep the main thread busy: 0.1.0 spun the redraw loop against
            // the dead surface, burning 86s of CPU until iOS killed it with the
            // background scene-update watchdog (0x8BADF00D).  So: stop rendering
            // and stop requesting redraws while occluded — the run loop goes idle
            // and the app suspends cleanly.  On return, reconfigure the surface
            // (re-establishes drawables the background invalidated) and kick a
            // redraw to resume.  Desktop never emits this, so it's iOS-only.
            WindowEvent::Occluded(occluded) => {
                self.occluded = occluded;
                // Release the auto-lock hold in the background, re-assert it on
                // foreground (iOS resets idleTimerDisabled when backgrounding).
                set_idle_timer_disabled(!occluded);
                if !occluded { self.keep_awake = true; self.last_input = Instant::now(); }
                if occluded {
                    log::info!("occluded (background): pausing render");
                } else {
                    log::info!("un-occluded (foreground): reconfiguring surface, resuming");
                    if let (Some(r), Some(h)) = (&mut self.renderer, &self.host) {
                        let (w, hh) = h.size_px();
                        r.resize(w, hh);   // reconfigure at current size
                        h.request_redraw();
                    }
                }
            }

            WindowEvent::RedrawRequested => {
                self.render_frame();
                if self.exit_after_capture {
                    event_loop.exit();
                    return;
                }
                // Ask for the next frame immediately.  On Wayland winit defers
                // this to the compositor's frame callback, so redraws arrive
                // phase-locked to the display instead of to a CPU timer.  The
                // previous WaitUntil(last_render + 16.667ms) pacing was not
                // locked to anything: measured over 400 frames, only 59% were
                // rendered within 2ms of the vsync period — 17 were rendered
                // <2ms after the previous one and 50 arrived 20–65ms late.
                // The compositor shows those twice or skips them.  No amount of
                // position smoothing can fix a frame that lands in the wrong
                // vsync slot.  While occluded (iOS background) we stop the loop
                // here so the app can idle and suspend; Occluded(false) restarts
                // it.  Idle-paced (nothing moving), the next frame is scheduled
                // by the timer in about_to_wait instead.
                if !self.occluded && self.full_rate {
                    self.request_redraw();
                }
            }

            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Occluded (iOS background): idle completely — no self-driven frames, no
        // WaitUntil timer to keep waking us.  Occluded(false) requests a redraw
        // to restart the loop.
        if self.occluded {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        // Idle pacing: nothing moves, so the next frame is due at `idle_fps`
        // rather than the display rate.  Input reaches us through the window
        // events, which request a redraw of their own, and that frame's
        // decision brings the display rate straight back.
        if !self.full_rate {
            if let Some(fps) = self.idle_fps {
                let period = Duration::from_secs_f32(1.0 / fps);
                let now    = Instant::now();
                let due    = self.last_render + period;
                let next = if now >= due {
                    self.request_redraw();
                    now + period
                } else { due };
                event_loop.set_control_flow(ControlFlow::WaitUntil(next));
                return;
            }
        }
        // Default: redraws are requested from RedrawRequested and paced entirely
        // by the compositor's frame callback (ControlFlow::Wait).  Clean phase-
        // lock, but no fallback — if the compositor is late calling us back the
        // UI freezes for the whole gap (the "stall OUTSIDE render" spikes).
        if !self.hybrid_pace {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }

        // Hybrid pacer: keep the frame callback as the primary clock, but arm a
        // safety-net timer at ~2 display periods.  When a callback arrives on
        // time (every ~1 period) the timer is re-armed well before it fires and
        // nothing changes.  When the callback is late/missing, the WaitUntil
        // wakes us here past the deadline and we self-drive one frame — turning
        // a multi-refresh freeze into a single late frame.  render_frame owns
        // its surface acquire+present, so it runs fine outside RedrawRequested;
        // with Mailbox the extra present is non-blocking and re-locks to the
        // callback as soon as the compositor resumes.
        let net = self.refresh_interval.saturating_mul(2);
        if self.host.is_some() && Instant::now() >= self.last_render + net {
            self.render_frame();                 // updates last_render
            self.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.last_render + net));
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// The drawable's size in pixels.  On iOS winit's `inner_size` is the *safe
/// area*, while the view — and so the Metal layer — covers the whole screen.
/// Sizing the surface, the layout and egui's screen rect from it stretched the
/// frame over the display and put every touch target off by the safe-area
/// insets (0.2.0 on iPhone: CUE/PLAY and the MENU rows missed by up to 120 pt).
/// `outer_size` is the view.  Desktop windows have decorations in their outer
/// size, so they keep `inner_size`.
/// `OPENDECK_APPLIANCE=1`: this is the hardware deck (a Pi in a case, the
/// screen its own panel), not a window on a desktop.  It turns on everything
/// the deck needs there: fullscreen with panel fill, the CDJ keys along the
/// top, no mouse pointer.  Each also has its own switch
/// (`OPENDECK_FULLSCREEN`, `OPENDECK_CDJ_KEYS`, `OPENDECK_HIDE_CURSOR`).
/// deploy/pi/autostart/install.sh sets it; a desktop never does.
pub fn appliance() -> bool { env_on("OPENDECK_APPLIANCE") }

/// The app's CDJ player (the DECK page, its track, and everything it does
/// on Link) is off: the app is GROOVE's X-PAD and SAMPLER, following the
/// Link master.  `OPENDECK_CDJ=1` brings the player back (desktop dev);
/// tests always have it.  All of its code stays.
pub fn cdj_enabled() -> bool { cfg!(test) || env_on("OPENDECK_CDJ") }

/// Fullscreen (and fill a panel of another shape).
pub fn fullscreen() -> bool { env_on("OPENDECK_FULLSCREEN") || appliance() }

/// No mouse pointer over the deck.
pub fn hide_cursor() -> bool { env_on("OPENDECK_HIDE_CURSOR") || appliance() }

fn env_on(name: &str) -> bool { std::env::var(name).as_deref() == Ok("1") }

pub(crate) fn window_px(window: &winit::window::Window) -> winit::dpi::PhysicalSize<u32> {
    if cfg!(any(target_os = "ios", target_os = "android")) { window.outer_size() } else { window.inner_size() }
}

/// Safe-area insets in points (left, top, right, bottom).  On iOS winit reports
/// the safe area as the window's inner position + size, so the insets are the
/// gap between that and the full view — per device, with the Dynamic Island
/// on whichever side the phone is turned.  Elsewhere the fixed iPhone table
/// stands in for the desktop preview.
fn phone_insets(window: &winit::window::Window, ppp: f32, win: egui::Rect) -> (f32, f32, f32, f32) {
    if cfg!(target_os = "ios") {
        if let Ok(pos) = window.inner_position() {
            let inner = window.inner_size();
            let l = (pos.x as f32 / ppp).max(0.0);
            let t = (pos.y as f32 / ppp).max(0.0);
            let r = (win.width()  - (pos.x as f32 + inner.width  as f32) / ppp).max(0.0);
            let b = (win.height() - (pos.y as f32 + inner.height as f32) / ppp).max(0.0);
            return (l, t, r, b);
        }
    }
    screen::PHONE_INSETS
}

/// Aspect-fit (contain) a texture of size `ts` into `win`, centered.
fn fit_contain(ts: egui::Vec2, win: egui::Rect) -> egui::Rect {
    let s = (win.width() / ts.x).min(win.height() / ts.y);
    egui::Rect::from_center_size(win.center(), ts * s)
}

/// Everything `run` needs to start a deck.  On desktop this is filled from CLI
/// args; a mobile entry point (iOS `main` / Android `android_main`) fills it from
/// bundled resources / platform config and calls `run` directly.
pub struct Config {
    /// The track to load at startup; `None` boots to an empty deck (browse + LOAD).
    pub track:        Option<PathBuf>,
    /// Player number given explicitly (--player / OPENDECK_PLAYER); wins over
    /// the persisted MENU setting.
    pub player:       Option<u8>,
    /// Platform default when neither is set: 1 on the desktop, 3 on the iPad.
    pub default_player: u8,
    pub deck_channel: u8,   // 0 = A/left (MIDI ch 0), 1 = B/right (ch 1)
    pub link_send:    bool,
    /// Where BROWSE starts; `None` = the startup track's folder (or cwd).
    pub browse_root:  Option<PathBuf>,
    /// Start the startup track playing at once (the desktop dev loop); off,
    /// the deck boots paused at the cue, as a CDJ sits after a load (iOS).
    pub autoplay:     bool,
    /// `--controllers PATH` / OPENDECK_CONTROLLERS: the controller file to
    /// merge over the built-in presets; `None` = the data dir's
    /// `controllers.toml` if present.
    pub controllers:  Option<PathBuf>,
    /// Running inside a plugin host (VST3 / CLAP); `None` = the system's
    /// sound card.
    pub host:         Option<PluginHost>,
}

/// What a deck inside a plugin host shares with the plugin.
pub struct PluginHost {
    /// The host's sample rate: the deck runs at it.
    pub sample_rate: u32,
    /// Where the deck leaves its output for the host's audio callback.
    pub output:      HostSlot,
    /// Where the deck leaves a sender into its input bus, so the host's
    /// parameters (automation) move the deck as a controller would.
    pub events:      Arc<Mutex<Option<mpsc::Sender<Event>>>>,
}

fn init_logging() {
    let mut b = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info,wgpu=warn,naga=warn"),
    );
    b.format_timestamp_micros();   // beat and frame timing are measured from the log
    // iOS: stderr goes nowhere without Xcode attached, so the log also goes to
    // a file in the OpenDeck folder (Files app → OpenDeck DJ → opendeck-log.txt),
    // this launch's, with the previous launch's kept beside it as
    // opendeck-log-previous.txt.  Capped, so a long set cannot fill the iPad.
    #[cfg(target_os = "ios")]
    {
        let dir = taglist::documents_dir();
        let (cur, old) = (dir.join("opendeck-log.txt"), dir.join("opendeck-log-previous.txt"));
        let _ = std::fs::rename(&cur, &old);
        if let Ok(f) = std::fs::File::create(&cur) {
            b.target(env_logger::Target::Pipe(Box::new(CappedLog { file: f, left: 4 << 20 })));
        }
    }
    b.init();
}

/// A log file that stops growing at a size limit.
#[cfg(target_os = "ios")]
struct CappedLog { file: std::fs::File, left: usize }
#[cfg(target_os = "ios")]
impl std::io::Write for CappedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.left > 0 {
            let n = buf.len().min(self.left);
            self.left -= n;
            let _ = std::io::Write::write_all(&mut self.file, &buf[..n]);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { std::io::Write::flush(&mut self.file) }
}

pub fn desktop_main() -> Result<()> {
    init_logging();

    // Args: <file> [--player N].  OPENDECK_PLAYER also works.
    let mut args = std::env::args().skip(1);
    let mut path: Option<PathBuf> = None;
    let mut player: Option<u8> = std::env::var("OPENDECK_PLAYER").ok().and_then(|v| v.parse().ok());
    // Controller side: A = left (MIDI channel 0), B = right (channel 1).
    let mut deck_channel: u8 = match std::env::var("OPENDECK_DECK").ok().as_deref() {
        Some("B") | Some("b") => 1,
        _ => 0,
    };
    // Link SEND (beat/status/master handoff) is OFF by default. An XDJ froze
    // twice during two-deck play; the symptoms point at its USB stick, not our
    // traffic, but receive-only is a safe default and there is a real defect
    // to fix first (status built from the XDJ's own packet as a template —
    // WORKSTREAMS B2). Receive-only still follows a master's tempo. Opt into
    // full send with `--link-send` (or OPENDECK_LINK_SEND=1).
    let mut link_send = std::env::var("OPENDECK_LINK_SEND").map(|v| v == "1").unwrap_or(false);
    let mut controllers: Option<PathBuf> = std::env::var_os("OPENDECK_CONTROLLERS").map(PathBuf::from);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--player" => player = Some(args.next().and_then(|v| v.parse().ok()).context("--player needs a number 1-6 (5-6 only on an all-CDJ-3000 network)")?),
            "--deck" => deck_channel = match args.next().as_deref() {
                Some("A") | Some("a") => 0,
                Some("B") | Some("b") => 1,
                _ => bail!("--deck needs A or B"),
            },
            "--version" | "-V" => { println!("opendeck {}", screen::APP_VERSION); return Ok(()); }
            "--link-send" => link_send = true,
            "--link-receive-only" => link_send = false,
            "--controllers" => controllers = Some(args.next().context("--controllers needs a path to a controllers.toml")?.into()),
            "--faceplate" => std::env::set_var("OPENDECK_FACEPLATE", "1"),
            "--screen-only" => std::env::set_var("OPENDECK_FACEPLATE", "0"),
            "--portrait"  => std::env::set_var("OPENDECK_PORTRAIT", "1"),  // iPad 13" portrait chrome
            _ => path = Some(a.into()),
        }
    }
    // A track is optional now: with none, freedj boots to an empty deck.
    if let Some(p) = &path {
        if !p.exists() {
            bail!("file not found: {}", p.display());
        }
    }

    // Dev: OPENDECK_AUTOPLAY=0 boots paused at the cue, as the iOS app does.
    let autoplay = std::env::var("OPENDECK_AUTOPLAY").map(|v| v != "0").unwrap_or(true);
    let browse_root = music_dir(path.is_none());
    run(Config { track: path, player, default_player: 1, deck_channel, link_send, browse_root, autoplay, controllers, host: None })
}

/// Whose waveform the CDJ-3000 WAVEFORM view shows: the tempo master's, as
/// on the unit; none with no master or when we are it.
fn wave_view_player(link: &prodj::LinkState) -> Option<u8> {
    let p = link.master_player.load(Ordering::Relaxed) as u8;
    (p != 0 && p != link.player() && !link.master.load(Ordering::Relaxed)).then_some(p)
}

/// The deck's own music folder (BROWSE's local source, and what it serves
/// over LINK): `OPENDECK_MUSIC`, else, when no track was given to start
/// with, `~/Music` if it exists.  With a track and neither, its folder.
/// Without this a Pi that boots straight into the deck browsed the whole
/// filesystem ("/") and served nothing.
/// The music folder a deck with no startup track browses (see `music_dir`).
pub fn default_music_dir() -> Option<PathBuf> { music_dir(true) }

fn music_dir(no_track: bool) -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("OPENDECK_MUSIC").map(PathBuf::from).filter(|d| d.is_dir()) { return Some(d); }
    if !no_track { return None; }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Music")).filter(|d| d.is_dir())
}

/// Start a deck and run the UI event loop.  Platform-agnostic: every entry point
/// (desktop `main`, iOS/Android) builds a `Config` and calls this.
pub fn run(cfg: Config) -> Result<()> {
    let host = cfg.host.is_some();
    #[allow(unused_mut)]   // mutated only by the SDL backend
    let mut app = build(cfg)?;
    // OPENDECK_RENDERER=sdl|wgpu picks the backend; wgpu + winit is the default.
    let want_sdl = std::env::var("OPENDECK_RENDERER").map(|v| v.eq_ignore_ascii_case("sdl")).unwrap_or(false);
    #[cfg(feature = "renderer-sdl")]
    if want_sdl { return sdl_backend::run(&mut app); }
    #[cfg(not(feature = "renderer-sdl"))]
    if want_sdl { log::warn!("OPENDECK_RENDERER=sdl but this build has no SDL backend (cargo feature renderer-sdl); using wgpu"); }
    run_loop(app, host)
}

/// Everything `run` sets up before the window: the audio, the analysis, Link,
/// the servers, the input bus.  The returned deck owns all of it.
fn build(cfg: Config) -> Result<DeckApp> {
    // Without its CDJ player (the default, see `cdj_enabled`) the app loads
    // no track and is a pure follower on Link: it announces and listens (so
    // GROOVE follows the master) but sends no beats or status, never takes
    // master, serves and browses no media.
    let cdj          = cdj_enabled();
    if !cdj { log::info!("CDJ player off (OPENDECK_CDJ=1 brings it back): LINK, X-PAD and SAMPLER; Link announce + listen"); }
    let track        = if cdj { cfg.track } else { None };
    let browse_root  = cfg.browse_root;
    // Pro DJ Link player numbers: 1-4 is the universal space (CDJ-2000/NXS2,
    // XDJ, mixed rigs). The CDJ-3000 raised it to 6, but ONLY when every linked
    // device is a CDJ-3000; against an XDJ/mixed network 5-6 are invalid and the
    // player refuses master handoff to one. We allow 1-6; picking 5-6 only works
    // on an all-CDJ-3000 network. See docs/design/prodj-link-players.md.
    // MENU / UTILITY settings persist across launches; an explicit --player /
    // OPENDECK_PLAYER still wins over the persisted PLAYER No.
    let mut settings = settings::Settings::load(cfg.default_player);
    // Dev / screenshots: OPENDECK_SKIN picks the skin for this run without
    // changing the saved choice (a MENU change still saves everything).
    if let Some(skin) = settings::Skin::from_env() { settings.skin = skin; }
    // OPENDECK_LIGHT=1 / 0: LIGHT MODE for this run, likewise.
    if let Ok(v) = std::env::var("OPENDECK_LIGHT") { settings.light = v == "1" || v.eq_ignore_ascii_case("on"); }
    // 0 = PLAYER No. AUTO: claim a free number on the network, 4 first,
    // then 5, 6, 3, 2, 1 (prodj::AUTO_ORDER).
    let player       = cfg.player.unwrap_or(settings.player);
    let player_auto  = player == 0;
    let player       = if player_auto { prodj::AUTO_ORDER[0] } else { player }.clamp(1, 6);
    let deck_channel = cfg.deck_channel;
    let link_send    = cfg.link_send && cdj;

    // ── 1. Decode audio (or boot to an empty deck when no track is given) ─────
    let audio = match (&track, &cfg.host) {
        (_, Some(h)) => {
            log::info!("plugin host output at {} Hz", h.sample_rate);
            AudioHandle::open_host(h.sample_rate, &h.output, track.as_deref())?
        }
        (Some(p), None) => AudioHandle::open(p)?,
        (None, None) => {
            log::info!("no track given — booting to an empty deck (browse + LOAD to play)");
            AudioHandle::open_empty()?
        }
    };
    // `open` boots the audio thread playing.  Stop it here, before the
    // analysis below, when the platform wants a paused deck at launch; the
    // playhead is parked at the cue once the app exists (see below).
    if !cfg.autoplay { audio.set_playing(false); log::info!("autoplay off — booting paused at the cue"); }

    // ── 2. Build waveform + detect beat grid (synchronous, before window opens) ─
    let samples_arc = audio.current();
    log::info!("computing waveform ({} samples)...", samples_arc.len());
    let t0 = Instant::now();
    let mut waveform_builder = WaveformBuilder::new(audio.sample_rate);
    let mut beat_analyzer    = BeatAnalyzerImpl::new(audio.sample_rate);
    // The Link media cache may already hold this file's grid (the media
    // server analyses the browse root); use it and skip the detector.
    let cache_dir = link_cache_dir();
    let cached = track.as_ref()
        .and_then(|p| opendeck_mediaserver::load_cached(&cache_dir, p)).filter(|a| !a.beats.is_empty());
    let cached_grid = cached.as_ref()
        .and_then(|a| DeckApp::grid_from_analysis(a, audio.sample_rate, audio.channels)).map(|l| l.grid);
    // What we serve for the startup track (serve_loaded, once Link is up).
    let mut startup_analysis = cached;
    if cached_grid.is_some() { log::info!("grid: from the link cache"); }
    if !samples_arc.is_empty() {
        waveform_builder.push(&samples_arc);
        if cached_grid.is_none() { beat_analyzer.push(&samples_arc, audio.sample_rate); }
    }
    let waveform  = waveform_builder.finish();
    let analysed_here = cached_grid.is_none();
    let beat_grid = cached_grid.or_else(|| beat_analyzer.beat_grid().map(|g| (*g).clone()));
    if analysed_here { if let Some(p) = &track {
        let bytes = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let mut a = opendeck_mediaserver::Analysis::from_deck(&audio.tags, beat_grid.as_ref(), &waveform, (samples_arc.len() / audio.channels.max(1) as usize) as u64, audio.sample_rate, bytes);
        a.detect_key_if_missing(&samples_arc, audio.channels.max(1) as usize, audio.sample_rate);
        if let Err(e) = opendeck_mediaserver::store_cached(&cache_dir, p, &a) { log::info!("link cache: {e:#}"); }
        startup_analysis = Some(a);
    } }
    match &beat_grid {
        Some(g) => log::info!(
            "waveform done: {} columns, {:.1} BPM (confidence {:.2}) in {:.1}s",
            waveform.len(), g.bpm, g.confidence, t0.elapsed().as_secs_f32()
        ),
        None => log::info!(
            "waveform done: {} columns, BPM detection failed in {:.1}s",
            waveform.len(), t0.elapsed().as_secs_f32()
        ),
    }

    // ── 3. Create second beat grid state ─────────────────────────────────────
    // Dev hook: OPENDECK_PITCH=+0.06 sets the initial fader for layout screenshots.
    let init_pitch = std::env::var("OPENDECK_PITCH").ok()
        .and_then(|v| v.parse::<f32>().ok())
        .map(|p| (1.0 + p).clamp(1.0 - 0.16, 1.0 + 0.16))
        .unwrap_or(1.0);
    let fader_speed  = Arc::new(AtomicU32::new(init_pitch.to_bits()));
    // 0 until a peer actually sends a beat: seeding it with our own BPM drew a
    // free-running "other deck" row on the phase meter with nobody on the
    // network, drifting against our beat.
    let beat2_bpm    = Arc::new(AtomicU32::new(0.0f32.to_bits()));
    let beat2_anchor = Arc::new(AtomicU64::new(0));
    let beat2_player = Arc::new(AtomicU32::new(0));
    let beat2_bib    = Arc::new(AtomicU32::new(0));

    // ── 4. Start ProDJ Link listener (optional — app runs fine without it) ────────
    let link = if player_auto { prodj::LinkState::auto(player) } else { prodj::LinkState::new(player) };
    link.browse_media.store(cdj, Ordering::Relaxed);
    // Serve our music folder to the other decks as a Link media source (dbserver
    // + NFS, like a CDJ with a stick in it).  OPENDECK_SERVE=0 disables; a port
    // we cannot bind (111 needs privilege on Linux) just logs and skips.
    if cdj && std::env::var("OPENDECK_SERVE").map(|v| v != "0").unwrap_or(true) {
        // A bare file name ("opendeck track.mp3") has an empty parent: that
        // is the current folder, not a path to scan.
        let serve_root = browse_root.clone().or_else(|| track.as_ref().and_then(|t| t.parent()
            .map(|p| if p.as_os_str().is_empty() { PathBuf::from(".") } else { p.to_path_buf() })));
        if let Some(root) = serve_root {
            let l = Arc::clone(&link);
            match start_media_server(&root, Arc::new(move || l.player()), &link) {
                Ok(n) => link.serve_tracks.store(n, Ordering::Relaxed),
                Err(e) => log::warn!("media server not started: {e:#}"),
            }
        }
    }
    // A stemd-compatible stem server for CDJ-3000s running cdj3k-mods (and
    // any stemd client), when this device splits for others (stemdsrv).
    let _stemd = if cdj { stemdsrv::start() } else { None };
    // Self-measured CPU use, every 10 s: the log, and on iOS a file the Files
    // app can show (no profiler reaches an App Store build).  INFO shows it.
    cpumeter::set_file_log(settings.perf_log);
    #[cfg(target_os = "ios")]
    cpumeter::start(Some(taglist::documents_dir().join("opendeck-perf.log")));
    #[cfg(not(target_os = "ios"))]
    cpumeter::start(None);
    // Dev hooks for headless tests: OPENDECK_SYNC=1 / OPENDECK_MASTER=1.
    if std::env::var("OPENDECK_SYNC").map(|v| v == "1").unwrap_or(false)   { link.sync.store(true, Ordering::Relaxed); }
    if std::env::var("OPENDECK_MASTER").map(|v| v == "1").unwrap_or(false) { link.want_master.store(true, Ordering::Relaxed); }
    let _prodj = prodj::ProDjHandle::listen(
        Arc::clone(&link),
        Arc::clone(&beat2_bpm),
        Arc::clone(&beat2_anchor),
        Arc::clone(&beat2_player),
        Arc::clone(&beat2_bib),
    );
    log::info!("ProDJ Link send: {}", if link_send { "full (beat/status/master)" } else { "receive-only (announce + listen)" });
    // Live beat grid shared with the ProDJ Link sender: the deck updates it on
    // every LOAD so sync divides by the CURRENT track's BPM, not the startup one.
    let link_grid = Arc::new(arc_swap::ArcSwap::from_pointee(beat_grid.clone()));
    // Live send flag: off = pure follower; pressing MASTER turns it on.
    let link_send_flag = Arc::new(AtomicBool::new(link_send));
    let _prodj_tx = prodj::ProDjSender::start(Arc::clone(&link), prodj::SenderState {
        send_full:   Arc::clone(&link_send_flag),
        position:    Arc::clone(&audio.position),
        in_flight:   Arc::clone(&audio.in_flight),
        playing:     Arc::clone(&audio.playing),
        fader_speed: Arc::clone(&fader_speed),
        speed:       Arc::clone(&audio.speed),
        sample_rate: audio.sample_rate,
        channels:    audio.channels,
        grid:        Arc::clone(&link_grid),
        samples:     Arc::clone(&audio.samples),
        total_hint:  Arc::clone(&audio.total_hint),
        loop_active: Arc::clone(&audio.loop_active),
        loop_start:  Arc::clone(&audio.loop_start),
        loop_end:    Arc::clone(&audio.loop_end),
    });

    // ── 5. Input bus: control surfaces (MIDI, I2C) forward controls into this
    //       channel; deck state goes back to their LEDs through `indicators`.
    let (event_tx, event_rx) = mpsc::channel::<Event>();
    if let Some(h) = &cfg.host { *h.events.lock().unwrap() = Some(event_tx.clone()); }
    let indicators = Arc::new(surface::Indicators::default());
    let deck = if deck_channel == 0 { surface::config::Deck::A } else { surface::config::Deck::B };
    // Control surfaces drive the CDJ player; without it there is nothing to map.
    if cdj {
        log::info!("controller: deck {deck:?}");
        surface::start(surface::load(cfg.controllers.as_deref()), deck, event_tx, Arc::clone(&indicators));
    }

    // ── 6. Run the UI event loop ──────────────────────────────────────────────
    let has_track = track.is_some();
    let mut app = DeckApp::new(track.unwrap_or_default(), browse_root, waveform, audio, beat_grid, fader_speed, beat2_bpm, beat2_anchor, beat2_player, beat2_bib, link, link_grid, Arc::clone(&link_send_flag), event_rx, indicators, settings);
    if has_track {
        if let Some(a) = &startup_analysis { serve_loaded(&app.link, &app.path, a); app.serve_deck_grid(); app.own_phrases(a); }
        app.publish_track();
    }
    // Park the startup track at its cue (AUTO CUE's first sound, or the
    // OPENDECK_CUE override) so PLAY starts there, as after a browser LOAD.
    if app.transport.cue_point > 0 { let c = app.transport.cue_point; app.seek_to(c); }
    // Dev: OPENDECK_SLIP=1 engages SLIP at startup; OPENDECK_LOOP=start_secs,
    // beats arms a beat loop on the startup track (e.g. "30,4") — together they
    // exercise the loop engine, SLIP's shadow and both displays headlessly.
    if std::env::var("OPENDECK_SLIP").as_deref() == Ok("1") { app.slip = true; }
    // Dev: OPENDECK_PLAY=1 starts playback at once (a playing deck for captures).
    if std::env::var("OPENDECK_PLAY").as_deref() == Ok("1") { app.lock_in_play(); }
    // Dev: OPENDECK_BROWSE_SELECT=n highlights BROWSE row n at startup (with
    // OPENDECK_SCREEN=browse, for captures of the list screens).
    if let Some(n) = std::env::var("OPENDECK_BROWSE_SELECT").ok().and_then(|v| v.parse::<i32>().ok()) {
        app.browser.move_selection(n);
    }
    if let Ok(v) = std::env::var("OPENDECK_LOOP") {
        let parts: Vec<f64> = v.split(',').filter_map(|s| s.trim().parse().ok()).collect();
        if let ([secs, beats], Some(per_beat)) = (parts.as_slice(), app.samples_per_beat()) {
            let ch = app.audio.channels as u64;
            let sr_ch = app.audio.sample_rate as f64 * ch as f64;
            let start = app.beat_floor(secs * sr_ch);
            let len = (((beats * per_beat) as u64) / ch) * ch;
            app.seek_to(start);                          // seek first: a seek cancels SLIP
            app.set_loop(start, start + len, *beats as f32);   // …then arm, which anchors the shadow
        }
    }
    app.guards.push(Box::new(_stemd));
    app.guards.push(Box::new(_prodj));
    app.guards.push(Box::new(_prodj_tx));
    Ok(app)
}

/// A command to the shared deck loop.
pub enum HostCmd {
    /// Build a deck from this config and open its window.
    Add(u64, Config),
    /// Close the deck and drop it (its plugin instance went away).
    Remove(u64),
    /// Close every deck and end the loop (the process is exiting).
    Quit,
}

/// One event loop hosting any number of decks, each with its own window: the
/// plugin's.  winit allows one event loop per process, so the first plugin
/// instance starts it and every later one adds a deck to it; it lives for the
/// rest of the process.
pub struct DeckHost {
    tx:    mpsc::Sender<HostCmd>,
    proxy: Mutex<winit::event_loop::EventLoopProxy<()>>,
    /// Signalled when the loop has ended and its decks are dropped.
    done:  Arc<(Mutex<bool>, std::sync::Condvar)>,
}

static DECK_HOST: std::sync::OnceLock<std::result::Result<DeckHost, String>> = std::sync::OnceLock::new();

impl DeckHost {
    /// The process's deck loop, started on first use.
    pub fn get() -> Result<&'static DeckHost> {
        DECK_HOST.get_or_init(|| DeckHost::start().map_err(|e| format!("{e:#}"))).as_ref().map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// The process is exiting: close every deck and end the loop, waiting
    /// up to `wait` for it, so no deck thread is still drawing or playing
    /// while the process's destructors (the GPU driver's among them) run.
    /// Does nothing if no deck was ever started.
    pub fn shutdown(wait: Duration) {
        let Some(Ok(h)) = DECK_HOST.get() else { return };
        h.send(HostCmd::Quit);
        let (lock, cv) = &*h.done;
        let g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = cv.wait_timeout_while(g, wait, |done| !*done);
    }

    fn start() -> Result<DeckHost> {
        renderer::primary_backends_only();
        let (tx, rx) = mpsc::channel::<HostCmd>();
        let (ptx, prx) = mpsc::channel();
        let done = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let done2 = Arc::clone(&done);
        std::thread::Builder::new().name("opendeck-ui".into()).spawn(move || {
            let built = (|| -> Result<EventLoop<()>> {
                #[cfg(all(unix, not(any(target_os = "android", target_os = "ios", target_os = "macos"))))]
                {
                    use winit::platform::{wayland::EventLoopBuilderExtWayland, x11::EventLoopBuilderExtX11};
                    let mut b = EventLoop::builder();
                    EventLoopBuilderExtX11::with_any_thread(&mut b, true);
                    EventLoopBuilderExtWayland::with_any_thread(&mut b, true);
                    return b.build().context("failed to create event loop");
                }
                #[allow(unreachable_code)]
                EventLoop::new().context("failed to create event loop")
            })();
            let event_loop = match built {
                Ok(el) => { let _ = ptx.send(Ok(el.create_proxy())); el }
                Err(e) => { let _ = ptx.send(Err(e)); return; }
            };
            event_loop.set_control_flow(ControlFlow::Wait);
            let mut multi = MultiDeck { decks: Vec::new(), rx };
            if let Err(e) = event_loop.run_app(&mut multi) { log::error!("deck loop: {e:#}"); }
            multi.decks.clear();
            let (lock, cv) = &*done2;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cv.notify_all();
        }).context("could not start the deck loop's thread")?;
        let proxy = prx.recv().context("the deck loop's thread died")??;
        Ok(DeckHost { tx, proxy: Mutex::new(proxy), done })
    }

    fn send(&self, cmd: HostCmd) {
        if self.tx.send(cmd).is_ok() { let _ = self.proxy.lock().unwrap().send_event(()); }
    }
    pub fn add(&self, id: u64, cfg: Config) { self.send(HostCmd::Add(id, cfg)); }
    pub fn remove(&self, id: u64) { self.send(HostCmd::Remove(id)); }
}

/// The deck loop's handler: routes each window's events to its deck, and
/// wakes for whichever deck needs it soonest.
struct MultiDeck {
    decks: Vec<(u64, DeckApp)>,
    rx:    mpsc::Receiver<HostCmd>,
}

/// The sooner of two wake-ups (Poll < WaitUntil < Wait).
fn sooner(a: ControlFlow, b: ControlFlow) -> ControlFlow {
    match (a, b) {
        (ControlFlow::Poll, _) | (_, ControlFlow::Poll) => ControlFlow::Poll,
        (ControlFlow::WaitUntil(x), ControlFlow::WaitUntil(y)) => ControlFlow::WaitUntil(x.min(y)),
        (ControlFlow::WaitUntil(x), _) | (_, ControlFlow::WaitUntil(x)) => ControlFlow::WaitUntil(x),
        _ => ControlFlow::Wait,
    }
}

impl ApplicationHandler for MultiDeck {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        for (_, d) in &mut self.decks { d.resumed(event_loop); }
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        for (_, d) in &mut self.decks { d.suspended(event_loop); }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _: ()) {
        while let Ok(cmd) = self.rx.try_recv() {
            match cmd {
                HostCmd::Add(id, cfg) => match build(cfg) {
                    Ok(mut d) => {
                        d.multi = true;
                        d.resumed(event_loop);
                        log::info!("deck loop: deck {id} up ({} in all)", self.decks.len() + 1);
                        self.decks.push((id, d));
                    }
                    Err(e) => log::error!("deck loop: deck {id} did not start: {e:#}"),
                },
                HostCmd::Remove(id) => {
                    self.decks.retain(|(i, _)| *i != id);
                    log::info!("deck loop: deck {id} closed ({} left)", self.decks.len());
                }
                HostCmd::Quit => {
                    log::info!("deck loop: closing {} deck(s), the process is exiting", self.decks.len());
                    self.decks.clear();
                    event_loop.exit();
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: winit::window::WindowId, event: WindowEvent) {
        if let Some((_, d)) = self.decks.iter_mut().find(|(_, d)| d.window_id() == Some(id)) {
            d.window_event(event_loop, id, event);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let mut wake = ControlFlow::Wait;
        for (_, d) in &mut self.decks {
            d.about_to_wait(event_loop);
            wake = sooner(wake, event_loop.control_flow());
        }
        event_loop.set_control_flow(wake);
        // A deck whose window was closed is dropped (until its plugin
        // instance is re-created).
        self.decks.retain(|(id, d)| { if d.closed { log::info!("deck loop: deck {id} window closed"); } !d.closed });
    }
}

fn run_loop(mut app: DeckApp, host: bool) -> Result<()> {
    // In a plugin host the deck's window runs on a thread of the host's, not
    // the process's main thread.
    #[cfg(all(unix, not(any(target_os = "android", target_os = "ios", target_os = "macos"))))]
    let event_loop = {
        let mut b = EventLoop::builder();
        if host {
            use winit::platform::{wayland::EventLoopBuilderExtWayland, x11::EventLoopBuilderExtX11};
            EventLoopBuilderExtX11::with_any_thread(&mut b, true);
            EventLoopBuilderExtWayland::with_any_thread(&mut b, true);
        }
        b.build().context("failed to create event loop")?
    };
    #[cfg(not(any(target_os = "android", all(unix, not(any(target_os = "ios", target_os = "macos"))))))]
    let event_loop = EventLoop::new().context("failed to create event loop")?;
    #[cfg(target_os = "android")]
    let event_loop = {
        use winit::platform::android::EventLoopBuilderExtAndroid;
        let app = android::APP.get().context("android_main did not store the activity")?.clone();
        EventLoop::builder().with_android_app(app).build().context("failed to create event loop")?
    };
    event_loop.set_control_flow(ControlFlow::Wait);
    event_loop.run_app(&mut app).context("event loop error")?;

    Ok(())
}

#[cfg(test)]
mod host_load_tests {
    use super::deck_harness::*;
    use super::*;

    /// A plain 16-bit stereo WAV of a quiet tone, `secs` long at 44.1 kHz.
    fn wav(path: &std::path::Path, secs: f64) {
        let n = (secs * 44_100.0) as u32;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF"); b.extend_from_slice(&(36 + n * 4).to_le_bytes()); b.extend_from_slice(b"WAVE");
        b.extend_from_slice(b"fmt "); b.extend_from_slice(&16u32.to_le_bytes()); b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes()); b.extend_from_slice(&44_100u32.to_le_bytes());
        b.extend_from_slice(&(44_100u32 * 4).to_le_bytes()); b.extend_from_slice(&4u16.to_le_bytes()); b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data"); b.extend_from_slice(&(n * 4).to_le_bytes());
        for i in 0..n {
            let v = ((i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 3000.0) as i16;
            b.extend_from_slice(&v.to_le_bytes()); b.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(path, b).unwrap();
    }

    fn load_and_wait(d: &mut DeckApp, path: &std::path::Path, play: bool) {
        d.apply(Event::Load { path: path.to_path_buf(), play });
        let end = Instant::now() + Duration::from_secs(10);
        while d.loading.is_some() || d.fetch_rx.is_none() {
            assert!(Instant::now() < end, "the load never landed");
            std::thread::sleep(Duration::from_millis(10));
            d.poll_fetch();
            if d.path == path { break; }
        }
    }

    /// A plugin host loads a deck's saved track: it lands parked at the cue,
    /// as a CDJ load does; asked to play (OPENDECK_AUTOPLAY), it plays once
    /// it is in, not before (a play sent ahead of the load hit the empty deck
    /// and stopped at its end, so deck A of the REAPER mixer stayed silent).
    #[test]
    fn a_host_load_plays_only_once_the_track_is_in() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.wav"), dir.path().join("b.wav"));
        wav(&a, 8.0); wav(&b, 8.0);
        let mut d = deck(2.0);
        load_and_wait(&mut d, &a, false);
        assert_eq!(d.path, a);
        assert!(!d.audio.playing.load(Ordering::Relaxed), "a plain load parks at the cue");
        load_and_wait(&mut d, &b, true);
        assert_eq!(d.path, b);
        assert!(d.audio.playing.load(Ordering::Relaxed), "asked to play, it plays once loaded");
    }

    /// The deck loop wakes for whichever deck needs it soonest.
    #[test]
    fn the_deck_loop_wakes_for_the_soonest_deck() {
        let t0 = Instant::now();
        let (near, far) = (t0 + Duration::from_millis(5), t0 + Duration::from_millis(50));
        assert_eq!(sooner(ControlFlow::Wait, ControlFlow::WaitUntil(far)), ControlFlow::WaitUntil(far));
        assert_eq!(sooner(ControlFlow::WaitUntil(far), ControlFlow::WaitUntil(near)), ControlFlow::WaitUntil(near));
        assert_eq!(sooner(ControlFlow::WaitUntil(near), ControlFlow::Poll), ControlFlow::Poll);
        assert_eq!(sooner(ControlFlow::Wait, ControlFlow::Wait), ControlFlow::Wait);
    }
}

#[cfg(test)]
mod memory_cue_tests {
    use super::{memory_at, memory_next, memory_prev, first_sound};

    // Points at 1s, 2s, 3s (interleaved, 44.1k stereo); tolerance 64 frames.
    const CUES: [u64; 3] = [88_200, 176_400, 264_600];
    const TOL: u64 = 2 * 64;

    #[test]
    fn call_steps_past_the_point_the_deck_sits_on() {
        // Sitting exactly on the 2s point: ▶ must go to 3s, ◀ to 1s — never
        // re-select 2s (which would make CALL feel stuck).
        assert_eq!(memory_next(&CUES, 176_400, TOL), Some(264_600));
        assert_eq!(memory_prev(&CUES, 176_400, TOL), Some(88_200));
    }

    #[test]
    fn call_from_between_points() {
        assert_eq!(memory_next(&CUES, 100_000, TOL), Some(176_400));
        assert_eq!(memory_prev(&CUES, 100_000, TOL), Some(88_200));
    }

    #[test]
    fn call_at_the_ends_has_nowhere_to_go() {
        assert_eq!(memory_next(&CUES, 264_600, TOL), None);
        assert_eq!(memory_prev(&CUES, 88_200, TOL), None);
        assert_eq!(memory_prev(&CUES, 0, TOL), None);
    }

    #[test]
    fn at_matches_within_tolerance_only() {
        // A paused cue a few frames off an ANLZ point is the same point …
        assert_eq!(memory_at(&CUES, 176_400 + 100, TOL), Some(1));
        // … but not one well away from it.
        assert_eq!(memory_at(&CUES, 176_400 + 10_000, TOL), None);
        assert_eq!(memory_at(&[], 5, TOL), None);
    }

    #[test]
    fn first_sound_skips_the_leader_and_frame_aligns() {
        // Stereo: 3 silent frames, then sound at frame 3 (index 6/7).
        let s = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 0.5, 0.1, 0.1];
        assert_eq!(first_sound(&s, 2, -48.0), 6);
        // Sound first appears in the RIGHT channel (odd index) → still frame-aligned.
        let r = [0.0, 0.0, 0.0, 0.5];
        assert_eq!(first_sound(&r, 2, -48.0), 2);
        assert_eq!(first_sound(&[0.0; 8], 2, -48.0), 0);
    }
}

#[cfg(test)]
mod ip_line_tests {
    use super::format_ips;

    #[test]
    fn the_link_address_comes_first() {
        let ifs = vec![("en1".to_string(), "10.0.0.5".parse().unwrap()), ("en0".to_string(), "192.168.1.23".parse().unwrap())];
        assert_eq!(format_ips(&ifs, Some("192.168.1.23".parse().unwrap())), "IP 192.168.1.23 (en0)  ·  10.0.0.5 (en1)");
        assert_eq!(format_ips(&ifs, None), "IP 10.0.0.5 (en1)  ·  192.168.1.23 (en0)");
        assert_eq!(format_ips(&[], None), "IP: no network");
        // Containers and VPNs stay out; at most three.
        let busy: Vec<(String, std::net::Ipv4Addr)> = ["en0", "docker0", "tailscale0", "br-1a2b", "en1", "en2", "en3"].iter().enumerate()
            .map(|(i, n)| (n.to_string(), std::net::Ipv4Addr::new(10, 0, 0, i as u8 + 1))).collect();
        assert_eq!(format_ips(&busy, None), "IP 10.0.0.1 (en0)  ·  10.0.0.5 (en1)  ·  10.0.0.6 (en2)");
    }
}

#[cfg(test)]
mod anlz_grid_tests {
    use super::*;

    /// A rekordbox stick track loads with its hot cues in the right pads (A
    /// is rekordbox's hot cue 1), in rekordbox's colours, and a player that
    /// asks us for the cue list gets the colours and comments too.  Setting
    /// a pad again on the deck makes it a plain (uncoloured) cue.
    #[test]
    fn stick_cues_load_in_their_pads_with_colours() {
        use opendeck_rekordbox::fixtures::{dat_and_ext, pqtz, FxCue};
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("t.wav");
        super::stream_load_tests::wav(&wav, 48_000, 40.0, 0.0);
        let red = (0xe6, 0x28, 0x28);
        let (dat, ext) = dat_and_ext(pqtz(120.0, 0, 80),
            &[FxCue { ms: 1_000, code: 2, comment: "intro", ..Default::default() }],
            &[FxCue { hot: 1, ms: 4_000, code: 0x2a, rgb: red, comment: "drop", ..Default::default() },
              FxCue { hot: 2, ms: 8_000, ..Default::default() },
              FxCue { hot: 8, ms: 30_000, code: 0x09, rgb: (0, 0xe0, 0xff), ..Default::default() }]);
        std::fs::write(dir.path().join("ANLZ0000.DAT"), dat).unwrap();
        std::fs::write(dir.path().join("ANLZ0000.EXT"), ext).unwrap();

        let prep = Prep { deck_sr: deck_harness::SR, deck_ch: 2, auto_cue: true, auto_cue_level_db: -48.0,
                          cache_dir: dir.path().join("cache"), link: None, load_gen: Arc::new(AtomicU64::new(0)), gen: 0 };
        let (tx, rx) = mpsc::channel();
        DeckApp::prepare_local(prep, wav, Some(dir.path().join("ANLZ0000.DAT")), &tx).unwrap();
        drop(tx);
        let Some(LoadMsg::Ready(p)) = rx.into_iter().next() else { panic!("loaded") };
        let mut d = deck_harness::deck(2.0);
        d.apply_prepared(p).unwrap();

        let at = |secs: f64| Some(deck_harness::deck_samples(secs));
        assert_eq!(d.hot_cues, [at(4.0), at(8.0), None, None, None, None, None, at(30.0)], "A, B and H in their own pads");
        assert_eq!(d.cue_looks.hot_rgb(), [Some(red), None, None, None, None, None, None, Some((0, 0xe0, 0xff))]);
        assert_eq!(d.memory_cues, vec![deck_harness::deck_samples(1.0)]);

        let served = served_cues(&d.hot_cues, &d.memory_cues, &d.cue_looks, d.audio.sample_rate, 2);
        let a = served.iter().find(|c| c.hot == 1).unwrap();
        assert_eq!((a.ms, a.rgb, a.color_code, a.comment.as_str()), (4_000, Some(red), 0x2a, "drop"));
        let m = served.iter().find(|c| c.hot == 0).unwrap();
        assert_eq!((m.ms, m.color_code, m.comment.as_str()), (1_000, 2, "intro"));
        assert!(served.iter().find(|c| c.hot == 2).unwrap().rgb.is_none(), "B has no colour: the default green");

        d.send(ControlEvent::HotCueDelete { slot: 0 });
        d.send(ControlEvent::HotCueSet { slot: 0 });
        assert!(d.hot_cues[0].is_some());
        assert_eq!(d.cue_looks.hot_rgb()[0], None, "a pad set on the deck is a plain cue");
    }
    // Gated: OPENDECK_TEST_RB=/run/media/dan/CDJ1
    #[test]
    fn grid_from_anlz_matches_rekordbox() {
        let Ok(root) = std::env::var("OPENDECK_TEST_RB") else { return };
        let root = std::path::PathBuf::from(root);
        let exp = opendeck_rekordbox::read_export(&root).unwrap();
        let t = exp.tracks.iter().find(|t| t.title.contains("OG Sins")).unwrap();
        let ap = t.analyze_on(&root).unwrap();
        let AnlzLoad { grid, .. } = DeckApp::grid_from_anlz(&ap, 48_000, 2).expect("grid");
        assert!((grid.bpm - 125.0).abs() < 0.5, "bpm {}", grid.bpm);
        assert_eq!(grid.downbeat_offset, 0, "first beat is a downbeat");
        // first beat at 56 ms → 56*48000/1000 = 2688 frames
        assert_eq!(grid.anchor_sample, 2688, "anchor frames");
    }
}

/// MENU → ABOUT: the last row opens the version / support / addresses
/// screen; BACK returns to the list; no setting changes.
#[cfg(test)]
mod about_tests {
    use super::deck_harness::*;
    use super::*;

    #[test]
    fn the_last_menu_row_opens_about_and_back_returns_to_the_list() {
        let mut d = deck(1.0);
        let last = settings::MENU.len() - 1;
        assert_eq!(settings::MENU[last], (settings::Setting::About, "ABOUT"), "ABOUT is the last row");
        assert!(d.settings.value(settings::Setting::About).contains(crate::screen::APP_VERSION));
        d.screen_mode = ScreenMode::Menu;
        let before = d.settings.clone();
        d.apply(Event::Ui(UiEvent::MenuTap(last)));
        assert!(d.about, "ABOUT open");
        assert_eq!(d.settings, before, "no setting changed");
        d.apply(Event::Deck(opendeck_protocol::ControlEvent::Back));
        assert!(!d.about, "BACK closes it");
        assert_eq!(d.screen_mode, ScreenMode::Menu, "back on the list");
        d.apply(Event::Deck(opendeck_protocol::ControlEvent::Back));
        assert_eq!(d.screen_mode, ScreenMode::Playback, "and BACK again leaves MENU");
    }
}

/// rekordbox loops on the deck (#64): a hot loop's pad starts the loop, a
/// memory loop is what RELOOP enters after CALL lands on it.
#[cfg(test)]
mod rekordbox_loop_tests {
    use super::deck_harness::*;
    use super::*;
    use opendeck_protocol::ControlEvent as C;
    use opendeck_rekordbox::fixtures::{anlz_file, pcob, pqtz, FxCue};

    /// The deck's cues and loops from an ANLZ file: hot cue A at 1 s, a hot
    /// loop on C 2–3 s, a memory loop 5–6 s.
    fn analysed() -> AnlzLoad {
        let dat = anlz_file(&[pqtz(120.0, 0, 60),
                              pcob(false, &[FxCue { ms: 5_000, loop_end_ms: Some(6_000), ..Default::default() }]),
                              pcob(true, &[FxCue { hot: 1, ms: 1_000, ..Default::default() },
                                           FxCue { hot: 3, ms: 2_000, loop_end_ms: Some(3_000), ..Default::default() }])]);
        DeckApp::grid_from_anlz_bytes(&dat, None, SR, 2).expect("the analysis")
    }

    fn with(a: AnlzLoad) -> DeckApp {
        let mut d = deck(30.0);
        d.hot_cues = a.hot_cues;
        d.memory_cues = a.memory_cues;
        d.cue_looks = a.looks;
        d
    }

    #[test]
    fn a_hot_loop_pad_starts_the_loop_and_a_hot_cue_pad_just_plays() {
        let a = analysed();
        assert_eq!(a.looks.hot_loop_end[2], Some(deck_samples(3.0)), "C is a loop to 3 s");
        assert_eq!(a.looks.hot_loop_end[0], None, "A is a cue");
        let mut d = with(a);
        d.send(C::HotCueTrigger { slot: 2, held: false });
        assert!(d.audio.loop_active.load(Ordering::Relaxed), "the loop runs");
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(1600) {
            d.run(0.05);
            assert!(d.at() >= 1.95 && d.at() <= 3.05, "inside 2–3 s: {:.2}", d.at());
        }
        d.send(C::Reloop);                                   // EXIT
        d.send(C::HotCueTrigger { slot: 0, held: false });   // A: a plain jump
        assert!(!d.audio.loop_active.load(Ordering::Relaxed));
        d.run(0.6);
        assert!(d.at() > 1.4, "A plays on: {:.2}", d.at());
        // Served on to other players as loops too.
        let served = served_cues(&d.hot_cues, &d.memory_cues, &d.cue_looks, SR, 2);
        assert_eq!(served.iter().find(|c| c.hot == 3).and_then(|c| c.loop_end_ms), Some(3_000));
        assert_eq!(served.iter().find(|c| c.hot == 0).and_then(|c| c.loop_end_ms), Some(6_000));
        // Setting a new cue on C makes it a plain cue.
        d.send(C::HotCueSet { slot: 2 });
        assert_eq!(d.cue_looks.hot_loop_end[2], None);
    }

    #[test]
    fn calling_a_memory_loop_makes_it_the_loop_reloop_enters() {
        let mut d = with(analysed());
        d.send(C::MemoryCueCall { next: true });
        let at = |v: u64| v as f64 / (SR as f64 * 2.0);
        assert!((d.at() - 5.0).abs() < 0.05, "cued at the memory loop: {:.2}", d.at());
        assert!(!d.audio.loop_active.load(Ordering::Relaxed), "not looping yet");
        assert_eq!((at(d.audio.loop_start.load(Ordering::Relaxed)), at(d.audio.loop_end.load(Ordering::Relaxed))), (5.0, 6.0));
        d.send(C::PlayPause);
        d.send(C::Reloop);
        assert!(d.audio.loop_active.load(Ordering::Relaxed), "RELOOP enters it");
    }
}

/// A linked player's stick, over NFS: the rekordbox analysis of a track a
/// load asks the player's dbserver for (cues, loops, colours, phrases),
/// which the player itself does not serve (#64).
#[cfg(test)]
mod player_anlz_tests {
    use super::*;
    use opendeck_rekordbox::fixtures::{anlz_file, pco2, pcob, pqtz, FxCue};

    /// The demo export as a stick, its track 1 analysed with hot cue A at
    /// 10 s, a hot loop on C (20–24 s), a memory point at 1.5 s, and the
    /// demo's own phrases; served by our NFS server on free ports.
    #[test]
    fn a_players_track_brings_its_cues_loops_and_phrases_over_nfs() {
        let dir = tempfile::tempdir().unwrap();
        crate::media::tests::copy_tree(&crate::media::tests::demo_export(), dir.path());
        let export = opendeck_rekordbox::read_export(dir.path()).unwrap();
        let t = export.tracks.iter().find(|t| t.id == 1).unwrap();
        let dat_path = dir.path().join(t.analyze_rel.trim_start_matches('/'));
        let ext_path = dat_path.with_extension("EXT");
        let pssi = opendeck_rekordbox::anlz_section(&std::fs::read(&ext_path).unwrap(), b"PSSI").unwrap().to_vec();
        let (memory, hot) = ([FxCue { ms: 1500, ..Default::default() }],
                             [FxCue { hot: 1, ms: 10_000, ..Default::default() },
                              FxCue { hot: 3, ms: 20_000, loop_end_ms: Some(24_000), ..Default::default() }]);
        std::fs::write(&dat_path, anlz_file(&[pqtz(120.0, 0, 400), pcob(false, &memory), pcob(true, &hot)])).unwrap();
        std::fs::write(&ext_path, anlz_file(&[pco2(false, &memory), pco2(true, &hot), pssi])).unwrap();

        let scanned = opendeck_mediaserver::scan(dir.path(), "STICK").unwrap();
        let server = opendeck_nfs::server::NfsServer::start(scanned.tree, "/C/", 0, 0).unwrap();
        let mut nfs = opendeck_nfs::Nfs::connect_at(std::net::Ipv4Addr::LOCALHOST, server.portmap).unwrap();
        let exports = nfs.exports().unwrap();
        let want: Vec<u8> = "/C/".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();

        let (dat, ext) = player_anlz(&mut nfs, &exports, &want, std::net::Ipv4Addr::LOCALHOST, 1).expect("the analysis");
        let a = DeckApp::grid_from_anlz_bytes(&dat, ext.as_deref(), 48_000, 2).expect("a grid");
        let s = |secs: u64| secs * 48_000 * 2;
        assert_eq!(a.hot_cues[0], Some(s(10)), "hot cue A");
        assert_eq!(a.hot_cues[2], Some(s(20)), "hot cue C (a loop)");
        assert_eq!(a.memory_cues, vec![s(3) / 2], "the memory point at 1.5 s");
        assert!(!a.phrases.is_empty(), "the stick's phrases");
        // The export is read once per player: a second track's lookup uses it.
        assert!(export_cache().lock().unwrap().contains_key(&(std::net::Ipv4Addr::LOCALHOST, want.clone())));
        assert!(player_anlz(&mut nfs, &exports, &want, std::net::Ipv4Addr::LOCALHOST, 999_999).is_none(), "no such track");
    }
}

/// A track loaded from rekordbox over LINK brings its cues: rekordbox has
/// no stick to read ANLZ files from, so they come from its dbserver's cue
/// list (before this, such a load got the beat grid and no cues at all).
#[cfg(test)]
mod rekordbox_link_cue_tests {
    use super::deck_harness::*;
    use super::*;
    use opendeck_dbserver::server::{Library, Server, Track};
    use opendeck_dbserver::Cue;

    /// `secs` of 16-bit stereo silence-with-clicks as a WAV file.
    fn wav(secs: f64) -> Vec<u8> {
        let pcm: Vec<u8> = track(secs).iter().flat_map(|v| ((v * 32767.0) as i16).to_le_bytes()).collect();
        let mut w = Vec::new();
        w.extend(b"RIFF"); w.extend((36 + pcm.len() as u32).to_le_bytes()); w.extend(b"WAVEfmt ");
        w.extend(16u32.to_le_bytes()); w.extend(1u16.to_le_bytes()); w.extend(2u16.to_le_bytes());
        w.extend(SR.to_le_bytes()); w.extend((SR * 4).to_le_bytes()); w.extend(4u16.to_le_bytes()); w.extend(16u16.to_le_bytes());
        w.extend(b"data"); w.extend((pcm.len() as u32).to_le_bytes()); w.extend(pcm);
        w
    }

    /// rekordbox on loopback: its collection's track 5 (with `cues`) over
    /// dbserver, the audio over NFS (export "/"); the deck LOADs it as it
    /// would a track picked in rekordbox's LINK browse.
    fn load_from_rekordbox(cues: Vec<Cue>) -> DeckApp {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("Contents")).unwrap();
        std::fs::write(dir.path().join("Contents/demo.wav"), wav(6.0)).unwrap();
        let beats = (0..12).map(|i| ((i % 4 + 1) as u8, 120.0, 250 + i * 500)).collect();
        let lib = Library { name: "rekordbox".into(), tracks: vec![Track {
            id: 5, title: "Demo".into(), path: "/Contents/demo.wav".into(), beats, cues, ..Default::default()
        }], ..Default::default() };
        let db = Server::start_on(lib.shared(), Arc::new(|| 2), std::net::Ipv4Addr::LOCALHOST, 0, 0).unwrap();
        let nfs = opendeck_nfs::server::NfsServer::start(opendeck_nfs::server::Tree::scan(dir.path()).unwrap(), "/", 0, 0).unwrap();
        let mut d = deck(1.0);
        d.link_ports = LinkPorts { query: db.query_port, portmap: Some(nfs.portmap) };
        d.load_selected(crate::browser::Load::Db { ip: std::net::Ipv4Addr::LOCALHOST, id: 5, title: "Demo".into(), rekordbox: true, sd: false }).unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        while d.fetch_rx.is_some() && Instant::now() < end { d.poll_fetch(); std::thread::sleep(Duration::from_millis(2)); }
        assert!(d.fetch_rx.is_none(), "the load finished");
        assert!(d.path.to_string_lossy().ends_with("demo.wav"), "the track loaded: {}", d.path.display());
        d
    }

    #[test]
    fn a_track_loaded_from_rekordbox_brings_its_memory_and_hot_cues() {
        let blue = (0x30, 0x5a, 0xff);
        let d = load_from_rekordbox(vec![
            Cue { hot: 0, ms: 5_000, ..Default::default() },
            Cue { hot: 0, ms: 250, color_code: 2, comment: "start".into(), ..Default::default() },
            Cue { hot: 1, ms: 2_000, rgb: Some(blue), color_code: 0x09, comment: "drop".into(), ..Default::default() },
            Cue { hot: 2, ms: 3_500, loop_end_ms: Some(4_000), rgb: Some((0xff, 0x8c, 0)), ..Default::default() },
        ]);
        let s = |ms: u64| ms * d.audio.sample_rate as u64 / 1000 * d.audio.channels as u64;
        assert_eq!(d.memory_cues, vec![s(250), s(5_000)], "both memory points, in order");
        assert_eq!(d.transport.cue_point, s(250), "the first memory point is the load cue");
        assert_eq!(d.hot_cues[0], Some(s(2_000)), "hot cue A");
        assert_eq!(d.hot_cues[1], Some(s(3_500)), "hot cue B");
        assert!(d.hot_cues[2..].iter().all(Option::is_none));
        assert_eq!(d.cue_looks.hot_rgb()[0], Some(blue), "A's colour");
        assert_eq!(d.cue_looks.hot[0].comment, "drop");
        assert_eq!(d.cue_looks.hot_loop_end[1], Some(s(4_000)), "B is a hot loop");
        assert_eq!(d.cue_looks.memory_at(s(250)).map(|l| (l.code, l.comment.as_str())), Some((2, "start")));
        assert!((d.beat_grid.as_ref().expect("a grid").bpm - 120.0).abs() < 0.01, "rekordbox's grid");
    }

    #[test]
    fn a_track_without_cues_from_rekordbox_loads_with_its_grid() {
        let d = load_from_rekordbox(Vec::new());
        assert!(d.memory_cues.is_empty());
        assert!(d.hot_cues.iter().all(Option::is_none));
        assert!((d.beat_grid.as_ref().expect("a grid").bpm - 120.0).abs() < 0.01, "rekordbox's grid");
    }
}

/// Live stems (`livestems`): a player's lookup of a served track's
/// `/CDJMODS/live/<id>` starts a split it reads while it runs.  The banks
/// live in the app's cache, one folder per served folder, served as
/// `/CDJMODS` (or as `/CDJMODS/live` inside a stick's own `CDJMODS`, so its
/// prepared banks stay served).  Only with a separation model and not on
/// a Pi by default ([`livestems::enabled`]); then players split themselves.
fn serve_live_stems(root: &std::path::Path, nfs: &opendeck_nfs::server::NfsServer, files: &[(u32, std::path::PathBuf)]) {
    use std::hash::{Hash, Hasher};
    if !livestems::enabled() {
        log::info!("media server: no live stems (no separation model, a Pi, or OPENDECK_LIVE_STEMS=0)");
        return;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()).hash(&mut h);
    let mods = livestems::cache_dir(&link_cache_dir()).join(format!("{:016x}", h.finish())).join("CDJMODS");
    let own_mods = root.join("CDJMODS").is_dir();
    // Experimental: finished splits also as standard banks in our index, for
    // readers that only know the spec (a folder with its own CDJMODS keeps
    // its index as it is).
    let publish = (std::env::var("OPENDECK_LIVE_STEMS_PUBLISH").is_ok_and(|v| v == "1") && !own_mods).then(|| root.to_path_buf());
    let res = (|| -> Result<()> {
        let live = livestems::LiveStems::start_publishing(mods.clone(), files, livestems::model_split(), publish)?;
        if own_mods { nfs.tree.overlay("CDJMODS/live", &mods.join("live"))?; } else { nfs.tree.overlay("CDJMODS", &mods)?; }
        nfs.tree.on_miss(live.hook());
        if std::env::var("OPENDECK_LIVE_STEMS_ALL").is_ok_and(|v| v == "1") { live.request_all(); }
        Ok(())
    })();
    match res {
        Ok(()) => log::info!("media server: live stems from {}", mods.display()),
        Err(e) => log::warn!("media server: no live stems: {e:#}"),
    }
}

#[cfg(test)]
mod nfs_link_tests {
    // Gated: OPENDECK_TEST_NFS=192.168.68.58 (a linked XDJ with a USB)
    #[test]
    fn browse_linked_library_over_nfs() {
        let Ok(ip) = std::env::var("OPENDECK_TEST_NFS") else { return };
        let ip: std::net::Ipv4Addr = ip.parse().unwrap();
        let mut nfs = opendeck_nfs::Nfs::connect(ip).expect("connect");
        let root = nfs.mount_usb().expect("mount");
        let (fh, size) = nfs.lookup_path(&root, "PIONEER/rekordbox/export.pdb").expect("lookup");
        let bytes = nfs.read_file(&fh, size).expect("read pdb");
        assert_eq!(bytes.len() as u32, size, "read whole pdb");
        let exp = opendeck_rekordbox::read_export_from(
            &mut std::io::Cursor::new(bytes),
            std::path::PathBuf::from("nfs://linked"),
        ).expect("parse over-the-wire pdb");
        assert!(exp.tracks.len() > 200, "tracks: {}", exp.tracks.len());
        println!("OK: browsed {} tracks + {} playlists off the XDJ over NFS",
            exp.tracks.len(), exp.playlists.len());
    }
}

#[cfg(test)]
mod nfs_load_tests {
    // Gated: OPENDECK_TEST_NFS=192.168.68.58
    #[test]
    fn load_track_audio_and_anlz_over_nfs() {
        let Ok(ip) = std::env::var("OPENDECK_TEST_NFS") else { return };
        let ip: std::net::Ipv4Addr = ip.parse().unwrap();
        let mut nfs = opendeck_nfs::Nfs::connect(ip).unwrap();
        let root = nfs.mount_usb().unwrap();

        // Parse the library off the wire, pick an mp3 track we know.
        let (fh, size) = nfs.lookup_path(&root, "PIONEER/rekordbox/export.pdb").unwrap();
        let pdb = nfs.read_file(&fh, size).unwrap();
        let exp = opendeck_rekordbox::read_export_from(
            &mut std::io::Cursor::new(pdb), std::path::PathBuf::from("nfs")).unwrap();
        let t = exp.tracks.iter().find(|t| t.title.contains("OG Sins")).unwrap();
        println!("track: {} — {}  {}", t.artist, t.title, t.rel_path);

        // Read the audio file over NFS and decode from memory.
        let (afh, asize) = nfs.lookup_path(&root, &t.rel_path).expect("audio lookup");
        let audio = nfs.read_file(&afh, asize).unwrap();
        assert_eq!(audio.len() as u32, asize);
        let ext = t.rel_path.rsplit('.').next();
        let (samples, sr, ch, _tags) = crate::audio::decode_bytes(audio, ext).expect("decode over-wire audio");
        assert!(samples.len() > sr as usize * ch, "> 1s of audio decoded");
        let secs = samples.len() as f64 / ch as f64 / sr as f64;

        // Read the ANLZ over NFS and parse the beat grid.
        let (nfh, nsize) = nfs.lookup_path(&root, &t.analyze_rel).expect("anlz lookup");
        let anlz = nfs.read_file(&nfh, nsize).unwrap();
        let a = opendeck_rekordbox::read_anlz_from(&mut std::io::Cursor::new(anlz)).unwrap();
        assert!(!a.beats.is_empty());
        println!("OK over NFS: decoded {secs:.0}s @ {sr}Hz/{ch}ch, {} beats @ {:.1} BPM",
            a.beats.len(), a.beats[0].bpm);
    }
}

// ── iOS entry point ───────────────────────────────────────────────────────────
//
// Built into the staticlib and called from the Xcode app's `main.m`.  winit's
// `EventLoop::run_app` drives `UIApplicationMain` internally and never returns.
// Resource paths resolve against the app bundle (the process's working dir on
// iOS); see ios/README.md.
#[cfg(target_os = "ios")]
#[no_mangle]
pub extern "C" fn freedj_ios_main() {
    init_logging();

    // iOS gives the process no useful working directory, so every relative path
    // the desktop build uses (the track, `reference/photos/...`) would miss.
    // Resources live flat inside `freedj.app`, which is the executable's parent
    // — chdir there and the existing relative paths resolve against the bundle.
    let bundle = std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from));
    match &bundle {
        Some(dir) => {
            let _ = std::env::set_current_dir(dir);
            log::info!("bundle: {}", dir.display());
        }
        None => log::warn!("could not locate the app bundle — relative resources will not resolve"),
    }

    // Demo config: portrait iPad chrome, player 3 (the ADK-1000 is a drop-in
    // "deck 3" next to CDJs 1-2, so 3 avoids the default collision) — and 4 on
    // an iPhone, so an iPad and an iPhone on one network see each other
    // (same-numbered players drop each other's packets).  Link send on.
    // OPENDECK_PLAYER overrides, matching the desktop `--player` arg; otherwise
    // the MENU's persisted PLAYER No. (seeded on first run).
    // The CDJ player's iPad chrome is portrait; without it the app is landscape.
    if cdj_enabled() { std::env::set_var("OPENDECK_PORTRAIT", "1"); }
    let player: Option<u8> = std::env::var("OPENDECK_PLAYER").ok().and_then(|v| v.parse().ok());
    let default_player = if unsafe { freedj_is_phone() } { 4 } else { 3 };

    // Music lives in Documents (shared with the Files app, so the user drops
    // tracks in there).  The bundled demo track is copied in once — if the user
    // deletes it, it stays gone (the marker remembers the seeding).
    let docs = taglist::documents_dir();
    // Without the CDJ player there is no track to seed or load.
    if cdj_enabled() { if let Some((t, name)) = bundle.as_deref().and_then(bundled_track).and_then(|t| t.file_name().map(|n| (t.clone(), n.to_os_string()))) {
        let marker = docs.join(".seeded");
        if !marker.exists() {
            let dst = docs.join(name);
            match std::fs::copy(&t, &dst) {
                Ok(_)  => { log::info!("seeded {}", dst.display()); let _ = std::fs::write(&marker, b""); }
                Err(e) => log::warn!("seeding {}: {e}", dst.display()),
            }
        }
    } }
    let track = if cdj_enabled() { first_audio_in(&docs) } else { None };
    match &track {
        Some(t) => log::info!("track: {}", t.display()),
        None => log::info!("no audio in Documents — booting to an empty deck; add tracks via the Files app"),
    }
    if let Err(e) = run(Config { track, player, default_player, deck_channel: 0, link_send: true, browse_root: Some(docs), autoplay: false, controllers: None, host: None }) {
        log::error!("freedj_ios_main: {e:#}");
    }
}

/// The audio file shipped in the app bundle (bundle-track.sh copies one in).
#[cfg(target_os = "ios")]
fn bundled_track(bundle: &std::path::Path) -> Option<PathBuf> { first_audio_in(bundle) }

/// First playable audio file in `dir`, sorted for a stable pick.
#[cfg(any(target_os = "ios", target_os = "android"))]
fn first_audio_in(dir: &std::path::Path) -> Option<PathBuf> {
    const EXTS: [&str; 6] = ["mp3", "m4a", "aac", "wav", "aiff", "flac"];
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| EXTS.contains(&e.to_ascii_lowercase().as_str()))
        })
        .collect();
    found.sort();
    found.into_iter().next()
}

/// Where the Link media cache lives: one analysis record per track, shared by
/// the deck's loads and the media server (`opendeck_mediaserver`).
fn link_cache_dir() -> std::path::PathBuf { taglist::app_data_dir().join("linkcache") }

/// Start the Link media-source services over `root`: NFSv2 (portmap 111,
/// nfsd 2049, export "/C/") for the audio and dbserver (12523 + ephemeral) for
/// browsing.  The library starts as file names; a background thread fills in
/// tags, duration, tempo, grid and waveforms per track (cached in the app data
/// dir, so only the first launch pays).  Returns the number of tracks served.
fn start_media_server(root: &std::path::Path, player: opendeck_dbserver::server::DeviceNumber, link: &prodj::LinkState) -> Result<u32> {
    use opendeck_dbserver::server::Server as DbServer;
    use opendeck_nfs::server::NfsServer;
    let scanned = opendeck_mediaserver::scan(root, "OpenDeck")?;
    let n = scanned.files.len() as u32;
    // Our status reports a loaded file by its ID here, so peers can look it up.
    if let Ok(mut m) = link.served.lock() {
        m.extend(scanned.files.iter().map(|(id, p)| (std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()), *id)));
    }
    let nfs = NfsServer::start(scanned.tree, "/C/", 111, 2049)?;
    serve_live_stems(root, &nfs, &scanned.files);
    let db = DbServer::start_on(Arc::clone(&scanned.library), player, prodj::media_bind_ip(), 0, opendeck_dbserver::PORT_QUERY)?;
    if let Ok(mut l) = link.library.lock() { *l = Some(Arc::clone(&scanned.library)); }
    log::info!("media server: {n} tracks under {} — nfs portmap {} nfsd {}, dbserver {}", root.display(), nfs.portmap, nfs.nfsd, db.db_port);
    opendeck_mediaserver::start_analysis(scanned.library, scanned.files, Some(link_cache_dir()))?;
    Ok(n)
}

#[cfg(test)]
mod slip_hold_tests {
    use super::*;

    /// A held SLIP action's shadow runs on at the fader's speed: 2 s held
    /// at 48 kHz stereo, +10 %, from 10 s, lands at 12.2 s.
    #[test]
    fn the_shadow_runs_at_the_fader_speed() {
        let t0 = Instant::now();
        let per_sec = 48_000.0 * 2.0 * 1.1;
        let h = SlipHold { pos: 10.0 * 96_000.0, since: t0, per_sec, hot: Some(0) };
        let at = h.shadow(t0 + Duration::from_secs(2)) / 96_000.0;
        assert!((at - 12.2).abs() < 1e-9, "{at}");
        assert_eq!(h.shadow(t0), h.pos);
    }
}

/// A whole deck with no window and no sound card, for tests of what the
/// user sees: send it the events a key or pad sends, let it play in real
/// time, read the deck state back.  The audio is the real processor and
/// stretcher; a stand-in device pulls the output at real time.
#[cfg(test)]
pub(crate) mod deck_harness {
    use super::*;

    pub const SR: u32 = 48_000;

    /// A deck holding `secs` of a 120 BPM click track (a beat every 0.5 s),
    /// paused at the start, with QUANTIZE off unless a test turns it on.
    pub fn deck(secs: f64) -> DeckApp {
        static DATA: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let dir = DATA.get_or_init(|| {
            let d = tempfile::tempdir().unwrap();
            std::env::set_var("XDG_DATA_HOME", d.path());   // settings / tags never touch the real ones
            d
        });
        let frames = (secs * SR as f64) as usize;
        let samples: Vec<f32> = (0..frames).flat_map(|n| {
            let v = if n % (SR as usize / 2) < 200 { 0.5 } else { 0.01 };
            [v, v]
        }).collect();
        deck_with(AudioHandle::open_test(samples, SR).unwrap(), dir.path())
    }

    /// The test track `deck` plays: a click every half second over a quiet
    /// bed (never silent), `secs` long at [`SR`].
    pub fn track(secs: f64) -> Vec<f32> {
        let frames = (secs * SR as f64) as usize;
        (0..frames).flat_map(|n| {
            let v = if n % (SR as usize / 2) < 200 { 0.5 } else { 0.01 };
            [v, v]
        }).collect()
    }

    /// A deck on a given audio handle (a latency test's traced device).
    pub fn deck_on(audio: AudioHandle) -> DeckApp {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_DATA_HOME", dir.path());
        let path = dir.keep();
        deck_with(audio, &path)
    }

    fn deck_with(audio: AudioHandle, dir: &std::path::Path) -> DeckApp {
        let grid = BeatGrid::new_constant(0, 120.0);
        let (_tx, rx) = mpsc::channel();
        let mut settings = settings::Settings { quantize: false, ..Default::default() };
        settings.stems = false;
        let mut d = DeckApp::new(
            dir.join("none.wav"), Some(dir.to_path_buf()),
            WaveformCache { columns: Vec::new(), sample_rate: SR, hop_size: 512 },
            audio, Some(grid.clone()),
            Arc::new(AtomicU32::new(1f32.to_bits())), Arc::new(AtomicU32::new(0)), Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)),
            prodj::LinkState::new(4), Arc::new(arc_swap::ArcSwap::from_pointee(Some(grid))),
            Arc::new(AtomicBool::new(false)), rx, Arc::new(surface::Indicators::default()), settings,
        );
        d.tick();
        d
    }

    impl DeckApp {
        /// What a frame does to the playhead, without drawing: follow the
        /// audible position.
        pub fn tick(&mut self) {
            self.jog_idle();
            let raw = self.audio.position.load(Ordering::Relaxed);
            let fl = self.audio.in_flight.load(Ordering::Relaxed);
            self.smoothed_pos = self.heard_pos(raw, fl);
        }

        /// Let the deck run for `secs`, ticking as frames would.
        pub fn run(&mut self, secs: f64) {
            let end = Instant::now() + Duration::from_secs_f64(secs);
            while Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
                self.tick();
            }
        }

        /// Send one control event, as a key, pad or controller would.
        pub fn send(&mut self, e: ControlEvent) { self.apply(Event::Deck(e)); self.tick(); }

        /// The audible position in seconds.
        pub fn at(&self) -> f64 { self.smoothed_pos / (SR as f64 * 2.0) }
        /// Seconds → interleaved samples.
        pub fn samples(secs: f64) -> u64 { (secs * SR as f64) as u64 * 2 }
    }

    /// Seconds → interleaved samples at the harness rate.
    pub fn deck_samples(secs: f64) -> u64 { DeckApp::samples(secs) }
}

/// The deck's controls end to end, through the harness: each test is what a
/// DJ does and what they hear.
#[cfg(test)]
mod deck_tests {
    use super::deck_harness::*;
    use super::*;
    use opendeck_protocol::ControlEvent as C;

    /// Load time, end to end: LOAD the bundled 8:47 MP3 through the real
    /// loader thread into a 48 kHz deck (so it is resampled, as on most
    /// devices).  It must be playable — PLAY moves the playhead — within
    /// `BUDGET_MS`, long before the whole track is in.  Measured on a desktop
    /// debug build: playable in ~20–35 ms, whole track in ~1 s.  The budget
    /// leaves room for slow CI machines; a regression to decoding the whole
    /// track first (seconds) still fails it.  Times print with --nocapture.
    /// WAVEFORM DIVISIONS → PHRASE: a loaded track with no rekordbox
    /// analysis gets OpenDeck's own phrases once the whole track is in:
    /// spans in order, inside the track, each with a label and a colour, and
    /// the snapshot hands them to the screen.
    #[test]
    fn a_loaded_track_gets_its_phrases_for_the_screen() {
        let mp3 = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../amplificate.mp3");
        let mut d = deck(2.0);
        assert!(d.phrases.is_empty());
        d.load_track(&mp3, None).unwrap();
        let t0 = Instant::now();
        while d.fetch_rx.is_some() && t0.elapsed() < Duration::from_secs(60) {
            d.poll_fetch();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(d.phrases.len() >= 4, "{} phrases", d.phrases.len());
        assert_eq!(d.phrases_src, Some(phrases::Source::OpenDeck));
        let total = d.audio.len() as u64;
        for w in d.phrases.windows(2) { assert!(w[0].end <= w[1].start, "in order, not overlapping"); }
        assert!(d.phrases.iter().all(|p| p.start < p.end && p.end <= total && !p.label.is_empty()));
        assert!(d.phrases.iter().any(|p| p.label.starts_with("Intro")), "{:?}", d.phrases.iter().map(|p| &p.label).collect::<Vec<_>>());
        assert_eq!(d.settings.divisions, settings::Divisions::Phrase);
    }

    #[test]
    fn a_long_mp3_is_playable_within_the_load_budget() {
        const BUDGET_MS: u128 = 500;
        let mp3 = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../amplificate.mp3");
        let mut d = deck(2.0);
        let t0 = Instant::now();
        d.load_track(&mp3, None).unwrap();
        let mut playable = None;
        while d.fetch_rx.is_some() && t0.elapsed() < Duration::from_secs(60) {
            d.poll_fetch();
            if playable.is_none() && d.loading.is_none() && d.path == mp3 { playable = Some(t0.elapsed()); }
            std::thread::sleep(Duration::from_millis(1));
        }
        let whole = t0.elapsed();
        let playable = playable.expect("the track became playable");
        eprintln!("load: playable in {} ms, whole track in {} ms", playable.as_millis(), whole.as_millis());
        assert!(d.audio.complete.load(Ordering::Relaxed), "the whole track streamed in");
        let secs = d.audio.len() as f64 / (SR as f64 * 2.0);
        assert!((secs - 527.3).abs() < 1.0, "8:47 at the deck rate: {secs:.1}s");
        assert!(playable.as_millis() < BUDGET_MS, "playable in {} ms (budget {BUDGET_MS} ms)", playable.as_millis());
        assert!(playable * 4 < whole, "playable ({} ms) well before the whole track ({} ms)", playable.as_millis(), whole.as_millis());

        // And it plays from the cue.
        let cue = d.at();
        d.send(C::PlayPause);
        d.run(0.3);
        assert!(d.at() > cue + 0.1, "PLAY moves the playhead: {cue:.2}s → {:.2}s", d.at());
    }

    /// Loading a track never splits it: the split waits until the DJ opens
    /// the stems (here the XDJ's STEMS pad mode), then starts once.
    #[test]
    fn a_split_waits_for_the_stems_to_be_opened() {
        let _decks = stemdclient::TEST_DECKS.lock().unwrap_or_else(|e| e.into_inner());
        let mut d = deck(2.0);
        d.settings.stems = true;
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("t.wav");
        super::stream_load_tests::wav(&wav, SR, 6.0, 0.0);
        let prep = Prep { deck_sr: SR, deck_ch: 2, auto_cue: false, auto_cue_level_db: -48.0,
                          cache_dir: dir.path().join("cache"), link: None, load_gen: Arc::new(AtomicU64::new(0)), gen: 0 };
        let (tx, rx) = mpsc::channel();
        DeckApp::prepare_local(prep, wav, None, &tx).unwrap();
        drop(tx);
        // The whole stream (the last piece looks for prepared stems).
        for m in rx {
            match m {
                LoadMsg::Ready(p) => d.apply_prepared(p).unwrap(),
                LoadMsg::Grow(g) => d.apply_grow(g),
                LoadMsg::Failed(e) => panic!("{e:#}"),
            }
        }
        for _ in 0..200 { d.poll_stems(); if d.stems_rx.is_none() { break; } std::thread::sleep(Duration::from_millis(5)); }
        assert!(!d.stems_split_tried, "no split on load");
        d.poll_stems();
        assert!(!d.stems_split_tried, "still none with the stems closed");
        d.perform_mode = PerformMode::Stems;
        d.poll_stems();
        assert!(d.stems_split_tried, "opening the stems starts the split");
        let job = d.stems_job.as_ref().expect("a split job");
        assert!(job.playhead.as_ref().is_some_and(|p| Arc::ptr_eq(p, &d.audio.position)), "the split follows the deck's playhead");
    }

    /// STEMS opened on a track with no stems, with a stemd server on the
    /// network: the deck asks it (no model here), the stems it plays come
    /// from the server's split, the stretch at the playhead first; without
    /// a server it falls back to its own split (none possible here: NONE).
    #[test]
    fn opening_stems_plays_stems_from_a_stemd_server() {
        let _decks = stemdclient::TEST_DECKS.lock().unwrap_or_else(|e| e.into_inner());
        static LOCAL: AtomicBool = AtomicBool::new(false);
        static SPLITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let fake: livestems::SplitFn = Arc::new(|t, job, bank| {
            SPLITS.fetch_add(1, Ordering::Relaxed);
            let ps = stems::PAGE;
            let n = t.len().div_ceil(ps);
            let mut done = vec![false; n];
            while let Some(p) = {
                let at = (job.playhead.as_ref().unwrap().load(Ordering::Relaxed) as usize / ps).min(n - 1);
                (at..n).chain(0..at).find(|&p| !done[p])
            } {
                if job.cancel.load(Ordering::Relaxed) { anyhow::bail!("cancelled"); }
                let (a, b) = (p * ps, ((p + 1) * ps).min(t.len()));
                let q = |k: f32| -> Vec<i16> { t[a..b].iter().map(|v| (v * k / stems::SPLIT_SCALE * 32768.0).round() as i16).collect() };
                bank.write(a, [&q(0.5), &q(0.25), &q(0.25)]);
                done[p] = true;
                std::thread::sleep(Duration::from_millis(4));   // about a second for the track: slow enough to watch
            }
            Ok(())
        });
        let resample: opendeck_stemd::Resample = Arc::new(|x, f, t| audio::resample_interleaved(x, 2, f, t).unwrap());
        let srv = opendeck_stemd::start(opendeck_stemd::Config { port: 0, advertise: false, resample, version: "test".into() },
                                        Arc::new(stemdsrv::ModelSplitter::with(fake, &LOCAL))).unwrap();

        let load = |d: &mut DeckApp, dir: &std::path::Path| {
            let wav = dir.join("t.wav");
            super::stream_load_tests::wav(&wav, SR, 20.0, 0.0);
            let prep = Prep { deck_sr: SR, deck_ch: 2, auto_cue: false, auto_cue_level_db: -48.0,
                              cache_dir: dir.join("cache"), link: None, load_gen: Arc::new(AtomicU64::new(0)), gen: 0 };
            let (tx, rx) = mpsc::channel();
            DeckApp::prepare_local(prep, wav, None, &tx).unwrap();
            drop(tx);
            // The whole stream: playable first, then the rest grows in.
            for m in rx {
                match m {
                    LoadMsg::Ready(p) => d.apply_prepared(p).unwrap(),
                    LoadMsg::Grow(g) => d.apply_grow(g),
                    LoadMsg::Failed(e) => panic!("{e:#}"),
                }
            }
            assert!(d.audio.complete.load(Ordering::Relaxed), "the whole track is in");
            for _ in 0..400 { d.poll_stems(); if d.stems_rx.is_none() { break; } std::thread::sleep(Duration::from_millis(5)); }
        };

        // With the server: the deck's bank fills from it, from the playhead.
        *stemdclient::TEST_SERVER.lock().unwrap() = Some(format!("127.0.0.1:{}", srv.port).parse().unwrap());
        let mut d = deck(2.0);
        d.settings.stems = true;
        let dir = tempfile::tempdir().unwrap();
        load(&mut d, dir.path());
        d.audio.seek(DeckApp::samples(12.0));   // needle search to 12 s
        d.run(0.05);
        d.perform_mode = PerformMode::Stems;
        d.poll_stems();
        assert!(d.stems_split_tried, "opening the stems asks for them");
        let t0 = Instant::now();
        let mut early = false;
        while d.stems_rx.is_some() {
            d.poll_stems();
            if let Some(b) = d.audio.stems.bank() { early |= !b.complete() && b.ready_at(DeckApp::samples(12.0) as usize); }
            assert!(t0.elapsed() < Duration::from_secs(30), "stems from the server");
            std::thread::sleep(Duration::from_millis(2));
        }
        *stemdclient::TEST_SERVER.lock().unwrap() = None;
        let bank = d.audio.stems.bank().expect("the deck plays a bank");
        assert!(bank.complete() && bank.is_for(&d.audio.current()));
        assert!(early, "the stems at the playhead were playing before the split was done");
        let track = d.audio.current();
        let drums = bank.stem_levels(0);
        let worst = track.iter().zip(&drums).skip(SR as usize).take(track.len() - 2 * SR as usize).map(|(m, x)| (m * 0.5 - x).abs()).fold(0f32, f32::max);
        assert!(worst < 2e-3, "the server's drums: off by {worst}");
        assert_eq!(d.stems_view().state, snapshot::StemsState::Ready);
        assert_eq!(SPLITS.load(Ordering::Relaxed), 1, "one split on the server, for the whole track");

        // Without one (and no model here): nothing to play, NONE.
        let mut d = deck(2.0);
        d.settings.stems = true;
        let dir = tempfile::tempdir().unwrap();
        load(&mut d, dir.path());
        d.perform_mode = PerformMode::Stems;
        d.poll_stems();
        let t0 = Instant::now();
        while d.stems_rx.is_some() { d.poll_stems(); assert!(t0.elapsed() < Duration::from_secs(10)); std::thread::sleep(Duration::from_millis(2)); }
        assert!(d.audio.stems.bank().is_none());
        assert_eq!(d.stems_view().state, snapshot::StemsState::None);
    }

    /// The stem model stays loaded while STEMS is open (the next track's
    /// split starts without the load) and is let go once the panel has
    /// been closed a while with no split running.
    #[test]
    fn the_stem_model_is_released_once_stems_close() {
        let mut d = deck(2.0);
        d.settings.stems = true;
        d.stems_model_held = true;
        d.perform_mode = PerformMode::Stems;
        d.release_idle_model();
        assert!(d.stems_model_held && d.stems_model_idle.is_none(), "kept while STEMS is open");
        d.perform_mode = PerformMode::HotCue;
        d.release_idle_model();
        assert!(d.stems_model_held && d.stems_model_idle.is_some(), "kept for a while after closing");
        d.stems_model_idle = Some(Instant::now() - Duration::from_secs(11));
        d.release_idle_model();
        assert!(!d.stems_model_held, "released after 10 s closed");
    }

    /// KEY SHIFT sets the audio's semitones (an octave at most), leaves the
    /// tempo alone, and a new track starts in its own key.
    #[test]
    fn key_shift_moves_the_key_not_the_tempo_and_resets_on_load() {
        let mut d = deck(2.0);
        let speed = d.audio.speed.load(Ordering::Relaxed);
        d.send(C::KeyShift { semitones: 2 });
        assert_eq!(d.audio.key_shift.load(Ordering::Relaxed), 2);
        assert_eq!(d.audio.speed.load(Ordering::Relaxed), speed, "tempo untouched");
        d.send(C::KeyShift { semitones: -40 });
        assert_eq!(d.audio.key_shift.load(Ordering::Relaxed), -12, "an octave down at most");
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("t.wav");
        super::stream_load_tests::wav(&wav, SR, 6.0, 0.0);
        let prep = Prep { deck_sr: SR, deck_ch: 2, auto_cue: false, auto_cue_level_db: -48.0,
                          cache_dir: dir.path().join("cache"), link: None, load_gen: Arc::new(AtomicU64::new(0)), gen: 0 };
        let (tx, rx) = mpsc::channel();
        DeckApp::prepare_local(prep, wav, None, &tx).unwrap();
        drop(tx);
        let Some(LoadMsg::Ready(p)) = rx.into_iter().next() else { panic!("loaded") };
        d.apply_prepared(p).unwrap();
        assert_eq!(d.audio.key_shift.load(Ordering::Relaxed), 0, "a new track is in its own key");
    }

    fn near(got: f64, want: f64, what: &str) {
        assert!((got - want).abs() < 0.15, "{what}: at {got:.2}s, want {want:.2}s");
    }

    #[test]
    fn slip_returns_after_a_held_hot_cue_and_not_without_slip() {
        let mut d = deck(30.0);
        d.send(C::Play);
        d.run(1.0);
        d.send(C::HotCueSet { slot: 0 });
        let cue = d.at();
        d.run(1.0);
        // SLIP on: hold A for a second, let go: back where the track would be.
        d.send(C::SlipToggle);
        let before = d.at();
        d.send(C::HotCueTrigger { slot: 0, held: true });
        near(d.at(), cue, "the pad jumps to its cue");
        d.run(1.0);
        d.send(C::HotCueRelease { slot: 0 });
        near(d.at(), before + 1.0, "SLIP: release returns to the shadow");
        // SLIP off: the hot cue latches, the release changes nothing.
        d.send(C::SlipToggle);
        d.send(C::HotCueTrigger { slot: 0, held: true });
        d.run(0.5);
        d.send(C::HotCueRelease { slot: 0 });
        near(d.at(), cue + 0.5, "no SLIP: plays on from the cue");
    }

    #[test]
    fn slip_returns_after_a_loop() {
        let mut d = deck(30.0);
        d.send(C::Play);
        d.run(1.0);
        d.send(C::SlipToggle);
        d.send(C::LoopIn);
        let start = d.at();
        d.run(0.5);
        d.send(C::LoopOut);
        let out = d.at();
        d.run(1.5);
        assert!(d.at() >= start - 0.05 && d.at() <= out + 0.05, "looping between {start:.2} and {out:.2}, at {:.2}", d.at());
        d.send(C::Reloop);   // exit
        near(d.at(), out + 1.5, "SLIP: the loop's exit returns to the shadow");
    }

    #[test]
    fn slip_returns_after_a_vinyl_scratch() {
        let mut d = deck(30.0);
        d.settings.jog_vinyl = true;
        d.send(C::Play);
        d.run(1.0);
        d.send(C::SlipToggle);
        let before = d.at();
        d.send(C::JogTouch { touched: true });
        d.run(1.0);
        d.send(C::JogTouch { touched: false });
        near(d.at(), before + 1.0, "SLIP: the platter's release returns to the shadow");
        assert!(d.audio.playing.load(Ordering::Relaxed), "and plays on");
    }

    #[test]
    fn a_manual_loop_plays_between_in_and_out() {
        let mut d = deck(30.0);
        d.send(C::Play);
        d.run(1.0);
        d.send(C::LoopIn);
        let start = d.at();
        d.run(0.6);
        d.send(C::LoopOut);
        let out = d.at();
        assert!(d.audio.loop_active.load(Ordering::Relaxed), "OUT closes the loop");
        let mut seen_wrap = false;
        for _ in 0..30 {
            d.run(0.05);
            assert!(d.at() >= start - 0.05 && d.at() <= out + 0.05, "inside the loop: {:.2} not in {start:.2}..{out:.2}", d.at());
            if d.at() < start + 0.2 { seen_wrap = true; }
        }
        assert!(seen_wrap, "the loop went round");
    }

    #[test]
    fn tempo_range_keeps_the_fader_still() {
        let mut d = deck(5.0);
        d.send(C::TempoFader { position: 0.25 });   // half way down
        let fader = |d: &DeckApp| input::speed_to_fader(f32::from_bits(d.fader_speed.load(Ordering::Relaxed)), d.settings.tempo_range);
        let before = fader(&d);
        for _ in 0..4 {
            d.apply(Event::Ui(UiEvent::CycleSetting(settings::Setting::TempoRange)));
            assert!((fader(&d) - before).abs() < 1e-4, "fader moved on range {}", d.settings.tempo_range);
            let pct = (f32::from_bits(d.fader_speed.load(Ordering::Relaxed)) - 1.0) * 100.0;
            let want = if d.settings.tempo_range >= 0.99 { 50.0 } else { d.settings.tempo_range * 50.0 };
            assert!((pct - want).abs() < 0.01, "tempo follows the range: {pct}% on {}", d.settings.tempo_range);
        }
    }

    // ── Loops and SLIP: the paths the tests above don't walk ────────────────

    fn looping(d: &DeckApp) -> bool { d.audio.loop_active.load(Ordering::Relaxed) }

    /// A manual loop between `a` s and `a + len` s of a playing deck.
    fn manual_loop(d: &mut DeckApp, len: f64) -> (f64, f64) {
        d.send(C::LoopIn);
        let start = d.at();
        d.run(len);
        d.send(C::LoopOut);
        (start, d.at())
    }

    fn stays_inside(d: &mut DeckApp, start: f64, out: f64, secs: f64) {
        let t0 = Instant::now();
        while t0.elapsed().as_secs_f64() < secs {
            d.run(0.05);
            assert!(d.at() >= start - 0.05 && d.at() <= out + 0.05, "inside {start:.2}..{out:.2}: at {:.2}", d.at());
        }
    }

    /// RELOOP/EXIT without SLIP: EXIT plays on out of the loop; RELOOP jumps
    /// back to its start and loops it again.
    #[test]
    fn exit_plays_on_and_reloop_goes_back_into_the_loop() {
        let mut d = deck(30.0);
        d.send(C::Play);
        d.run(1.0);
        let (start, out) = manual_loop(&mut d, 0.6);
        d.run(0.7);
        d.send(C::Reloop);                                    // EXIT
        assert!(!looping(&d), "EXIT leaves the loop");
        let at_exit = d.at();
        assert!(at_exit >= start - 0.05 && at_exit <= out + 0.05, "no jump on EXIT without SLIP: {at_exit:.2}");
        d.run(1.0);
        assert!(d.at() > at_exit + 0.8 && d.at() > out, "plays on past the out point: {:.2}", d.at());
        d.send(C::Reloop);                                    // RELOOP
        assert!(looping(&d), "RELOOP runs the loop again");
        near(d.at(), start, "RELOOP jumps to the loop's start");
        stays_inside(&mut d, start, out, 1.2);
    }

    /// LOOP OUT with no IN before it (or at the IN point) makes no loop.
    #[test]
    fn loop_out_without_a_loop_in_does_nothing() {
        let mut d = deck(30.0);
        d.send(C::Play);
        d.run(0.5);
        d.send(C::LoopOut);
        assert!(!looping(&d));
        d.run(0.5);
        assert!(d.at() > 0.8, "plays on: {:.2}", d.at());
    }

    /// IN pressed on a paused deck sets the loop's start there; PLAY, then
    /// OUT, closes the loop from that point.
    #[test]
    fn loop_in_while_paused_starts_the_loop_where_the_deck_stands() {
        let mut d = deck(30.0);
        d.send(C::Play);
        d.run(1.0);
        d.send(C::PlayPause);
        d.run(0.2);
        let paused_at = d.at();
        d.send(C::LoopIn);
        d.send(C::PlayPause);
        d.run(0.6);
        d.send(C::LoopOut);
        assert!(looping(&d));
        let start = d.audio.loop_start.load(Ordering::Relaxed) as f64 / (SR as f64 * 2.0);
        near(start, paused_at, "the loop starts where IN was pressed");
        stays_inside(&mut d, paused_at, paused_at + 0.6, 1.0);
    }

    /// A 4-beat loop at 120 BPM is 2 s from the beat the playhead is in; the
    /// same length again exits and the deck plays on.
    #[test]
    fn a_beat_loop_runs_its_length_and_the_same_length_again_exits() {
        let mut d = deck(30.0);
        d.send(C::Play);
        d.run(1.2);                                           // about the 3rd beat (1.0–1.5 s)
        // A busy machine may be a beat behind: the loop starts on the beat
        // the playhead is in when the pad is pressed, wherever that is.
        let at = d.at();
        d.send(C::BeatLoop { beats: 4.0, held: false });
        assert!(looping(&d));
        let s = d.audio.loop_start.load(Ordering::Relaxed) as f64 / (SR as f64 * 2.0);
        let e = d.audio.loop_end.load(Ordering::Relaxed) as f64 / (SR as f64 * 2.0);
        assert!(((s / 0.5).round() * 0.5 - s).abs() < 0.01, "the loop starts on a beat: {s:.3}");
        assert!(s <= at + 0.05 && s > at - 0.55, "on the beat the playhead is in ({at:.3}): {s:.3}");
        assert!((e - s - 2.0).abs() < 0.01, "4 beats long: {s:.3}..{e:.3}");
        stays_inside(&mut d, s, e, 2.5);
        d.send(C::BeatLoop { beats: 4.0, held: false });
        assert!(!looping(&d), "the same pad exits");
        d.run(2.5);
        assert!(d.at() > e, "plays on past the loop: {:.2}", d.at());
    }

    /// SLIP with a beat loop: exiting returns to where the track would be.
    #[test]
    fn slip_returns_after_a_beat_loop() {
        let mut d = deck(30.0);
        d.send(C::Play);
        d.run(1.2);
        d.send(C::SlipToggle);
        let before = d.at();
        d.send(C::BeatLoop { beats: 1.0, held: false });
        d.run(1.6);                                           // round a 0.5 s loop three times
        d.send(C::BeatLoop { beats: 1.0, held: false });
        near(d.at(), before + 1.6, "SLIP: the loop's exit returns to the shadow");
    }

    /// SLIP turned off while a loop runs: the exit no longer returns.
    #[test]
    fn slip_off_during_a_loop_exits_without_returning() {
        let mut d = deck(30.0);
        d.send(C::Play);
        d.run(1.0);
        d.send(C::SlipToggle);
        let (start, out) = manual_loop(&mut d, 0.5);
        d.run(1.0);
        d.send(C::SlipToggle);                                // SLIP off
        d.send(C::Reloop);
        assert!(!looping(&d));
        // Let the audio already in flight play out first: right after a
        // wrap the heard-position estimate dips below the loop's start for
        // as long as the ring holds (it ignores the wrap; ~70 ms at 1x).
        d.run(0.15);
        assert!(d.at() >= start - 0.1 && d.at() <= out + 0.3, "stays in the loop's span {start:.3}..{out:.3}: {:.3}", d.at());
    }

    /// IN/CUE: on a CDJ, IN pressed during playback also sets the cue point
    /// there (real-time cue), so CUE afterwards returns to the loop's start.
    #[test]
    fn loop_in_during_playback_sets_the_cue_point() {
        let mut d = deck(30.0);
        d.send(C::Play);
        d.run(1.0);
        let (start, _) = manual_loop(&mut d, 0.5);
        d.send(C::Reloop);                                    // EXIT
        d.run(0.5);
        d.send(C::Cue { pressed: true });
        d.send(C::Cue { pressed: false });
        d.run(0.1);
        near(d.at(), start, "CUE returns to where IN was pressed");
    }
}

/// Loading a track from another player over LINK, end to end on loopback:
/// a dbserver answering the path and beat grid, an NFS export with the
/// file, and the deck asking them as it asks a CDJ, through the real loader.
#[cfg(test)]
mod link_load_tests {
    use super::deck_harness::*;
    use super::*;
    use opendeck_protocol::ControlEvent as C;
    use std::net::Ipv4Addr;

    struct Peer {
        _dir: tempfile::TempDir,
        ports: LinkPorts,
        id:   u32,
        path: String,
    }

    /// A player with one 6 s track in /Contents/, its grid analysed at
    /// 125 BPM (a beat every 480 ms): not what a fresh analysis of the
    /// file would find, so a deck showing 125 used the player's grid.
    fn peer() -> Peer {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("Contents")).unwrap();
        super::stream_load_tests::wav(&dir.path().join("Contents/click.wav"), 44_100, 6.0, 0.0);
        let scanned = opendeck_mediaserver::scan(dir.path(), "TEST").unwrap();
        let (id, path) = {
            let mut lib = scanned.library.write().unwrap();
            let t = &mut lib.tracks[0];
            t.title = "Click".into();
            t.beats = (0..12u32).map(|i| ((i % 4 + 1) as u8, 125.0, i * 480)).collect();
            (t.id, t.path.clone())
        };
        let nfs = opendeck_nfs::server::NfsServer::start(scanned.tree, "/C/", 0, 0).unwrap();
        let db = opendeck_dbserver::server::Server::start_at(scanned.library, Arc::new(|| 2), 0, 0).unwrap();
        Peer { _dir: dir, ports: LinkPorts { query: db.query_port, portmap: Some(nfs.portmap) }, id, path }
    }

    /// Poll the loader until it is done (or 10 s).
    fn finish(d: &mut DeckApp) {
        let t0 = Instant::now();
        while d.fetch_rx.is_some() && t0.elapsed() < Duration::from_secs(10) {
            d.poll_fetch();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(d.fetch_rx.is_none(), "the load finished");
    }

    #[test]
    fn a_track_from_a_players_usb_loads_with_its_grid_and_plays() {
        let p = peer();
        let mut d = deck(2.0);
        d.link_ports = p.ports;
        d.load_track_db(Ipv4Addr::LOCALHOST, p.id, "Click", false, false).unwrap();
        finish(&mut d);
        assert_eq!(d.path, std::path::PathBuf::from(&p.path), "the player's path for the track");
        assert!(d.audio.complete.load(Ordering::Relaxed), "the whole file came over NFS");
        let secs = d.audio.len() as f64 / (SR as f64 * 2.0);
        assert!((secs - 6.0).abs() < 0.05, "6 s at the deck's rate: {secs:.2}");
        let g = d.beat_grid.as_ref().expect("the player's grid, not a fresh analysis");
        assert!((g.bpm - 125.0).abs() < 0.01, "{}", g.bpm);

        let cue = d.at();
        d.send(C::PlayPause);
        d.run(0.3);
        assert!(d.at() > cue + 0.1, "it plays: {cue:.2}s → {:.2}s", d.at());
    }

    #[test]
    fn a_track_by_path_loads_over_nfs_alone() {
        let p = peer();
        let mut d = deck(2.0);
        d.link_ports = p.ports;
        d.load_track_link(Ipv4Addr::LOCALHOST, &p.path, "").unwrap();
        finish(&mut d);
        assert_eq!(d.path, std::path::PathBuf::from(&p.path));
        let secs = d.audio.len() as f64 / (SR as f64 * 2.0);
        assert!((secs - 6.0).abs() < 0.05, "{secs:.2}");
    }

    #[test]
    fn a_track_the_player_does_not_have_leaves_the_deck_as_it_was() {
        let p = peer();
        let mut d = deck(2.0);
        let before = (d.path.clone(), d.audio.len());
        d.link_ports = p.ports;
        d.load_track_db(Ipv4Addr::LOCALHOST, p.id + 99, "Missing", false, false).unwrap();
        finish(&mut d);
        assert!(d.loading.is_none(), "LOADING cleared");
        assert_eq!((d.path.clone(), d.audio.len()), before, "the loaded track stays");
    }

    #[test]
    fn a_player_that_is_not_there_fails_the_load_without_hanging() {
        let mut d = deck(2.0);
        let before = d.path.clone();
        // Nothing listens on these: the port query is refused at once and
        // the deck keeps its track.
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        d.link_ports = LinkPorts { query: free, portmap: Some(free) };
        let t0 = Instant::now();
        d.load_track_db(Ipv4Addr::LOCALHOST, 1, "Gone", false, false).unwrap();
        finish(&mut d);
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        assert!(d.loading.is_none());
        assert_eq!(d.path, before);
    }
}

/// The desktop keyboard, end to end: a key press (and release) in, what the
/// deck does out.  The same keys a DJ reads in docs/FEATURES.md.
#[cfg(test)]
mod keyboard_tests {
    use super::deck_harness::*;
    use super::*;

    impl DeckApp {
        /// Tap a key: down, up, then the frame applies what it queued.
        /// Returns whether the key asked to quit.
        fn key(&mut self, code: KeyCode) -> bool {
            let quit = self.key_input(code, true, false);
            self.key_input(code, false, false);
            self.flush();
            quit
        }
        fn key_edge(&mut self, code: KeyCode, pressed: bool) {
            self.key_input(code, pressed, false);
            self.flush();
        }
        fn flush(&mut self) {
            for ev in std::mem::take(&mut self.events) { self.apply(ev); }
            self.tick();
        }
        fn playing(&self) -> bool { self.audio.playing.load(Ordering::Relaxed) }
        fn tempo(&self) -> f32 { f32::from_bits(self.fader_speed.load(Ordering::Relaxed)) }
    }

    #[test]
    fn space_plays_and_pauses() {
        let mut d = deck(20.0);
        d.key(KeyCode::Space);
        assert!(d.playing());
        d.run(0.2);
        d.key(KeyCode::Space);
        assert!(!d.playing());
    }

    #[test]
    fn enter_is_a_momentary_cue_and_ignores_key_repeat() {
        let mut d = deck(20.0);
        d.key_edge(KeyCode::Enter, true);
        assert!(d.playing(), "held at the cue: it previews");
        assert!(!d.key_input(KeyCode::Enter, true, true) && d.events.is_empty(), "OS repeat adds nothing");
        d.run(0.3);
        d.key_edge(KeyCode::Enter, false);
        d.run(0.1);
        assert!(!d.playing(), "let go: back to the cue");
        assert!(d.at() < 0.05, "at the cue: {:.2}s", d.at());
    }

    #[test]
    fn arrows_search_ten_seconds() {
        let mut d = deck(60.0);
        d.key(KeyCode::ArrowRight);
        d.key(KeyCode::ArrowRight);
        d.run(0.1);
        assert!((d.at() - 20.0).abs() < 0.2, "{:.2}", d.at());
        d.key(KeyCode::ArrowLeft);
        d.run(0.1);
        assert!((d.at() - 10.0).abs() < 0.2, "{:.2}", d.at());
    }

    #[test]
    fn plus_and_minus_move_the_tempo_a_percent_and_zero_resets_it() {
        let mut d = deck(5.0);
        d.key(KeyCode::Equal);
        d.key(KeyCode::Equal);
        assert!((d.tempo() - 1.02).abs() < 0.001, "{}", d.tempo());
        d.key(KeyCode::Minus);
        assert!((d.tempo() - 1.01).abs() < 0.001, "{}", d.tempo());
        d.key(KeyCode::Digit0);
        assert!((d.tempo() - 1.0).abs() < 1e-6, "{}", d.tempo());
    }

    /// A controller's tempo_nudge, as the docs give it: delta 0.01 = 1 %
    /// faster, on any TEMPO RANGE, and never past the range.
    #[test]
    fn a_tempo_nudge_moves_the_tempo_the_way_its_sign_says() {
        use opendeck_protocol::ControlEvent as C;
        let mut d = deck(5.0);
        d.send(C::TempoNudge { delta: 0.01 });
        assert!((d.tempo() - 1.01).abs() < 0.001, "{}", d.tempo());
        d.send(C::TempoNudge { delta: -0.03 });
        assert!((d.tempo() - 0.98).abs() < 0.001, "{}", d.tempo());
        d.settings.tempo_range = 0.06;
        d.send(C::TempoFader { position: 0.5 });
        for _ in 0..10 { d.send(C::TempoNudge { delta: 0.01 }); }
        assert!((d.tempo() - 1.06).abs() < 0.001, "held at +6 %: {}", d.tempo());
    }

    #[test]
    fn letter_keys_toggle_the_deck_buttons() {
        let mut d = deck(5.0);
        let kl = d.key_lock;
        d.key(KeyCode::KeyK);
        assert_eq!(d.key_lock, !kl, "K = MASTER TEMPO");
        assert!(!d.slip);
        d.key(KeyCode::KeyS);
        assert!(d.slip, "S = SLIP");
        // The CDJ-3000 (the default skin) syncs only with a player to follow.
        d.link.peers.lock().unwrap().insert(2, std::net::Ipv4Addr::new(192, 168, 1, 20));
        d.key(KeyCode::KeyY);
        assert!(d.link.sync.load(Ordering::Relaxed), "Y = SYNC");
        d.key(KeyCode::KeyM);
        assert!(d.link.want_master.load(Ordering::Relaxed), "M = MASTER");
        let rm = d.remain_mode;
        d.key(KeyCode::KeyT);
        assert_eq!(d.remain_mode, !rm, "T = TIME / REMAIN");
    }

    #[test]
    fn n_sets_a_memory_point_at_the_cue_and_delete_removes_it() {
        let mut d = deck(20.0);
        d.key(KeyCode::KeyN);
        assert_eq!(d.memory_cues.len(), 1);
        d.key(KeyCode::KeyN);
        assert_eq!(d.memory_cues.len(), 1, "one point per place");
        d.key(KeyCode::BracketRight);
        d.key(KeyCode::Delete);
        assert!(d.memory_cues.is_empty());
    }

    #[test]
    fn in_browse_the_keys_navigate_instead_of_playing() {
        let mut d = deck(5.0);
        d.key(KeyCode::KeyB);
        assert_eq!(d.screen_mode, ScreenMode::Browse);
        d.key(KeyCode::Space);
        assert!(!d.playing(), "Space does nothing in a list");
        assert!(!d.key(KeyCode::Escape), "Esc leaves BROWSE, it does not quit");
        assert_eq!(d.screen_mode, ScreenMode::Playback);
        assert!(d.key(KeyCode::KeyQ), "on the deck screen Q quits");
    }

    #[test]
    fn slash_opens_search_and_the_keyboard_types_into_it() {
        let mut d = deck(5.0);
        d.key(KeyCode::KeyB);
        d.key(KeyCode::Slash);
        assert!(d.browser.in_search(), "/ = SEARCH");
        let kl = d.key_lock;
        for k in [KeyCode::KeyK, KeyCode::KeyI, KeyCode::KeyC, KeyCode::KeyK] { d.key(k); }
        assert_eq!(d.browser.search_query().to_ascii_lowercase(), "kick");
        assert_eq!(d.key_lock, kl, "K typed a letter, not MASTER TEMPO");
        d.key(KeyCode::Backspace);
        assert_eq!(d.browser.search_query().to_ascii_lowercase(), "kic");
    }
}

/// Pulling the USB stick, end to end on a test deck (docs/testing/usb-stick-pull.md).
/// A stick that disappears makes reads on its open files fail with EIO; the
/// `growing` reader the LINK loader uses can fail the same way, through the
/// same `Prep::complete` path every load takes.
#[cfg(test)]
mod stick_pull_tests {
    use super::*;

    /// A file on a stick that is pulled: every byte is there to open and
    /// seek (the decoder reads the end of an MP3 at open), and once `pull`
    /// is set every read at or past `cut` fails with EIO, as a vanished
    /// USB device's reads do.
    struct PulledStick { bytes: std::io::Cursor<Vec<u8>>, cut: u64, pull: Arc<AtomicBool> }
    impl std::io::Read for PulledStick {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let pos = self.bytes.position();
            if self.pull.load(Ordering::Relaxed) && pos + out.len() as u64 > self.cut {
                if pos >= self.cut { return Err(std::io::Error::from_raw_os_error(5)); }
                let n = (self.cut - pos) as usize;
                return self.bytes.read(&mut out[..n]);
            }
            self.bytes.read(out)
        }
    }
    impl std::io::Seek for PulledStick {
        fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> { self.bytes.seek(to) }
    }
    impl opendeck_decode::MediaSource for PulledStick {
        fn is_seekable(&self) -> bool { true }
        fn byte_len(&self) -> Option<u64> { Some(self.bytes.get_ref().len() as u64) }
    }

    /// Load `path` from a stick that is pulled once the decoder has read
    /// past `cut` bytes (0: before anything plays).
    fn load_then_pull(d: &mut DeckApp, path: std::path::PathBuf, cut: u64) {
        let bytes = std::fs::read(&path).unwrap();
        let pull = Arc::new(AtomicBool::new(cut == 0));
        let pulled = Arc::clone(&pull);
        let prep = d.prep();
        d.start_fetch("pulled".into(), move |tx| {
            let src = PulledStick { bytes: std::io::Cursor::new(bytes), cut, pull: pulled };
            prep.complete(Fetched { name: "pulled".into(), path: path.display().to_string(), audio: AudioSrc::Source(Box::new(src)),
                                    grid: FetchedGrid::None, t0: Instant::now(), meta: None }, tx)
        }).unwrap();
        // The stick goes a moment after the LOAD, with the read under way.
        if cut > 0 { std::thread::sleep(Duration::from_millis(5)); pull.store(true, Ordering::Relaxed); }
        let end = Instant::now() + Duration::from_secs(30);
        while d.fetch_rx.is_some() && Instant::now() < end { d.poll_fetch(); d.run(0.02); }
        assert!(d.fetch_rx.is_none(), "the load finished (failed) instead of hanging");
    }

    fn secs(d: &DeckApp) -> f64 { d.audio.len() as f64 / (d.audio.sample_rate as f64 * d.audio.channels as f64) }

    /// Pulled mid-read: the deck plays what it read, the track ends there,
    /// the deck keeps running.  An MP3, as on the Pi (Symphonia's WAV reader
    /// looks past the audio for more chunks at open, so a WAV needs its
    /// whole file before it plays; MP3 frames decode as they arrive).
    #[test]
    fn a_track_still_reading_plays_to_where_it_got() {
        let mp3 = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../amplificate.mp3");
        let whole = 527.3;   // seconds
        let cut = std::fs::metadata(&mp3).unwrap().len() / 5;   // a fifth read when it goes
        let mut d = deck_harness::deck(2.0);
        load_then_pull(&mut d, mp3, cut);
        assert!(d.audio.complete.load(Ordering::Relaxed), "the track is closed off, not waiting for more");
        let len = secs(&d);
        // Less than a fifth of the audio: the file opens with a large tag (art).
        assert!(len > 20.0 && len < whole * 0.2, "the track ends where reading stopped: {len:.1}s of {whole}");
        assert!(d.notice.is_none(), "it played: no COULD NOT LOAD");
        d.send(ControlEvent::Play);
        let p0 = d.audio.position.load(Ordering::Relaxed);
        d.run(0.4);
        assert!(d.audio.position.load(Ordering::Relaxed) > p0, "and plays on");
    }

    /// Pulled before anything was playable: COULD NOT LOAD, and the track
    /// that was loaded stays.
    #[test]
    fn a_track_pulled_before_it_plays_leaves_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("t.wav");
        super::stream_load_tests::wav(&wav, deck_harness::SR, 60.0, 0.0);
        let mut d = deck_harness::deck(2.0);
        let before = d.audio.len();
        load_then_pull(&mut d, wav, 0);
        assert_eq!(d.notice.as_ref().map(|n| n.0.as_str()), Some("COULD NOT LOAD THE TRACK"));
        assert_eq!(d.audio.len(), before, "the old track is still there");
        assert!(d.loading.is_none());
    }

    /// Pulled while BROWSE is inside it: SOURCE, without the USB row.
    #[test]
    fn pulling_the_browsed_stick_goes_to_source() {
        let _env = crate::browser::tests::MEDIA_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let (root, stick) = crate::media::tests::fake_media_root("deck-pull-usb");
        std::env::set_var("OPENDECK_MEDIA_DIRS", root.path());
        let mut d = deck_harness::deck(2.0);
        d.browser.force_media_rescan();
        let usb = d.browser.sources().iter().position(|r| r.path.as_deref() == Some(stick.as_path())).expect("USB row");
        assert!(d.browser.open_source(usb));
        d.screen_mode = ScreenMode::Browse;

        let empty = crate::media::tests::tempfile_like::Dir::new("deck-pull-gone");
        std::env::set_var("OPENDECK_MEDIA_DIRS", empty.path());
        d.browser.force_media_rescan();
        d.poll_media();
        assert_eq!(d.screen_mode, ScreenMode::Source);
        assert!(d.browser.sources().iter().all(|r| r.path.as_deref() != Some(stick.as_path())), "the row is gone");
        // Pulled again later with BROWSE on something else: no jump.
        d.screen_mode = ScreenMode::Browse;
        d.poll_media();
        assert_eq!(d.screen_mode, ScreenMode::Browse);
    }
}

/// CUE and PLAY start the sound at once (the perf contract in the memory
/// notes "CUE latency confirmed good": no fade-in on start, the processor
/// woken when PLAY lands, a paused seek honoured, the ring flushed).  A
/// stand-in low-latency interface (128 frames, ~2.9 ms at 44.1 kHz) records
/// every buffer it takes; the time from the button's event to the first
/// buffer with the track in it is the latency a DJ hears, less the real
/// device's own buffer.
#[cfg(test)]
mod cue_latency_tests {
    use super::*;
    use crate::input::ControlEvent as C;

    const SR: u32 = 44_100;
    const PULL: usize = 128;                      // frames per device buffer
    const PULL_US: u64 = 128 * 1_000_000 / 44_100;
    /// What "at once" means here: a device buffer or two plus one block of
    /// the time-stretcher (512 frames, 11.6 ms).  Measured 8.7 ms here (three
    /// 2.9 ms buffers: the event lands mid-buffer, the flush, the first block).
    const BUDGET_MS: f64 = 20.0;

    fn traced_deck() -> (DeckApp, audio::Trace) {
        let trace: audio::Trace = Arc::new(std::sync::Mutex::new(Vec::new()));
        let samples = vec![0.2f32; SR as usize * 2 * 20];   // 20 s, never silent
        let audio = AudioHandle::open_test_traced(samples, SR, PULL, PULL_US, Arc::clone(&trace)).unwrap();
        let mut d = deck_harness::deck_on(audio);
        d.run(0.3);                                // settle, paused at the cue
        (d, trace)
    }

    /// Milliseconds from `t0` to the first device buffer with sound in it.
    fn ms_to_sound(trace: &audio::Trace, t0: Instant) -> Option<f64> {
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end {
            if let Some((t, _)) = trace.lock().unwrap().iter().find(|(t, p)| *t >= t0 && *p > 0.05) {
                return Some(t.duration_since(t0).as_secs_f64() * 1000.0);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        None
    }

    fn silent_now(trace: &audio::Trace) -> bool {
        trace.lock().unwrap().iter().rev().take(4).all(|(_, p)| *p < 0.001)
    }

    #[test]
    fn cue_held_from_the_cue_point_sounds_at_once() {
        let (mut d, trace) = traced_deck();
        assert!(silent_now(&trace), "paused at the cue: silent");
        let t0 = Instant::now();
        d.send(C::Cue { pressed: true });
        let ms = ms_to_sound(&trace, t0).expect("CUE held: the track plays");
        eprintln!("CUE to sound: {ms:.1} ms");
        assert!(ms < BUDGET_MS, "CUE to sound: {ms:.1} ms (budget {BUDGET_MS} ms)");
        d.send(C::Cue { pressed: false });
    }

    #[test]
    fn play_from_paused_sounds_at_once() {
        let (mut d, trace) = traced_deck();
        let t0 = Instant::now();
        d.send(C::Play);
        let ms = ms_to_sound(&trace, t0).expect("PLAY: the track plays");
        eprintln!("PLAY to sound: {ms:.1} ms");
        assert!(ms < BUDGET_MS, "PLAY to sound: {ms:.1} ms (budget {BUDGET_MS} ms)");
    }

    fn heard_since(trace: &audio::Trace, t0: Instant) -> f32 {
        trace.lock().unwrap().iter().filter(|(t, _)| *t >= t0).map(|(_, p)| *p).fold(0.0, f32::max)
    }

    /// Paused, a jog turn scrubs: you hear the track under the moving
    /// playhead (VINYL and CDJ alike).
    #[test]
    fn a_jog_turn_while_paused_scrubs_with_sound() {
        let (mut d, trace) = traced_deck();
        d.settings.jog_vinyl = true;
        let t0 = Instant::now();
        for _ in 0..75 {
            d.send(C::JogDelta { delta: 1, velocity_rpm: 0.0 });
            std::thread::sleep(Duration::from_millis(4));
            d.tick();
        }
        assert!(heard_since(&trace, t0) > 0.05, "the scrub is heard");
        assert!(!d.audio.playing.load(Ordering::Relaxed), "and the deck stays paused");
    }

    /// A scratch on a playing deck, as the plugin's Platter draws it: touch
    /// holds the record, the jog moves it by exactly the ticks turned, and
    /// letting go plays on from where it landed.
    #[test]
    fn a_touched_scratch_moves_the_record_by_the_ticks_and_plays_on() {
        let (mut d, _trace) = traced_deck();
        d.settings.jog_vinyl = true;
        d.send(C::Play);
        d.run(1.5);
        d.send(C::JogTouch { touched: true });
        assert!(!d.audio.playing.load(Ordering::Relaxed), "a hand on the record holds it");
        // Let the held deck settle (the processor finishes what was in
        // flight) before measuring from it.
        d.run(0.2);
        let before = d.audio.position.load(Ordering::Relaxed) as f64;
        for _ in 0..25 {                                     // back 25 ticks = 0.5 s, in small turns
            d.send(C::JogDelta { delta: -1, velocity_rpm: 0.0 });
            std::thread::sleep(Duration::from_millis(2));
        }
        let moved = (d.audio.position.load(Ordering::Relaxed) as f64 - before) / (SR as f64 * 2.0);
        assert!((moved + 25.0 * crate::input::JOG_SECS_PER_TICK).abs() < 0.01, "moved {moved:.3} s for 25 ticks back");
        d.send(C::JogTouch { touched: false });
        assert!(d.audio.playing.load(Ordering::Relaxed), "let go: it plays on");
        let landed = d.audio.position.load(Ordering::Relaxed);
        d.run(0.3);
        assert!(d.audio.position.load(Ordering::Relaxed) > landed, "from where it landed");
    }

    /// CUE while playing jumps back and stops: silence comes within the
    /// stop fade (3 ms) plus a buffer, and a CUE held again sounds at once.
    #[test]
    fn cue_while_playing_stops_then_cue_again_sounds_at_once() {
        let (mut d, trace) = traced_deck();
        d.send(C::Play);
        d.run(0.5);
        d.send(C::Cue { pressed: true });
        d.send(C::Cue { pressed: false });
        d.run(0.1);
        assert!(silent_now(&trace), "CUE while playing: back to the cue, paused, silent");
        let t0 = Instant::now();
        d.send(C::Cue { pressed: true });
        let ms = ms_to_sound(&trace, t0).expect("CUE held again: plays");
        eprintln!("second CUE to sound: {ms:.1} ms");
        assert!(ms < BUDGET_MS, "second CUE to sound: {ms:.1} ms (budget {BUDGET_MS} ms)");
    }
}

#[cfg(test)]
mod wave_view_tests {
    use super::*;

    /// The WAVEFORM view follows the tempo master (docs/reference/
    /// cdj-3000-master-and-waveform-view.md), not the player whose beats
    /// came last; nothing with no master, nothing while we are master.
    #[test]
    fn the_waveform_view_follows_the_master() {
        let link = prodj::LinkState::new(3);
        assert_eq!(wave_view_player(&link), None, "no master");
        link.master_player.store(2, Ordering::Relaxed);
        assert_eq!(wave_view_player(&link), Some(2));
        link.master_player.store(3, Ordering::Relaxed);
        link.master.store(true, Ordering::Relaxed);
        assert_eq!(wave_view_player(&link), None, "we are master: MASTER PLAYER");
    }
}
