//! Writing an ICC profile the way a JPEG XL codestream stores it after the headers.
//!
//! The stream is: `U64 enc_size`, an entropy code for 41 contexts, then `enc_size` coded bytes.
//! The coded bytes are libjxl's "encoded ICC": varint output size, varint command size, the
//! commands, the 128 header bytes as differences from a predicted header, then the payload.
//! This writer uses the simplest valid form: one prefix code where every byte value is 8 bits,
//! no tag list, and one "insert" command for everything after the header. Decoders rebuild the
//! profile byte for byte; it is just not compressed (libjxl would shrink it a little).

use super::bits::BitWriter;

fn varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// libjxl's predicted ICC header byte at `i` (decoders add the stored difference to it).
fn predict(i: usize, size: u32, icc: &[u8]) -> u8 {
    match i {
        0..=3 => size.to_be_bytes()[i],
        8 => 4,
        12..=23 => b"mntrRGB XYZ "[i - 12],
        36..=39 => b"acsp"[i - 36],
        41 | 42 if icc[40] == b'A' => b'P',
        43 if icc[40] == b'A' => b'L',
        41 if icc[40] == b'M' => b'S',
        42 if icc[40] == b'M' => b'F',
        43 if icc[40] == b'M' => b'T',
        42 if icc[40] == b'S' && icc[41] == b'G' => b'I',
        43 if icc[40] == b'S' && icc[41] == b'G' => b' ',
        42 if icc[40] == b'S' && icc[41] == b'U' => b'N',
        43 if icc[40] == b'S' && icc[41] == b'U' => b'W',
        70 => 246,
        71 => 214,
        73 => 1,
        78 => 211,
        79 => 45,
        80..=83 => icc[4 + i - 80],
        _ => 0,
    }
}

/// Code-length code order (Brotli).
const ORDER: [usize; 18] = [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15];

pub fn encode(icc: &[u8]) -> Result<BitWriter, &'static str> {
    if icc.len() <= 128 || icc.len() > (1 << 28) {
        return Err("ICC profile has an invalid size");
    }
    let mut cmds = vec![0u8 /* no tag list */, 1 /* insert */];
    varint(&mut cmds, (icc.len() - 128) as u64);
    let mut enc = Vec::with_capacity(icc.len() + 16);
    varint(&mut enc, icc.len() as u64);
    varint(&mut enc, cmds.len() as u64);
    enc.extend_from_slice(&cmds);
    for i in 0..128 {
        enc.push(icc[i].wrapping_sub(predict(i, icc.len() as u32, icc)));
    }
    enc.extend_from_slice(&icc[128..]);

    let mut w = BitWriter::new();
    w.u64(enc.len() as u64);
    w.bool(false); // no LZ77
    w.bool(true); // simple context map...
    w.write(0, 2); // ...0 bits per entry: all 41 contexts share one code
    w.bool(true); // prefix codes (alphabet bits = 15)
    w.write(15, 4); // hybrid uint split exponent 15: every token below 32768 is its own value
    w.bool(true); // alphabet size 256 = 1 + 2^7 + 127
    w.write(7, 4);
    w.write(127, 7);
    w.write(0, 2); // complex prefix code, nothing skipped
    for sym in ORDER {
        if sym == 8 {
            w.write(0b0111, 4); // code length 8 gets a 1-bit code-length code (the only one)
        } else {
            w.write(0, 2);
        }
    }
    // With a single code-length symbol every length costs 0 bits: 256 lengths of 8 follow
    // implicitly, so symbol s has the 8-bit canonical code s, sent most significant bit first.
    for &b in &enc {
        w.write(u64::from(b.reverse_bits()), 8);
    }
    Ok(w)
}

/// The profile's data color space ("RGB ", "GRAY", "CMYK"...).
pub fn data_space(icc: &[u8]) -> Option<&[u8]> {
    icc.get(16..20)
}

pub fn looks_valid(icc: &[u8]) -> bool {
    icc.len() > 132 && icc.get(36..40) == Some(b"acsp")
}

/// The profile description ("Adobe RGB (1998)").
pub fn description(icc: &[u8]) -> Option<String> {
    let be32 = |o: usize| icc.get(o..o + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()) as usize);
    let n = be32(128)?.min(1000);
    for i in 0..n {
        let e = 132 + i * 12;
        if icc.get(e..e + 4)? != b"desc" {
            continue;
        }
        let (off, len) = (be32(e + 4)?, be32(e + 8)?);
        let tag = icc.get(off..off.checked_add(len)?)?;
        let s = match tag.get(0..4)? {
            b"desc" => {
                let n = u32::from_be_bytes(tag.get(8..12)?.try_into().ok()?) as usize;
                let raw = tag.get(12..12 + n.min(tag.len().saturating_sub(12)))?;
                String::from_utf8_lossy(raw).trim_end_matches('\0').to_string()
            }
            b"mluc" => {
                let (l, o) = (
                    u32::from_be_bytes(tag.get(20..24)?.try_into().ok()?) as usize,
                    u32::from_be_bytes(tag.get(24..28)?.try_into().ok()?) as usize,
                );
                let raw = tag.get(o..o + l)?;
                let u: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                String::from_utf16_lossy(&u).trim_end_matches('\0').to_string()
            }
            _ => return None,
        };
        let s = s.trim().to_string();
        return (!s.is_empty()).then_some(s);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicted_header_round_trips() {
        let mut icc = vec![0u8; 200];
        icc[0..4].copy_from_slice(&200u32.to_be_bytes());
        icc[36..40].copy_from_slice(b"acsp");
        icc[40..44].copy_from_slice(b"APPL");
        for i in 0..128 {
            let p = predict(i, 200, &icc);
            let e = icc[i].wrapping_sub(p);
            assert_eq!(e.wrapping_add(p), icc[i]);
        }
        assert_eq!(predict(41, 200, &icc), b'P');
        assert_eq!(predict(43, 200, &icc), b'L');
    }
}
