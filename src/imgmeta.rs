//! Metadata blocks of source images: ICC profile, Exif (TIFF structure), XMP packet, IPTC (IIM).

use std::io::Read;

#[derive(Debug, Default, Clone)]
pub struct SourceMeta {
    pub icc: Option<Vec<u8>>,
    /// Text values of the Exif (or a TIFF's own tags): see `exif_strings`.
    pub exif_text: Vec<(u16, String)>,
    pub xmp: Option<Vec<u8>>,
    /// IPTC-NAA records (IIM), as stored in Photoshop's resource 0x0404 or TIFF tag 33723.
    pub iptc: Option<Vec<u8>>,
}

pub fn of(bytes: &[u8]) -> SourceMeta {
    if bytes.starts_with(&[0xFF, 0xD8]) {
        jpeg(bytes)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        png(bytes)
    } else if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        tiff(bytes)
    } else {
        SourceMeta::default()
    }
}

/// JPEG APP segments (up to the first scan).
pub fn jpeg_segments(b: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    let mut i = 2;
    while i + 4 <= b.len() {
        if b[i] != 0xFF {
            break;
        }
        let m = b[i + 1];
        if m == 0xFF {
            i += 1; // fill byte
            continue;
        }
        if m == 0x01 || (0xD0..=0xD8).contains(&m) {
            i += 2;
            continue;
        }
        if m == 0xDA || m == 0xD9 {
            break;
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        if len < 2 || i + 2 + len > b.len() {
            break;
        }
        out.push((m, &b[i + 4..i + 2 + len]));
        i += 2 + len;
    }
    out
}

/// Whether `b` (the start of a JPEG) reaches its first scan, so every metadata segment is in it.
pub fn jpeg_head_complete(b: &[u8]) -> bool {
    let mut i = 2;
    while i + 4 <= b.len() {
        if b[i] != 0xFF {
            return true; // not a marker: nothing more to find
        }
        let m = b[i + 1];
        if m == 0xFF {
            i += 1;
            continue;
        }
        if m == 0x01 || (0xD0..=0xD8).contains(&m) {
            i += 2;
            continue;
        }
        if m == 0xDA || m == 0xD9 {
            return true;
        }
        i += 2 + u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
    }
    false
}

const XMP_ID: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";

pub fn jpeg(b: &[u8]) -> SourceMeta {
    let mut m = SourceMeta::default();
    let mut icc_parts: Vec<(u8, &[u8])> = Vec::new();
    let mut irb = Vec::new();
    for (marker, p) in jpeg_segments(b) {
        match marker {
            0xE1 if p.starts_with(b"Exif\0") && m.exif_text.is_empty() => m.exif_text = exif_strings(&p[6.min(p.len())..]),
            0xE1 if p.starts_with(XMP_ID) && m.xmp.is_none() => m.xmp = Some(p[XMP_ID.len()..].to_vec()),
            0xE2 if p.starts_with(b"ICC_PROFILE\0") && p.len() > 14 => icc_parts.push((p[12], &p[14..])),
            0xED if p.starts_with(b"Photoshop 3.0\0") => irb.extend_from_slice(&p[14..]),
            _ => {}
        }
    }
    if !icc_parts.is_empty() {
        icc_parts.sort_by_key(|x| x.0);
        m.icc = Some(icc_parts.iter().flat_map(|x| x.1.iter().copied()).collect());
    }
    m.iptc = photoshop_iptc(&irb);
    m
}

/// The IPTC block (resource 0x0404) of a Photoshop image resource block (`8BIM...`).
pub fn photoshop_iptc(irb: &[u8]) -> Option<Vec<u8>> {
    let mut out: Option<Vec<u8>> = None;
    let mut i = 0;
    while i + 12 <= irb.len() && &irb[i..i + 4] == b"8BIM" {
        let id = u16::from_be_bytes([irb[i + 4], irb[i + 5]]);
        let name_len = irb[i + 6] as usize;
        let mut j = i + 7 + name_len;
        if (1 + name_len) % 2 == 1 {
            j += 1; // pascal string padded to even
        }
        let size = u32::from_be_bytes(irb.get(j..j + 4)?.try_into().ok()?) as usize;
        let data = irb.get(j + 4..j + 4 + size)?;
        if id == 0x0404 && !data.is_empty() {
            out.get_or_insert_with(Vec::new).extend_from_slice(data);
        }
        i = j + 4 + size + (size % 2);
    }
    out
}

fn inflate(z: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(z).read_to_end(&mut out).ok()?;
    Some(out)
}

pub fn png(b: &[u8]) -> SourceMeta {
    let mut m = SourceMeta::default();
    let mut i = 8;
    while i + 12 <= b.len() {
        let n = u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) as usize;
        let ty = &b[i + 4..i + 8];
        let Some(d) = b.get(i + 8..i + 8 + n) else { break };
        match ty {
            b"iCCP" => {
                if let Some(z) = d.iter().position(|&c| c == 0) {
                    m.icc = d.get(z + 2..).and_then(inflate);
                }
            }
            b"eXIf" => m.exif_text = exif_strings(d),
            b"iTXt" if d.starts_with(b"XML:com.adobe.xmp\0") => {
                // keyword\0 compression_flag compression_method lang\0 translated\0 text
                let rest = &d[18..];
                if rest.len() >= 2 {
                    let (flag, rest) = (rest[0], &rest[2..]);
                    let mut parts = rest.splitn(3, |&c| c == 0);
                    let _lang = parts.next();
                    let _tr = parts.next();
                    if let Some(text) = parts.next() {
                        m.xmp = if flag == 1 { inflate(text) } else { Some(text.to_vec()) };
                    }
                }
            }
            b"IDAT" | b"IEND" => {}
            _ => {}
        }
        i += 12 + n;
    }
    m
}

/// A TIFF directory entry's value bytes.
pub struct Tiff<'a> {
    b: &'a [u8],
    le: bool,
}

impl<'a> Tiff<'a> {
    pub fn new(b: &'a [u8]) -> Option<Self> {
        let le = match b.get(0..4)? {
            b"II*\0" => true,
            b"MM\0*" => false,
            _ => return None,
        };
        Some(Tiff { b, le })
    }
    fn u16(&self, o: usize) -> Option<u16> {
        let x: [u8; 2] = self.b.get(o..o + 2)?.try_into().ok()?;
        Some(if self.le { u16::from_le_bytes(x) } else { u16::from_be_bytes(x) })
    }
    fn u32(&self, o: usize) -> Option<u32> {
        let x: [u8; 4] = self.b.get(o..o + 4)?.try_into().ok()?;
        Some(if self.le { u32::from_le_bytes(x) } else { u32::from_be_bytes(x) })
    }
    pub fn ifd0(&self) -> Option<usize> {
        self.u32(4).map(|v| v as usize)
    }
    /// Entries of the IFD at `off`: (tag, type, count, value bytes).
    pub fn entries(&self, off: usize) -> Vec<(u16, u16, u32, &'a [u8])> {
        let mut out = Vec::new();
        let Some(n) = self.u16(off) else { return out };
        for k in 0..n.min(1000) as usize {
            let e = off + 2 + k * 12;
            let (Some(tag), Some(ty), Some(count)) = (self.u16(e), self.u16(e + 2), self.u32(e + 4)) else { break };
            let unit = match ty {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 | 13 => 4,
                5 | 10 | 12 => 8,
                _ => continue,
            };
            let len = unit * count as usize;
            let data = if len <= 4 {
                self.b.get(e + 8..e + 8 + len)
            } else {
                self.u32(e + 8).and_then(|o| self.b.get(o as usize..(o as usize).checked_add(len)?))
            };
            if let Some(d) = data {
                out.push((tag, ty, count, d));
            }
        }
        out
    }
    pub fn pointer(&self, data: &[u8]) -> Option<usize> {
        let x: [u8; 4] = data.get(0..4)?.try_into().ok()?;
        Some(if self.le { u32::from_le_bytes(x) } else { u32::from_be_bytes(x) } as usize)
    }
    pub fn is_le(&self) -> bool {
        self.le
    }
}

pub fn tiff(b: &[u8]) -> SourceMeta {
    let mut m = SourceMeta::default();
    let Some(t) = Tiff::new(b) else { return m };
    let Some(ifd0) = t.ifd0() else { return m };
    for (tag, _ty, _n, d) in t.entries(ifd0) {
        match tag {
            700 => m.xmp = Some(d.to_vec()),
            33723 if m.iptc.is_none() => m.iptc = Some(d.to_vec()),
            34377 if m.iptc.is_none() => m.iptc = photoshop_iptc(d),
            34675 => m.icc = Some(d.to_vec()),
            _ => {}
        }
    }
    // A TIFF's own first directory holds the Exif-style tags (Artist, Copyright...).
    m.exif_text = exif_strings(b);
    m
}

/// Exif text values worth comparing with IPTC: ASCII tags, Windows XP* tags (UTF-16LE),
/// UserComment, from IFD0 and the Exif IFD.
pub fn exif_strings(exif: &[u8]) -> Vec<(u16, String)> {
    let mut out = Vec::new();
    let Some(t) = Tiff::new(exif) else { return out };
    let Some(ifd0) = t.ifd0() else { return out };
    let mut dirs = vec![ifd0];
    let mut k = 0;
    while k < dirs.len() && k < 4 {
        for (tag, ty, _n, d) in t.entries(dirs[k]) {
            match (tag, ty) {
                (0x8769, _) => {
                    if let Some(p) = t.pointer(d) {
                        dirs.push(p);
                    }
                }
                (_, 2) => out.push((tag, String::from_utf8_lossy(d).trim_end_matches('\0').trim().to_string())),
                (0x9C9B..=0x9C9F, _) => {
                    let u: Vec<u16> = d.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                    out.push((tag, String::from_utf16_lossy(&u).trim_end_matches('\0').trim().to_string()));
                }
                (0x9286, _) if d.len() > 8 => {
                    let body = &d[8..];
                    let s = if d.starts_with(b"UNICODE\0") {
                        let u: Vec<u16> = body
                            .chunks_exact(2)
                            .map(|c| if t.is_le() { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) })
                            .collect();
                        String::from_utf16_lossy(&u)
                    } else {
                        String::from_utf8_lossy(body).into_owned()
                    };
                    out.push((tag, s.trim_end_matches('\0').trim().to_string()));
                }
                _ => {}
            }
        }
        k += 1;
    }
    out.retain(|(_, s)| !s.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photoshop_block() {
        let iim = [0x1C, 2, 5, 0, 3, b'a', b'b', b'c'];
        let mut irb = b"8BIM\x04\x04\0\0".to_vec();
        irb.extend_from_slice(&(iim.len() as u32).to_be_bytes());
        irb.extend_from_slice(&iim);
        irb.push(0); // pad to even
        irb.extend_from_slice(b"8BIM\x03\xED\0\0\0\0\0\x02xx");
        assert_eq!(photoshop_iptc(&irb).unwrap(), iim);
    }
}
