//! What the CDJ-3000 screen shows about another player's track, fetched from
//! that player's database once per track on a worker thread: the detail
//! waveform (the phase-meter slot's WAVEFORM view) and the track's metadata
//! with its cover (the INFO screen's player tabs).
//!
//! When BROWSE has a dbserver session open to that player, the requests go
//! through it (`dbsession::Handle`): a CDJ-3000 drops the first of two
//! sessions from one player number, so a session of our own would cost
//! BROWSE its.  Otherwise a short session of its own is opened per fetch.

use opendeck_dbserver::{Client as DbClient, Slot, TrackMeta};
use opendeck_link::prodj::TrackRef;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Key = (u8, u8, u32);

struct State<T> {
    /// What has arrived, per track (a few: tabs switch back and forth).
    have: HashMap<Key, Arc<T>>,
    busy: bool,
    /// A failed track is not asked for again for a while.
    failed: HashMap<Key, Instant>,
}

/// One fetched thing per track of another player.
pub struct RemoteCache<T>(Arc<Mutex<State<T>>>);

impl<T> Clone for RemoteCache<T> { fn clone(&self) -> Self { Self(self.0.clone()) } }
impl<T> Default for RemoteCache<T> {
    fn default() -> Self { Self(Arc::new(Mutex::new(State { have: HashMap::new(), busy: false, failed: HashMap::new() }))) }
}

/// The detail waveform (150 entries a second) and the beat grid of a track.
pub type RemoteWaves = RemoteCache<WaveData>;
pub struct WaveData {
    pub bytes: Vec<u8>,
    pub beats: Vec<opendeck_dbserver::GridBeat>,
    /// The 3-band detail (low, mid, high per 1/150 s) when the player has it:
    /// what the RGB and 3BAND waveform colours are drawn from.
    pub bands: Vec<[u8; 3]>,
    /// The colour detail (`.EXT` PWV5): red, green, blue (0-7) and height (0-31).
    pub rgb: Vec<[u8; 4]>,
}
pub type RemoteInfos = RemoteCache<InfoData>;

/// A track's metadata and cover.
pub struct InfoData { pub meta: TrackMeta, pub art: Option<Vec<u8>> }

/// Players that never answered an ANLZ tag request (older than the NXS2:
/// the request is newer than them): not asked again, as each unanswered
/// request costs the session's whole timeout.
fn no_tags() -> &'static Mutex<std::collections::HashSet<Ipv4Addr>> {
    static S: std::sync::OnceLock<Mutex<std::collections::HashSet<Ipv4Addr>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

pub fn fetch_wave(c: &mut DbClient, slot: Slot, id: u32) -> anyhow::Result<WaveData> {
    let bytes = c.waveform_detail(slot, id)?;
    let beats = c.beat_grid(slot, id).map(|b| opendeck_dbserver::parse_beat_grid(&b)).unwrap_or_default();
    // CDJ-3000 3-band detail (.2EX PWV7, 3 bytes per entry) and the colour
    // detail (.EXT PWV5, 2 bytes per entry), from players that answer.
    let peer = c.peer();
    let (mut bands, mut rgb) = (Vec::new(), Vec::new());
    if !peer.is_some_and(|p| no_tags().lock().is_ok_and(|s| s.contains(&p))) {
        let t0 = Instant::now();
        match c.anlz_tag(slot, id, b"PWV7", b"2EX") {
            Ok(b) => bands = anlz_entries(&b, 3).map(|d| d.chunks_exact(3).map(|e| [e[0], e[1], e[2]]).collect()).unwrap_or_default(),
            // No answer at all: this player has no such request.  Ask it
            // nothing more on this session (a late reply would be taken as
            // the next one's) and never again.
            Err(e) if t0.elapsed() >= Duration::from_secs(3) => {
                log::info!("remote waveform {id}: no answer to an ANLZ tag request ({e:#}); not asking {peer:?} again");
                if let (Some(p), Ok(mut s)) = (peer, no_tags().lock()) { s.insert(p); }
                return Ok(WaveData { bytes, beats, bands, rgb });
            }
            Err(_) => {}
        }
        rgb = c.anlz_tag(slot, id, b"PWV5", b"EXT").ok()
            .and_then(|b| anlz_entries(&b, 2).map(|d| d.chunks_exact(2).map(|e| pwv5_entry(u16::from_be_bytes([e[0], e[1]]))).collect::<Vec<_>>()))
            .unwrap_or_default();
    }
    log::info!("remote waveform {id}: {} bytes, {} beats, {} band entries, {} colour entries", bytes.len(), beats.len(), bands.len(), rgb.len());
    Ok(WaveData { bytes, beats, bands, rgb })
}

pub fn fetch_info(c: &mut DbClient, slot: Slot, id: u32) -> anyhow::Result<InfoData> {
    let meta = TrackMeta::from_rows(&c.metadata(slot, id)?);
    let art = if meta.artwork_id != 0 { c.artwork(slot, meta.artwork_id).ok().filter(|b| !b.is_empty()) } else { None };
    Ok(InfoData { meta, art })
}

/// [`fetch_info`] without the cover (the LINK page shows none): one
/// request instead of two.
pub fn fetch_meta(c: &mut DbClient, slot: Slot, id: u32) -> anyhow::Result<InfoData> {
    Ok(InfoData { meta: TrackMeta::from_rows(&c.metadata(slot, id)?), art: None })
}

/// One database session at a time per player: a player drops the first of
/// two sessions from one player number, so the title of one deck's track
/// and the waveform of the other's, both on one player's USB, must not be
/// asked for at once.
fn session_lock(ip: Ipv4Addr) -> Arc<Mutex<()>> {
    static S: std::sync::OnceLock<Mutex<HashMap<Ipv4Addr, Arc<Mutex<()>>>>> = std::sync::OnceLock::new();
    let m = S.get_or_init(Default::default);
    m.lock().map(|mut m| Arc::clone(m.entry(ip).or_default())).unwrap_or_default()
}

impl<T: Send + Sync + 'static> RemoteCache<T> {
    /// The thing for the track `t` on the player at `ip`, if it has arrived;
    /// asks for it on a worker thread otherwise, on `shared` (BROWSE's
    /// session) when that is open to the same player.
    pub fn get(&self, ip: Ipv4Addr, our_player: u8, t: TrackRef, shared: Option<crate::dbsession::Handle>,
               fetch: fn(&mut DbClient, Slot, u32) -> anyhow::Result<T>) -> Option<Arc<T>> {
        self.get_then(ip, our_player, t, shared, fetch, |_, _, _| None)
    }

    /// [`get`](Self::get), then `then` on the same worker once the database
    /// has answered (outside its session): what it returns replaces the
    /// answer, which is served meanwhile.
    pub fn get_then(&self, ip: Ipv4Addr, our_player: u8, t: TrackRef, shared: Option<crate::dbsession::Handle>,
                    fetch: fn(&mut DbClient, Slot, u32) -> anyhow::Result<T>,
                    then: fn(Ipv4Addr, TrackRef, &T) -> Option<T>) -> Option<Arc<T>> {
        if t.id == 0 { return None; }
        let key = (t.player, t.slot, t.id);
        let mut s = self.0.lock().ok()?;
        if let Some(d) = s.have.get(&key) { return Some(d.clone()); }
        if s.busy || s.failed.get(&key).is_some_and(|at| at.elapsed() < Duration::from_secs(8)) { return None; }
        s.busy = true;
        drop(s);
        let me = self.clone();
        let spawned = std::thread::Builder::new().name("remote-fetch".into()).spawn(move || {
            let r = (|| -> anyhow::Result<T> {
                let slot = track_slot(t.slot);
                // Each request names its slot, so BROWSE's session (open on
                // some slot of that player) serves this track's too.
                if let Some(h) = shared.filter(|h| h.ip == ip) {
                    return h.call(move |c, _| fetch(c, slot, t.id));
                }
                let device = if (1..=4).contains(&our_player) { our_player } else { 1 };
                let lock = session_lock(ip);
                let _one = lock.lock();
                // From the Link interface on Apple (see prodj::route_to).
                let mut c = DbClient::discover_via(ip, device, crate::prodj::route_to(ip))?;
                fetch(&mut c, slot, t.id)
            })();
            let v = match r {
                Ok(v) => Arc::new(v),
                Err(e) => {
                    log::info!("remote fetch {key:?}: {e:#}");
                    if let Ok(mut s) = me.0.lock() { s.busy = false; s.failed.insert(key, Instant::now()); }
                    return;
                }
            };
            log::info!("remote fetch {key:?}: done");
            let put = |v: Arc<T>, done: bool| if let Ok(mut s) = me.0.lock() {
                if s.have.len() >= 12 && !s.have.contains_key(&key) { s.have.clear(); }
                s.have.insert(key, v);
                if done { s.busy = false; }
            };
            // Served now, and the next track may be asked for meanwhile:
            // `then` (a slower read elsewhere) must not hold it up.
            put(Arc::clone(&v), true);
            if let Some(b) = then(ip, t, &v) { put(Arc::new(b), false); }
        });
        if spawned.is_err() { if let Ok(mut s) = self.0.lock() { s.busy = false; } }
        None
    }
}

/// The dbserver slot of a status packet's track slot byte.
fn track_slot(b: u8) -> Slot {
    match b { 1 => Slot::Cd, 2 => Slot::Sd, 4 | 5 => Slot::Collection, _ => Slot::Usb }
}

/// The fetchers the screen's other-player views share.
#[derive(Default, Clone)]
pub struct Remote { pub waves: RemoteWaves, pub infos: RemoteInfos, play: Arc<Mutex<Option<Smooth>>> }

struct Smooth { player: u8, est: f64, at: Instant }

impl Remote {
    /// The other player's playhead as it is drawn: a free-running estimate
    /// that advances at its pitch every frame and is pulled gently to what
    /// its position packets say.  The packets come in bursts over Wi-Fi, so
    /// taking each one as it arrives would shake the waveform.
    pub fn smooth_playhead(&self, player: u8, target: f64, pitch: f64, playing: bool) -> f64 {
        let Ok(mut g) = self.play.lock() else { return target };
        let now = Instant::now();
        match g.as_mut() {
            Some(s) if s.player == player => {
                let dt = now.duration_since(s.at).as_secs_f64().min(0.25);
                s.at = now;
                if playing { s.est += dt * pitch; }
                let err = target - s.est;
                if err.abs() > 0.6 { s.est = target; } else { s.est += err * (1.0 - (-dt / 0.4).exp()); }
                s.est
            }
            _ => { *g = Some(Smooth { player, est: target, at: now }); target }
        }
    }
}

/// One PWV5 colour-detail entry (big-endian u16): red, green, blue (3 bits
/// each, from the top) and height (5 bits), the low 2 bits unused.
fn pwv5_entry(v: u16) -> [u8; 4] {
    [(v >> 13 & 7) as u8, (v >> 10 & 7) as u8, (v >> 7 & 7) as u8, (v >> 2 & 31) as u8]
}

/// The entries of an ANLZ tag section as the player sends it: a 4-byte
/// prefix, then the section ([`section_entries`]).
fn anlz_entries(b: &[u8], entry: usize) -> Option<&[u8]> {
    section_entries(b.get(4..)?, entry)
}

/// The entries of one ANLZ section: the tag name, the header length, the
/// section length, the entry size and the entry count, then the entries
/// after the header.
fn section_entries(b: &[u8], entry: usize) -> Option<&[u8]> {
    if b.len() < 24 { return None; }
    let be = |i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize;
    let (head, size, count) = (be(4), be(12), be(16));
    if size != entry { return None; }
    let data = b.get(head..)?;
    Some(&data[..data.len().min(count.saturating_mul(entry))])
}

/// One tagged section of a whole ANLZ file (`.DAT`, `.EXT`, `.2EX`): the
/// file header's length, then sections each giving their own length.
fn file_section<'a>(file: &'a [u8], tag: &[u8; 4]) -> Option<&'a [u8]> {
    let be = |b: &[u8], i: usize| -> Option<usize> { Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?) as usize) };
    if file.get(..4)? != b"PMAI" { return None; }
    let mut o = be(file, 4)?;
    while o + 12 <= file.len() {
        let len = be(file, o + 8)?;
        if &file[o..o + 4] == tag { return file.get(o..o + len); }
        if len < 12 { break; }
        o += len;
    }
    None
}

/// The 3-band detail (PWV7) in a `.2EX` file.
fn pwv7_of_file(file: &[u8]) -> Option<Vec<[u8; 3]>> {
    let d = section_entries(file_section(file, b"PWV7")?, 3)?;
    Some(d.chunks_exact(3).map(|e| [e[0], e[1], e[2]]).collect()).filter(|v: &Vec<_>| !v.is_empty())
}

// ── 3-band from the player's media ────────────────────────────────────────────
//
// Players older than the CDJ-3000 (CDJ-2000nexus, NXS2, XDJs) don't answer
// the database's 3-band request.  But rekordbox 6 and 7 write the 3-band
// analysis (`.2EX`) onto the USB / SD they export, for CDJ-3000s, whatever
// player the media then goes into, and every player shares its media over
// NFS (that is how another player loads from it).  So for a track whose
// player sent no 3-band, its `.2EX` is read from the media: the media's
// `export.pdb` gives the track's analysis path (read once per media, kept
// while its size is the same), then the one file, a few tens of kB.

/// A media's analysis paths by track id, and the `export.pdb` size they
/// were read at.
struct AnlzPaths { pdb_size: u32, paths: HashMap<u32, String> }

#[derive(Default)]
struct MediaCache {
    paths: HashMap<(Ipv4Addr, u8), Arc<AnlzPaths>>,
    /// Players whose NFS didn't answer: not asked again for a while.
    down:  HashMap<Ipv4Addr, Instant>,
}

fn media_cache() -> &'static Mutex<MediaCache> {
    static C: std::sync::OnceLock<Mutex<MediaCache>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// `.../ANLZ0000.DAT` → `.../ANLZ0000.2EX`, relative to the media's root.
fn two_ex_path(analyze_rel: &str) -> Option<String> {
    let p = analyze_rel.trim_start_matches('/');
    let stem = p.strip_suffix(".DAT").or_else(|| p.strip_suffix(".dat"))?;
    Some(format!("{stem}.2EX"))
}

/// For [`RemoteCache::get_then`]: `w` with the 3-band detail from the
/// track's media, when the player sent none and the media has it.
pub fn bands_from_media(ip: Ipv4Addr, t: TrackRef, w: &WaveData) -> Option<WaveData> {
    if !w.bands.is_empty() || !matches!(t.slot, 2 | 3) { return None; }
    if media_cache().lock().ok()?.down.get(&ip).is_some_and(|at| at.elapsed() < Duration::from_secs(120)) { return None; }
    // One media read at a time (the database fetches go on meanwhile).
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock();
    let t0 = Instant::now();
    let mounted = (|| -> anyhow::Result<_> {
        let mut nfs = opendeck_nfs::Nfs::connect_via(ip, crate::prodj::route_to(ip))?;
        let root = if t.slot == 2 { nfs.mount_sd()? } else { nfs.mount_usb()? };
        Ok((nfs, root))
    })();
    let (mut nfs, root) = match mounted {
        Ok(m) => m,
        Err(e) => {
            log::info!("3-band for {}/{}: media of {ip} not readable: {e:#}", t.player, t.id);
            if let Ok(mut c) = media_cache().lock() { c.down.insert(ip, Instant::now()); }
            return None;
        }
    };
    let r = (|| -> anyhow::Result<Option<Vec<[u8; 3]>>> {
        let (pfh, pdb_size) = nfs.lookup_path(&root, "PIONEER/rekordbox/export.pdb")?;
        let have = media_cache().lock().ok().and_then(|c| c.paths.get(&(ip, t.slot)).cloned()).filter(|p| p.pdb_size == pdb_size);
        let paths = match have {
            Some(p) => p,
            None => {
                anyhow::ensure!(pdb_size < 64 << 20, "export.pdb is {pdb_size} bytes");
                let bytes = nfs.read_file(&pfh, pdb_size)?;
                let exp = opendeck_rekordbox::read_export_from(&mut std::io::Cursor::new(bytes), std::path::PathBuf::from(format!("link://{ip}")))?;
                let p = Arc::new(AnlzPaths { pdb_size, paths: exp.tracks.into_iter().map(|t| (t.id, t.analyze_rel)).collect() });
                log::info!("3-band: export.pdb of {ip} slot {}: {} tracks", t.slot, p.paths.len());
                if let Ok(mut c) = media_cache().lock() { c.paths.insert((ip, t.slot), Arc::clone(&p)); }
                p
            }
        };
        let Some(path) = paths.paths.get(&t.id).and_then(|p| two_ex_path(p)) else { return Ok(None) };
        let Some((fh, size)) = nfs.lookup_path_opt(&root, &path)? else { return Ok(None) };
        anyhow::ensure!(size < 16 << 20, "{path} is {size} bytes");
        Ok(pwv7_of_file(&nfs.read_file(&fh, size)?))
    })();
    match r {
        Ok(Some(bands)) => {
            log::info!("3-band for {}/{}: {} entries from the media ({} ms)", t.player, t.id, bands.len(), t0.elapsed().as_millis());
            Some(WaveData { bytes: w.bytes.clone(), beats: w.beats.clone(), bands, rgb: w.rgb.clone() })
        }
        Ok(None) => { log::info!("3-band for {}/{}: none on the media (exported by an older rekordbox?)", t.player, t.id); None }
        Err(e) => { log::info!("3-band for {}/{}: {e:#}", t.player, t.id); None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tag reply as a player sends it: 4 bytes before the tag, the tag
    /// name, header length, section length, entry size, entry count, then
    /// the entries after the header.
    fn reply(head: u32, entry: u32, entries: &[u8]) -> Vec<u8> {
        let count = entries.len() as u32 / entry;
        let mut b = vec![0u8; 4];
        b.extend_from_slice(b"PWV7");
        b.extend_from_slice(&head.to_be_bytes());
        b.extend_from_slice(&(head + entries.len() as u32).to_be_bytes());
        b.extend_from_slice(&entry.to_be_bytes());
        b.extend_from_slice(&count.to_be_bytes());
        b.resize(4 + head as usize, 0);
        b.extend_from_slice(entries);
        b
    }

    #[test]
    fn tag_entries_start_after_the_header_and_stop_at_the_count() {
        let e = [1, 2, 3, 4, 5, 6];
        assert_eq!(anlz_entries(&reply(24, 3, &e), 3), Some(&e[..]));
        // A longer header (the CDJ-3000's PWV7 has one) is skipped by its length.
        assert_eq!(anlz_entries(&reply(32, 3, &e), 3), Some(&e[..]));
        // Trailing bytes past the count are not entries.
        let mut b = reply(24, 3, &e);
        b.extend_from_slice(&[9, 9]);
        assert_eq!(anlz_entries(&b, 3), Some(&e[..]));
        // The wrong entry size (a PWV5 read as PWV7) or a short reply: none.
        assert_eq!(anlz_entries(&reply(24, 2, &[1, 2]), 3), None);
        assert_eq!(anlz_entries(&[0u8; 20], 3), None);
    }

    /// One section of an ANLZ file: tag, header length 0x18, section
    /// length, entry size, entry count, a word rekordbox puts there, entries.
    fn section(tag: &[u8; 4], entry: u32, entries: &[u8]) -> Vec<u8> {
        let mut s = tag.to_vec();
        for v in [0x18, 0x18 + entries.len() as u32, entry, entries.len() as u32 / entry, 0x0096_0000] { s.extend_from_slice(&v.to_be_bytes()); }
        s.extend_from_slice(entries);
        s
    }

    /// A whole `.2EX` as rekordbox writes it: the PMAI header, then sections.
    fn two_ex(sections: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = sections.concat();
        let mut f = b"PMAI".to_vec();
        for v in [28u32, 28 + body.len() as u32] { f.extend_from_slice(&v.to_be_bytes()); }
        f.resize(28, 0);
        f.extend_from_slice(&body);
        f
    }

    #[test]
    fn the_3band_detail_is_read_from_a_2ex_file() {
        let bands = [10u8, 20, 30, 127, 0, 64];
        // PWV7 after another section (the preview, PWV6), found by tag.
        let f = two_ex(&[section(b"PWV6", 3, &[1, 1, 1, 2, 2, 2, 3, 3, 3]), section(b"PWV7", 3, &bands)]);
        assert_eq!(pwv7_of_file(&f), Some(vec![[10, 20, 30], [127, 0, 64]]));
        // No PWV7 (an older rekordbox's file), not an ANLZ file, or cut short: none.
        assert_eq!(pwv7_of_file(&two_ex(&[section(b"PWV6", 3, &[1, 1, 1])])), None);
        assert_eq!(pwv7_of_file(b"RIFF....not anlz"), None);
        assert_eq!(pwv7_of_file(&f[..30]), None);
        // The analysis path in export.pdb names the .DAT; the 3-band is beside it.
        assert_eq!(two_ex_path("/PIONEER/USBANLZ/P016/0000875E/ANLZ0000.DAT").as_deref(), Some("PIONEER/USBANLZ/P016/0000875E/ANLZ0000.2EX"));
        assert_eq!(two_ex_path("/PIONEER/USBANLZ/x/ANLZ0000.EXT"), None);
    }

    #[test]
    fn pwv5_entries_unpack_colour_and_height() {
        // red 7, green 0, blue 5, height 31
        assert_eq!(pwv5_entry(0b111_000_101_11111_00), [7, 0, 5, 31]);
        assert_eq!(pwv5_entry(0), [0, 0, 0, 0]);
        assert_eq!(pwv5_entry(0b000_111_000_00001_11), [0, 7, 0, 1], "the low 2 bits are not height");
    }

    #[test]
    fn status_slots_map_to_dbserver_slots() {
        assert_eq!(track_slot(1), Slot::Cd);
        assert_eq!(track_slot(2), Slot::Sd);
        assert_eq!(track_slot(3), Slot::Usb);
        assert_eq!(track_slot(4), Slot::Collection);
    }

    /// The other player's playhead as drawn: it runs on at the pitch between
    /// packets, eases toward a packet that is a little off (Wi-Fi bursts),
    /// and jumps to one that is far off (a cue, a loop, a needle search).
    #[test]
    fn the_playhead_runs_on_eases_and_jumps() {
        let r = Remote::default();
        assert_eq!(r.smooth_playhead(2, 10.0, 1.0, true), 10.0, "the first packet is taken as is");
        std::thread::sleep(Duration::from_millis(50));
        let a = r.smooth_playhead(2, 10.0, 1.0, true);
        assert!(a > 10.0 && a < 10.05, "ran on toward the stale packet, not stuck on it: {a}");
        // Paused: a packet 0.2 s off is eased toward, not jumped to.
        let r = Remote::default();
        r.smooth_playhead(2, 10.0, 1.0, false);
        std::thread::sleep(Duration::from_millis(20));
        let b = r.smooth_playhead(2, 10.2, 1.0, false);
        assert!(b > 10.0 && b < 10.2, "eased: {b}");
        // Far off: jumps.
        assert_eq!(r.smooth_playhead(2, 42.0, 1.0, false), 42.0);
        // Another player: starts over at its packet.
        assert_eq!(r.smooth_playhead(3, 5.0, 1.0, true), 5.0);
    }
}
