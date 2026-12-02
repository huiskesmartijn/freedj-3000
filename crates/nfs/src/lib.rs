//! Minimal NFSv2-over-UDP client for reading a Pioneer CDJ/XDJ's linked USB.
//!
//! When a CDJ/XDJ has a USB inserted and is on the ProDJ Link network, it serves
//! that media over Sun RPC: portmapper (UDP 111) → mountd v1 → nfsd v2, all over
//! UDP.  This is the transport behind "load a track from a linked player" — the
//! player exports its stick and others mount + read `export.pdb`, the `ANLZ`
//! files, and the audio itself.
//!
//! rekordbox (the laptop app, LINK mode) serves the same NFSv2 export but its
//! portmapper is on UDP **50111**, not 111 — see [`Nfs::connect_at`].
//!
//! Two Pioneer quirks (verified against a real XDJ-1000MK2):
//!   * the export path and all NFS filenames are **UTF-16LE** (`P\0I\0O\0…`),
//!   * requests should come from a **privileged source port** (< 1024).
//!
//! This is a deliberately tiny client: portmap GETPORT, mount MNT, and NFS
//! LOOKUP / READ / READDIR — enough to browse and pull files.  Reverse-engineered
//! after Deep Symmetry's crate-digger; targets nexus/nexus2-era gear (the
//! XDJ-1000MK2). The CDJ-3000 encrypts this and is not supported.

pub mod server;

use anyhow::{anyhow, bail, Context, Result};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::Duration;

const PROG_PORTMAP: u32 = 100_000;
const PROG_MOUNT:   u32 = 100_005;
const PROG_NFS:     u32 = 100_003;
const IPPROTO_UDP:  u32 = 17;

/// Portmapper port on CDJ/XDJ hardware (standard rpcbind).
pub const PORTMAP_PLAYER:    u16 = 111;
/// Portmapper port used by rekordbox on a laptop (unprivileged).
pub const PORTMAP_REKORDBOX: u16 = 50_111;

/// An opaque NFSv2 file handle (fixed 32 bytes).
pub type Fh = [u8; 32];

/// A directory entry from READDIR.
#[derive(Debug, Clone, PartialEq)]
pub struct DirEntry {
    pub name:    String,
    pub file_id: u32,
}

pub struct Nfs {
    sock:       UdpSocket,
    server:     SocketAddrV4,
    mount_port: u16,
    nfs_port:   u16,
    xid:        u32,
}

// ── XDR helpers ───────────────────────────────────────────────────────────────

fn xdr_opaque(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
    let pad = (4 - bytes.len() % 4) % 4;
    buf.extend(std::iter::repeat(0).take(pad));
}

fn be32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Pioneer NFS filenames are UTF-16LE.
fn wide(name: &str) -> Vec<u8> {
    name.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

impl Nfs {
    /// Connect to a player and resolve its mountd + nfsd UDP ports via the
    /// standard portmapper on UDP 111 (CDJ/XDJ hardware).
    pub fn connect(ip: Ipv4Addr) -> Result<Self> {
        Self::connect_at(ip, PORTMAP_PLAYER)
    }

    /// Like [`connect`](Self::connect) but with an explicit portmapper port.
    /// rekordbox on a laptop can't bind 111 unprivileged, so it runs its
    /// portmapper on [`PORTMAP_REKORDBOX`] (UDP 50111); a CDJ loading from
    /// rekordbox asks there.
    pub fn connect_at(ip: Ipv4Addr, portmap_port: u16) -> Result<Self> {
        Self::connect_with(ip, portmap_port, Duration::from_secs(3), None)
    }

    /// [`connect`](Self::connect) from `via`: our address on the players'
    /// network and, on Apple platforms, its interface index (0 = none),
    /// which ties the socket to that interface (`IP_BOUND_IF`).  iOS sends
    /// anything for a link-local address out of Wi-Fi while Wi-Fi is up,
    /// even with the players on a wired adapter.
    pub fn connect_via(ip: Ipv4Addr, via: Option<(Ipv4Addr, u32)>) -> Result<Self> {
        Self::connect_with(ip, PORTMAP_PLAYER, Duration::from_secs(3), via)
    }

    /// A player that may be hardware (portmap 111) or software that cannot
    /// bind 111 unprivileged — another OpenDeck, or rekordbox — and so serves
    /// on [`PORTMAP_REKORDBOX`]: ask the standard port briefly, then the high
    /// one.  Both are on the same host, so a short first timeout is enough.
    pub fn connect_any(ip: Ipv4Addr) -> Result<Self> {
        match Self::connect_with(ip, PORTMAP_PLAYER, Duration::from_millis(400), None) {
            Ok(n) => Ok(n),
            Err(e) => {
                log::debug!("nfs {ip}: portmap {PORTMAP_PLAYER}: {e:#}; trying {PORTMAP_REKORDBOX}");
                Self::connect_with(ip, PORTMAP_REKORDBOX, Duration::from_secs(3), None)
            }
        }
    }

    fn connect_with(ip: Ipv4Addr, portmap_port: u16, timeout: Duration, via: Option<(Ipv4Addr, u32)>) -> Result<Self> {
        // Bind a privileged source port; the CDJ NFS server expects < 1024.
        // Fall back to an ephemeral port if we can't (works on some setups).
        let sock = bind_privileged(via).context("bind UDP socket")?;
        sock.set_read_timeout(Some(timeout))?;
        let mut me = Nfs {
            sock,
            server: SocketAddrV4::new(ip, portmap_port),
            mount_port: 0,
            nfs_port: 0,
            xid: 0x0102_0304,
        };
        me.mount_port = me.getport(PROG_MOUNT, 1)?;
        me.nfs_port   = me.getport(PROG_NFS, 2)?;
        if me.mount_port == 0 || me.nfs_port == 0 {
            bail!("player {ip} does not advertise mountd/nfsd (not serving a USB, or a CDJ-3000)");
        }
        Ok(me)
    }

    /// One RPC call over UDP, with a few retries (UDP is lossy).  Returns the
    /// reply body *after* the accepted-reply header (i.e. the procedure result).
    fn call(&mut self, prog: u32, vers: u32, proc_: u32, port: u16, args: &[u8]) -> Result<Vec<u8>> {
        self.xid = self.xid.wrapping_add(1);
        let xid = self.xid;
        let mut msg = Vec::with_capacity(40 + args.len());
        msg.extend_from_slice(&xid.to_be_bytes());
        msg.extend_from_slice(&0u32.to_be_bytes());   // mtype = CALL
        msg.extend_from_slice(&2u32.to_be_bytes());   // rpcvers
        msg.extend_from_slice(&prog.to_be_bytes());
        msg.extend_from_slice(&vers.to_be_bytes());
        msg.extend_from_slice(&proc_.to_be_bytes());
        msg.extend_from_slice(&[0; 8]);               // cred = AUTH_NULL
        msg.extend_from_slice(&[0; 8]);               // verf = AUTH_NULL
        msg.extend_from_slice(args);

        let dst = SocketAddrV4::new(*self.server.ip(), port);
        let mut buf = [0u8; 65536];
        for _ in 0..4 {
            self.sock.send_to(&msg, dst).context("nfs send")?;
            match self.sock.recv_from(&mut buf) {
                Ok((n, _)) => {
                    let r = &buf[..n];
                    if n < 24 || be32(r, 0) != xid { continue; }      // not our reply
                    if be32(r, 4) != 1 { bail!("not an RPC reply"); }  // mtype REPLY
                    if be32(r, 8) != 0 { bail!("RPC msg denied"); }    // reply_stat = ACCEPTED
                    // verf: flavor(4) + len(4) + body(len, padded)
                    let vlen = be32(r, 16) as usize;
                    let mut off = 20 + ((vlen + 3) & !3);
                    let accept_stat = be32(r, off); off += 4;
                    if accept_stat != 0 { bail!("RPC accept_stat={accept_stat}"); }
                    return Ok(r[off..].to_vec());
                }
                Err(_) => continue,   // timeout → retry
            }
        }
        bail!("no RPC reply from {dst} (prog {prog} proc {proc_})")
    }

    fn getport(&mut self, prog: u32, vers: u32) -> Result<u16> {
        let mut a = Vec::new();
        a.extend_from_slice(&prog.to_be_bytes());
        a.extend_from_slice(&vers.to_be_bytes());
        a.extend_from_slice(&IPPROTO_UDP.to_be_bytes());
        a.extend_from_slice(&0u32.to_be_bytes());
        let r = self.call(PROG_PORTMAP, 2, 3, self.server.port(), &a)?;
        Ok(be32(&r, 0) as u16)
    }

    /// MOUNTPROC_EXPORT: list the server's export names (raw bytes; Pioneer
    /// gear returns UTF-16LE such as `/\0C\0/\0`).  Handy for discovering what a
    /// rekordbox laptop exports (drive letters / volumes) before mounting.
    pub fn exports(&mut self) -> Result<Vec<Vec<u8>>> {
        let r = self.call(PROG_MOUNT, 1, 5, self.mount_port, &[])?;
        let mut out = Vec::new();
        let mut off = 0usize;
        // exportlist: bool more; then { dirpath (opaque), groups (bool-chained names), next }
        while off + 4 <= r.len() && be32(&r, off) == 1 {
            off += 4;
            let n = be32(&r, off) as usize; off += 4;
            out.push(r[off..off + n].to_vec());
            off += (n + 3) & !3;
            while off + 4 <= r.len() && be32(&r, off) == 1 {      // groups
                off += 4;
                let g = be32(&r, off) as usize; off += 4 + ((g + 3) & !3);
            }
            off += 4;                                            // groups terminator
        }
        Ok(out)
    }

    /// MNT an export (raw bytes as advertised by the server, e.g. `/\0C\0/\0`).
    pub fn mount(&mut self, export: &[u8]) -> Result<Fh> {
        let mut a = Vec::new();
        xdr_opaque(&mut a, export);
        let r = self.call(PROG_MOUNT, 1, 1, self.mount_port, &a)?;
        let status = be32(&r, 0);
        if status != 0 { bail!("MNT failed (status {status})"); }
        let mut fh = [0u8; 32];
        fh.copy_from_slice(&r[4..36]);
        Ok(fh)
    }

    /// Mount the standard CDJ USB export (`/C/`, UTF-16LE) and return its root fh.
    pub fn mount_usb(&mut self) -> Result<Fh> {
        self.mount(&wide("/C/"))
    }

    /// Mount the standard CDJ SD export (`/B/`, UTF-16LE) and return its root fh.
    pub fn mount_sd(&mut self) -> Result<Fh> {
        self.mount(&wide("/B/"))
    }

    /// LOOKUP a name in a directory → (file handle, size in bytes).
    pub fn lookup(&mut self, dir: &Fh, name: &str) -> Result<(Fh, u32)> {
        let mut a = Vec::new();
        a.extend_from_slice(dir);
        xdr_opaque(&mut a, &wide(name));
        let r = self.call(PROG_NFS, 2, 4, self.nfs_port, &a)?;
        let status = be32(&r, 0);
        if status != 0 { bail!("LOOKUP {name:?} failed (status {status})"); }
        let mut fh = [0u8; 32];
        fh.copy_from_slice(&r[4..36]);
        let size = be32(&r, 36 + 20);   // fattr.size is the 6th u32
        Ok((fh, size))
    }

    /// Like [`lookup_path`](Self::lookup_path), but `Ok(None)` when a
    /// component does not exist (NFSERR_NOENT) rather than an error.
    pub fn lookup_path_opt(&mut self, root: &Fh, path: &str) -> Result<Option<(Fh, u32)>> {
        let mut fh = *root;
        let mut size = 0;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            let mut a = Vec::new();
            a.extend_from_slice(&fh);
            xdr_opaque(&mut a, &wide(comp));
            let r = self.call(PROG_NFS, 2, 4, self.nfs_port, &a)?;
            match be32(&r, 0) {
                0 => {}
                2 => return Ok(None),
                st => bail!("LOOKUP {comp:?} failed (status {st})"),
            }
            fh.copy_from_slice(&r[4..36]);
            size = be32(&r, 36 + 20);
        }
        Ok(Some((fh, size)))
    }

    /// Resolve a `/`-separated path from a root handle.
    pub fn lookup_path(&mut self, root: &Fh, path: &str) -> Result<(Fh, u32)> {
        let mut fh = *root;
        let mut size = 0;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            let (f, s) = self.lookup(&fh, comp)?;
            fh = f; size = s;
        }
        Ok((fh, size))
    }

    /// READ up to `count` bytes at `offset` (NFSv2 caps a single read ~8 KB).
    pub fn read(&mut self, fh: &Fh, offset: u32, count: u32) -> Result<Vec<u8>> {
        let mut a = Vec::new();
        a.extend_from_slice(fh);
        a.extend_from_slice(&offset.to_be_bytes());
        a.extend_from_slice(&count.to_be_bytes());
        a.extend_from_slice(&count.to_be_bytes());   // totalcount (ignored)
        let r = self.call(PROG_NFS, 2, 6, self.nfs_port, &a)?;
        let status = be32(&r, 0);
        if status != 0 { bail!("READ failed (status {status})"); }
        let dlen = be32(&r, 4 + 68) as usize;        // status + fattr(68) + opaque
        let start = 4 + 68 + 4;
        Ok(r[start..start + dlen].to_vec())
    }

    /// Read an entire file with up to [`WINDOW`](Self::WINDOW) 8 KB reads in
    /// flight.  NFSv2 caps a read at 8 KB, so a serial loop pays one round
    /// trip per 8 KB — fine on a switch, minutes over Wi-Fi or a VPN (a 12 MB
    /// track across a hotspot + Tailscale took ~2 min at 60 ms RTT).  Keeping
    /// a window of requests outstanding and matching replies by xid makes the
    /// transfer bandwidth-bound instead.  Lost datagrams are re-sent after a
    /// short timeout; the server sees plain independent READs, which every
    /// NFS server (the CDJ's included) must handle.
    pub fn read_file(&mut self, fh: &Fh, size: u32) -> Result<Vec<u8>> {
        self.read_file_with(fh, size, |_| true)
    }

    /// Like [`read_file`](Self::read_file), handing `on_bytes` the file's
    /// bytes in order as the front of it completes; it returns false to stop.
    pub fn read_file_with(&mut self, fh: &Fh, size: u32, on_bytes: impl FnMut(&[u8]) -> bool) -> Result<Vec<u8>> {
        self.read_range_with(fh, 0, size, false, on_bytes)
    }

    /// `len` bytes from `start`, pipelined as [`read_file`](Self::read_file)
    /// reads a whole file: one stretch of a big file (a page of a stems
    /// role) without reading the rest.  A short file is an error.
    pub fn read_range(&mut self, fh: &Fh, start: u32, len: u32) -> Result<Vec<u8>> {
        self.read_range_with(fh, start, len, true, |_| true)
    }

    /// `exact`: a reply shorter than asked (the file ends early) is an
    /// error; otherwise the rest stays zero, as whole-file reads always did.
    fn read_range_with(&mut self, fh: &Fh, start: u32, size: u32, exact: bool, mut on_bytes: impl FnMut(&[u8]) -> bool) -> Result<Vec<u8>> {
        const CHUNK: u32 = 8192;
        let mut out = vec![0u8; size as usize];
        if size == 0 { return Ok(out); }
        start.checked_add(size).ok_or_else(|| anyhow!("READ past 4 GiB"))?;
        let mut short = false;
        let nblocks = ((size + CHUNK - 1) / CHUNK) as usize;
        let dst = SocketAddrV4::new(*self.server.ip(), self.nfs_port);
        // Outstanding requests: xid → (block index, time sent, retries)
        let mut inflight: std::collections::HashMap<u32, (usize, std::time::Instant, u32)> = std::collections::HashMap::new();
        let mut next = 0usize;          // next block to request
        let mut done = 0usize;
        let mut got = vec![false; nblocks];
        let mut contig = 0usize;        // blocks delivered in order so far
        let old_timeout = self.sock.read_timeout()?;
        self.sock.set_read_timeout(Some(Duration::from_millis(50)))?;
        let mut buf = vec![0u8; 65536];
        let send = |me: &mut Self, block: usize, inflight: &mut std::collections::HashMap<u32, (usize, std::time::Instant, u32)>, retries: u32| -> Result<()> {
            me.xid = me.xid.wrapping_add(1);
            let xid = me.xid;
            let rel = block as u32 * CHUNK;
            let off = start + rel;
            let want = CHUNK.min(size - rel);
            let mut msg = Vec::with_capacity(84);
            msg.extend_from_slice(&xid.to_be_bytes());
            msg.extend_from_slice(&0u32.to_be_bytes());
            msg.extend_from_slice(&2u32.to_be_bytes());
            msg.extend_from_slice(&PROG_NFS.to_be_bytes());
            msg.extend_from_slice(&2u32.to_be_bytes());
            msg.extend_from_slice(&6u32.to_be_bytes());
            msg.extend_from_slice(&[0; 16]);
            msg.extend_from_slice(fh);
            msg.extend_from_slice(&off.to_be_bytes());
            msg.extend_from_slice(&want.to_be_bytes());
            msg.extend_from_slice(&want.to_be_bytes());
            me.sock.send_to(&msg, dst).context("nfs send")?;
            inflight.insert(xid, (block, std::time::Instant::now(), retries));
            Ok(())
        };
        let result = (|| -> Result<()> {
            while done < nblocks {
                while next < nblocks && inflight.len() < Self::WINDOW {
                    send(self, next, &mut inflight, 0)?;
                    next += 1;
                }
                match self.sock.recv_from(&mut buf) {
                    Ok((n, _)) => {
                        let r = &buf[..n];
                        if n < 24 { continue; }
                        let Some((block, _, _)) = inflight.remove(&be32(r, 0)) else { continue };
                        if be32(r, 4) != 1 || be32(r, 8) != 0 { bail!("READ: RPC reply not accepted"); }
                        let vlen = be32(r, 16) as usize;
                        let mut off = 20 + ((vlen + 3) & !3);
                        if be32(r, off) != 0 { bail!("READ: RPC accept_stat {}", be32(r, off)); }
                        off += 4;
                        let status = be32(r, off);
                        if status != 0 { bail!("READ failed (status {status})"); }
                        let dlen = be32(r, off + 4 + 68) as usize;
                        let start = off + 4 + 68 + 4;
                        let at = block * CHUNK as usize;
                        let take = dlen.min(out.len() - at);
                        if take < (CHUNK as usize).min(out.len() - at) { short = true; }
                        out[at..at + take].copy_from_slice(&r[start..start + take]);
                        if !got[block] { got[block] = true; done += 1; }
                        if got[contig.min(nblocks - 1)] && contig < nblocks {
                            let from = contig * CHUNK as usize;
                            while contig < nblocks && got[contig] { contig += 1; }
                            let to = (contig * CHUNK as usize).min(out.len());
                            if to > from && !on_bytes(&out[from..to]) { bail!("read stopped"); }
                        }
                    }
                    Err(_) => {
                        // Re-send anything older than the retransmit timeout.
                        let now = std::time::Instant::now();
                        let stale: Vec<(u32, usize, u32)> = inflight.iter()
                            .filter(|(_, (_, t, _))| now.duration_since(*t) > Duration::from_millis(400))
                            .map(|(x, (b, _, k))| (*x, *b, *k)).collect();
                        for (xid, block, k) in stale {
                            inflight.remove(&xid);
                            if k >= 8 { bail!("no READ reply for block {block} after {k} retries"); }
                            send(self, block, &mut inflight, k + 1)?;
                        }
                    }
                }
            }
            Ok(())
        })();
        self.sock.set_read_timeout(old_timeout)?;
        result?;
        if short && exact { bail!("READ: short read in {start}+{size} (file shorter?)"); }
        Ok(out)
    }

    /// Reads in flight at once for [`read_file`](Self::read_file).
    pub const WINDOW: usize = 32;

    /// List a directory (one READDIR; large dirs may need cookie paging — TODO).
    pub fn readdir(&mut self, fh: &Fh) -> Result<Vec<DirEntry>> {
        // One READDIR reply holds a page of entries; follow the last cookie
        // until the server says eof.  Asking once returned only the first
        // page (~27 names of a large folder).
        let mut out = Vec::new();
        let mut cookie = 0u32;
        for _ in 0..10_000 {
            let mut a = Vec::new();
            a.extend_from_slice(fh);
            a.extend_from_slice(&cookie.to_be_bytes());
            a.extend_from_slice(&8192u32.to_be_bytes());  // count
            let r = self.call(PROG_NFS, 2, 16, self.nfs_port, &a)?;
            let status = be32(&r, 0);
            if status != 0 { bail!("READDIR failed (status {status})"); }
            let (entries, last, eof) = parse_readdir(&r[4..])?;
            let progressed = !entries.is_empty();
            out.extend(entries);
            match last {
                Some(c) if !eof && progressed => cookie = c,
                _ => break,
            }
        }
        Ok(out)
    }
}

/// One READDIR reply body (after the status): its entries, the last
/// entry's cookie, and the eof flag.
fn parse_readdir(r: &[u8]) -> Result<(Vec<DirEntry>, Option<u32>, bool)> {
    let mut out = Vec::new();
    let mut last = None;
    let mut off = 0;
    loop {
        if off + 4 > r.len() { bail!("READDIR reply cut short"); }
        let more = be32(r, off); off += 4;
        if more == 0 { break; }
        if off + 8 > r.len() { bail!("READDIR entry cut short"); }
        let file_id = be32(r, off); off += 4;
        let nlen = be32(r, off) as usize; off += 4;
        if off + nlen + 4 > r.len() { bail!("READDIR name cut short"); }
        let raw = &r[off..off + nlen]; off += (nlen + 3) & !3;
        last = Some(be32(r, off)); off += 4;
        // Names are UTF-16LE.
        let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        out.push(DirEntry { name: String::from_utf16_lossy(&units), file_id });
    }
    let eof = off + 4 <= r.len() && be32(r, off) != 0;
    Ok((out, last, eof))
}

/// Bind a UDP socket on a privileged local port (CDJ NFS wants source < 1024);
/// fall back to an ephemeral port if privileged binding is not permitted.
fn bind_privileged(via: Option<(Ipv4Addr, u32)>) -> Result<UdpSocket> {
    let local = via.map_or(Ipv4Addr::UNSPECIFIED, |(ip, _)| ip);
    let sock = [1023u16, 1022, 1021, 900, 800].into_iter()
        .find_map(|port| UdpSocket::bind(SocketAddrV4::new(local, port)).ok())
        .map_or_else(|| UdpSocket::bind(SocketAddrV4::new(local, 0)), Ok)
        .map_err(|e| anyhow!("bind udp: {e}"))?;
    #[cfg(target_vendor = "apple")]
    if let Some(i) = via.and_then(|(_, i)| std::num::NonZeroU32::new(i)) {
        socket2::SockRef::from(&sock).bind_device_by_index_v4(Some(i)).map_err(|e| anyhow!("bind to interface {i}: {e}"))?;
    }
    Ok(sock)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u32, name: &str, cookie: u32) -> Vec<u8> {
        let units: Vec<u8> = name.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let mut v = 1u32.to_be_bytes().to_vec();
        v.extend(id.to_be_bytes());
        v.extend((units.len() as u32).to_be_bytes());
        v.extend(&units);
        v.resize(v.len() + ((4 - units.len() % 4) % 4), 0);
        v.extend(cookie.to_be_bytes());
        v
    }

    #[test]
    fn readdir_page_gives_entries_last_cookie_and_eof() {
        let mut r = entry(5, "P001", 11);
        r.extend(entry(6, "P00A", 12));
        r.extend(0u32.to_be_bytes());          // no more entries
        r.extend(0u32.to_be_bytes());          // not eof: ask again from cookie 12
        let (e, last, eof) = parse_readdir(&r).unwrap();
        assert_eq!(e.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["P001", "P00A"]);
        assert_eq!((last, eof), (Some(12), false));
        let mut end = 0u32.to_be_bytes().to_vec();
        end.extend(1u32.to_be_bytes());
        assert_eq!(parse_readdir(&end).unwrap(), (vec![], None, true));
        assert!(parse_readdir(&entry(5, "P001", 11)).is_err(), "a cut-off reply is an error");
    }
    // Gated: OPENDECK_TEST_NFS=192.168.68.58  (a linked CDJ/XDJ with a USB in it)
    #[test]
    fn reads_export_pdb_over_nfs() {
        let Ok(ip) = std::env::var("OPENDECK_TEST_NFS") else { return };
        let ip: Ipv4Addr = ip.parse().expect("valid IPv4");
        let mut nfs = Nfs::connect(ip).expect("connect");
        let root = nfs.mount_usb().expect("mount /C/");
        let (fh, size) = nfs.lookup_path(&root, "PIONEER/rekordbox/export.pdb").expect("lookup pdb");
        assert!(size > 0, "pdb has size");
        let head = nfs.read(&fh, 0, 16).expect("read");
        // pdb: u32 0, then page_size (little-endian) = 4096
        assert_eq!(&head[0..4], &[0, 0, 0, 0], "pdb magic");
        let page_size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
        assert_eq!(page_size, 4096, "pdb page_size");
        // READDIR the root should list PIONEER
        let entries = nfs.readdir(&root).expect("readdir");
        assert!(entries.iter().any(|e| e.name == "PIONEER"), "PIONEER in root");
        println!("OK: export.pdb {size} bytes, page_size {page_size}, {} root entries", entries.len());
    }
}
