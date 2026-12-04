//! Finding the entries of a zip whose central directory is missing or damaged (a download cut
//! short: "Could not find EOCD"), the way 7-Zip does: every entry also has a local header in
//! front of its data, so the archive is walked front to back from one local header to the next.
//! The entries found are then read with the zip crate's stream reader (all methods, passwords,
//! CRC check) from their local header.

use std::io::{self, SeekFrom};

use super::ReadSeek;
use crate::meta::{Times, from_filetime, from_local, from_unix};

const LOCAL: [u8; 4] = *b"PK\x03\x04";
const CENTRAL: [u8; 4] = *b"PK\x01\x02";
const END: [u8; 4] = *b"PK\x05\x06";
const END64: [u8; 4] = *b"PK\x06\x06";
const DESCRIPTOR: [u8; 4] = *b"PK\x07\x08";

/// One entry found from its local header.
#[derive(Clone, Debug)]
pub struct Found {
    /// Where its local header starts.
    pub header: u64,
    pub flags: u16,
    pub compressed: u64,
    pub size: u64,
    /// From the local header, or from the data descriptor after the data. None when the
    /// descriptor is missing (cut off right after the data), so it can't be checked.
    pub crc: Option<u32>,
    /// Sizes and CRC come from a data descriptor (the local header doesn't have them).
    pub descriptor: bool,
    pub name_raw: Vec<u8>,
    /// Unicode Path extra field (0x7075).
    pub unicode_name: Option<String>,
    pub times: Times,
    /// Why its data can't be read (the archive ends inside it, or its compressed data is broken
    /// so where it ends is unknown).
    pub problem: Option<String>,
}

impl Found {
    pub fn encrypted(&self) -> bool {
        self.flags & 1 != 0
    }
}

pub struct Recovered {
    pub entries: Vec<Found>,
    /// Bytes between entries that held no readable local header (skipped).
    pub skipped: u64,
    /// The archive ends inside a local header or an entry's data.
    pub cut: bool,
}

/// Compression methods a real local header may name (stored, deflate, deflate64, bzip2, lzma,
/// zstd, xz, ppmd, AES).
fn known_method(m: u16) -> bool {
    matches!(m, 0 | 8 | 9 | 12 | 14 | 93 | 95 | 98 | 99)
}

/// Read up to `buf.len()` bytes at `off`; fewer at the end of the input.
fn read_at(r: &mut dyn ReadSeek, off: u64, buf: &mut [u8]) -> io::Result<usize> {
    r.seek(SeekFrom::Start(off))?;
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

/// The first offset at or after `from` where `pat` starts and `accept` agrees.
fn find(r: &mut dyn ReadSeek, from: u64, len: u64, pat: [u8; 4], accept: &mut dyn FnMut(&mut dyn ReadSeek, u64) -> io::Result<bool>) -> io::Result<Option<u64>> {
    let mut buf = vec![0u8; 1 << 16];
    let mut pos = from;
    while pos + 4 <= len {
        let n = read_at(r, pos, &mut buf)?;
        if n < 4 {
            break;
        }
        let hits: Vec<u64> = (0..=n - 4).filter(|&i| buf[i..i + 4] == pat).map(|i| pos + i as u64).collect();
        for p in hits {
            if accept(r, p)? {
                return Ok(Some(p));
            }
        }
        // Overlap by 3 so a signature across the chunk border is seen.
        pos += (n - 3) as u64;
    }
    Ok(None)
}

/// A plausible local header at `p` (when looking for the next entry after damaged data).
fn plausible_header(r: &mut dyn ReadSeek, p: u64, len: u64) -> io::Result<bool> {
    let mut h = [0u8; 30];
    if read_at(r, p, &mut h)? < 30 {
        return Ok(false);
    }
    let nlen = u16_at(&h, 26) as u64;
    Ok(known_method(u16_at(&h, 8)) && (1..=4096).contains(&nlen) && p + 30 + nlen <= len)
}

/// DOS date and time (local time) as stored in zip headers.
fn dos_time(time: u16, date: u16) -> Option<std::time::SystemTime> {
    let (y, mo, d) = (1980 + (date >> 9) as i32, ((date >> 5) & 15) as u32, (date & 31) as u32);
    let (h, mi, s) = ((time >> 11) as u32, ((time >> 5) & 63) as u32, ((time & 31) * 2) as u32);
    from_local(y, mo, d, h, mi, s)
}

/// What the local header's extra fields say: zip64 sizes, a Unicode name, times.
struct Extra {
    zip64: Option<(Option<u64>, Option<u64>)>,
    unicode_name: Option<String>,
    times: Times,
}

fn parse_extra(x: &[u8], size32: u32, compressed32: u32) -> Extra {
    let mut e = Extra { zip64: None, unicode_name: None, times: Times::default() };
    let (mut ext_m, mut ext_a, mut ext_c) = (None, None, None);
    let mut i = 0;
    while i + 4 <= x.len() {
        let (id, n) = (u16_at(x, i), u16_at(x, i + 2) as usize);
        let Some(d) = x.get(i + 4..i + 4 + n) else { break };
        match id {
            0x0001 => {
                // Uncompressed then compressed size, each only when its 32-bit field is maxed.
                let mut vals = d.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap()));
                let size = if size32 == u32::MAX { vals.next() } else { None };
                let compressed = if compressed32 == u32::MAX { vals.next() } else { None };
                e.zip64 = Some((size, compressed));
            }
            0x7075 if d.len() > 5 && d[0] == 1 => e.unicode_name = std::str::from_utf8(&d[5..]).ok().map(|s| s.to_string()),
            0x000a if d.len() >= 4 => {
                let mut j = 4;
                while j + 4 <= d.len() {
                    let (tag, sz) = (u16_at(d, j), u16_at(d, j + 2) as usize);
                    if tag == 1 && sz >= 24 && j + 4 + 24 <= d.len() {
                        e.times.modified = from_filetime(u64_at(d, j + 4));
                        e.times.accessed = from_filetime(u64_at(d, j + 12));
                        e.times.created = from_filetime(u64_at(d, j + 20));
                    }
                    j += 4 + sz;
                }
            }
            0x5455 if !d.is_empty() => {
                let flags = d[0];
                let mut j = 1;
                let mut next = |bit: u8| {
                    if flags & bit != 0 && j + 4 <= d.len() {
                        let v = i32::from_le_bytes(d[j..j + 4].try_into().unwrap());
                        j += 4;
                        from_unix(v as i64)
                    } else {
                        None
                    }
                };
                ext_m = next(1);
                ext_a = next(2);
                ext_c = next(4);
            }
            _ => {}
        }
        i += 4 + n;
    }
    // NTFS times win, then the extended timestamp (as for an intact zip).
    if e.times.modified.is_none() {
        e.times.modified = ext_m;
        e.times.accessed = e.times.accessed.or(ext_a);
        e.times.created = e.times.created.or(ext_c);
    }
    e
}

/// Where a deflate stream starting at `data` ends: (compressed, uncompressed) length. None when
/// the input ends first; an error when the data is broken.
fn deflate_end(r: &mut dyn ReadSeek, data: u64) -> io::Result<Option<(u64, u64)>> {
    use flate2::{Decompress, FlushDecompress, Status};
    let mut d = Decompress::new(false);
    let mut inbuf = vec![0u8; 1 << 16];
    let mut outbuf = vec![0u8; 1 << 18];
    let mut off = data;
    loop {
        let n = read_at(r, off, &mut inbuf)?;
        if n == 0 {
            return Ok(None);
        }
        let start = d.total_in();
        loop {
            let used = (d.total_in() - start) as usize;
            if used >= n {
                break;
            }
            let (before_in, before_out) = (d.total_in(), d.total_out());
            let st = d.decompress(&inbuf[used..n], &mut outbuf, FlushDecompress::None).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if st == Status::StreamEnd {
                return Ok(Some((d.total_in(), d.total_out())));
            }
            // Needs more input (the output buffer is just reused).
            if d.total_in() == before_in && d.total_out() == before_out {
                break;
            }
        }
        let used = d.total_in() - start;
        if used == 0 {
            // Nothing more decodes from what is there: the input ends (or the data is stuck).
            return if n < inbuf.len() { Ok(None) } else { Err(io::Error::new(io::ErrorKind::InvalidData, "deflate data makes no progress")) };
        }
        off += used;
    }
}

/// Walk the local headers from the start. Stops at the central directory (what is left of it)
/// or where the input ends; skips damaged stretches up to the next plausible local header.
pub fn scan(r: &mut dyn ReadSeek) -> io::Result<Recovered> {
    let len = r.seek(SeekFrom::End(0))?;
    let mut out = Recovered { entries: Vec::new(), skipped: 0, cut: false };
    let mut pos = 0u64;
    let mut sig = [0u8; 4];
    loop {
        if read_at(r, pos, &mut sig)? < 4 {
            break;
        }
        if sig == CENTRAL || sig == END || sig == END64 {
            break;
        }
        if sig != LOCAL {
            match find(r, pos + 1, len, LOCAL, &mut |r, p| plausible_header(r, p, len))? {
                Some(p) => {
                    out.skipped += p - pos;
                    pos = p;
                    continue;
                }
                None => {
                    out.skipped += len - pos;
                    break;
                }
            }
        }
        let mut h = [0u8; 30];
        if read_at(r, pos, &mut h)? < 30 {
            out.cut = true;
            break;
        }
        let flags = u16_at(&h, 6);
        let method = u16_at(&h, 8);
        let (crc32, compressed32, size32) = (u32_at(&h, 14), u32_at(&h, 18), u32_at(&h, 22));
        let (nlen, xlen) = (u16_at(&h, 26) as usize, u16_at(&h, 28) as usize);
        let mut var = vec![0u8; nlen + xlen];
        if read_at(r, pos + 30, &mut var)? < var.len() {
            out.cut = true;
            break;
        }
        let extra = parse_extra(&var[nlen..], size32, compressed32);
        let mut times = extra.times;
        if times.modified.is_none() {
            times.modified = dos_time(u16_at(&h, 10), u16_at(&h, 12));
        }
        let data = pos + 30 + (nlen + xlen) as u64;
        let mut f = Found {
            header: pos,
            flags,
            compressed: extra.zip64.and_then(|z| z.1).unwrap_or(compressed32 as u64),
            size: extra.zip64.and_then(|z| z.0).unwrap_or(size32 as u64),
            crc: Some(crc32),
            descriptor: flags & 8 != 0,
            name_raw: var[..nlen].to_vec(),
            unicode_name: extra.unicode_name,
            times,
            problem: None,
        };
        let wide = extra.zip64.is_some();
        let desc_len = |sig: bool| (if sig { 4 } else { 0 }) + 4 + if wide { 16 } else { 8 };
        let next;
        if !f.descriptor {
            if data + f.compressed > len {
                f.problem = Some("cut off (the archive ends inside this file)".into());
                out.entries.push(f);
                out.cut = true;
                break;
            }
            next = data + f.compressed;
        } else {
            // The sizes follow the data. Deflate data tells where it ends; anything else
            // (stored, encrypted) ends where a descriptor with the matching size starts.
            let end = if method == 8 && !f.encrypted() {
                match deflate_end(r, data) {
                    Ok(Some((c, u))) => Some((c, Some(u))),
                    Ok(None) => None,
                    Err(_) => {
                        // Where it ends is unknown: look for the next entry after its start.
                        f.problem = Some("damaged data".into());
                        out.entries.push(f);
                        pos = data;
                        continue;
                    }
                }
            } else {
                let mut desc = vec![0u8; desc_len(true)];
                find(r, data, len, DESCRIPTOR, &mut |r, p| {
                    Ok(read_at(r, p, &mut desc)? == desc.len() && (if wide { u64_at(&desc, 8) } else { u32_at(&desc, 8) as u64 }) == p - data)
                })?
                .map(|p| (p - data, None))
            };
            let Some((c, u)) = end else {
                f.problem = Some("cut off (the archive ends inside this file)".into());
                out.entries.push(f);
                out.cut = true;
                break;
            };
            f.compressed = c;
            let at = data + c;
            let mut desc = vec![0u8; desc_len(true)];
            let n = read_at(r, at, &mut desc)?;
            let signed = n >= 4 && desc[..4] == DESCRIPTOR;
            let body = if signed { &desc[4..n] } else { &desc[..n] };
            if body.len() >= desc_len(false) {
                f.crc = Some(u32_at(body, 0));
                f.size = if wide { u64_at(body, 12) } else { u32_at(body, 8) as u64 };
                next = at + desc_len(signed) as u64;
            } else {
                // The data is all there, its descriptor isn't: the CRC can't be checked.
                f.crc = None;
                f.size = u.unwrap_or(c);
                next = len;
            }
        }
        out.entries.push(f);
        pos = next;
    }
    Ok(out)
}
