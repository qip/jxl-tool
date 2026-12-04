//! JPEG XL files as a list of boxes (or a bare codestream).

use std::borrow::Cow;
use std::io::Read;

pub const SIGNATURE_BOX: &[u8] = &[0, 0, 0, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A];

#[derive(Clone, Debug)]
pub struct JxlBox {
    pub ty: [u8; 4],
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub enum JxlFile {
    Bare(Vec<u8>),
    Boxes(Vec<JxlBox>),
}

pub fn parse(b: &[u8]) -> Result<JxlFile, String> {
    if b.starts_with(&[0xFF, 0x0A]) {
        return Ok(JxlFile::Bare(b.to_vec()));
    }
    if !b.starts_with(SIGNATURE_BOX) {
        return Err("not a JPEG XL file".into());
    }
    let mut boxes = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        let hdr = b.get(i..i + 8).ok_or("truncated box header")?;
        let mut size = u64::from(u32::from_be_bytes(hdr[0..4].try_into().unwrap()));
        let ty: [u8; 4] = hdr[4..8].try_into().unwrap();
        let mut head = 8u64;
        if size == 1 {
            size = u64::from_be_bytes(b.get(i + 8..i + 16).ok_or("truncated box header")?.try_into().unwrap());
            head = 16;
        } else if size == 0 {
            size = (b.len() - i) as u64;
        }
        if size < head || i as u64 + size > b.len() as u64 {
            return Err(format!("box '{}' has an invalid size", String::from_utf8_lossy(&ty)));
        }
        let (s, e) = (i + head as usize, i + size as usize);
        boxes.push(JxlBox { ty, data: b[s..e].to_vec() });
        i = e;
    }
    Ok(JxlFile::Boxes(boxes))
}

impl JxlFile {
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            JxlFile::Bare(cs) => cs.clone(),
            JxlFile::Boxes(boxes) => {
                let mut out = Vec::with_capacity(boxes.iter().map(|b| b.data.len() + 16).sum());
                for b in boxes {
                    let size = b.data.len() as u64 + 8;
                    if size <= u64::from(u32::MAX) {
                        out.extend_from_slice(&(size as u32).to_be_bytes());
                        out.extend_from_slice(&b.ty);
                    } else {
                        out.extend_from_slice(&1u32.to_be_bytes());
                        out.extend_from_slice(&b.ty);
                        out.extend_from_slice(&(size + 8).to_be_bytes());
                    }
                    out.extend_from_slice(&b.data);
                }
                out
            }
        }
    }

    pub fn boxes(&self) -> &[JxlBox] {
        match self {
            JxlFile::Bare(_) => &[],
            JxlFile::Boxes(b) => b,
        }
    }

    pub fn has(&self, ty: &[u8; 4]) -> bool {
        self.boxes().iter().any(|b| &b.ty == ty)
    }

    /// The whole codestream (joined from `jxlp` parts if split).
    pub fn codestream(&self) -> Result<Cow<'_, [u8]>, String> {
        match self {
            JxlFile::Bare(cs) => Ok(Cow::Borrowed(cs)),
            JxlFile::Boxes(boxes) => {
                if let Some(c) = boxes.iter().find(|b| &b.ty == b"jxlc") {
                    return Ok(Cow::Borrowed(&c.data));
                }
                let mut cs = Vec::new();
                for b in boxes.iter().filter(|b| &b.ty == b"jxlp") {
                    cs.extend_from_slice(b.data.get(4..).ok_or("truncated jxlp box")?);
                }
                if cs.is_empty() {
                    return Err("no codestream box".into());
                }
                Ok(Cow::Owned(cs))
            }
        }
    }

    /// Replace the first `old_len` bytes of the codestream with `head`.
    pub fn replace_codestream_start(&mut self, old_len: usize, head: &[u8]) -> Result<(), String> {
        match self {
            JxlFile::Bare(cs) => {
                cs.splice(..old_len, head.iter().copied());
                Ok(())
            }
            JxlFile::Boxes(boxes) => {
                let first = boxes.iter().position(|b| &b.ty == b"jxlc" || &b.ty == b"jxlp").ok_or("no codestream box")?;
                let b = &mut boxes[first];
                if &b.ty == b"jxlc" {
                    b.data.splice(..old_len, head.iter().copied());
                    return Ok(());
                }
                if b.data.len() >= 4 + old_len {
                    b.data.splice(4..4 + old_len, head.iter().copied());
                    return Ok(());
                }
                // The headers span several parts (unusual): join everything into one jxlc.
                let cs = self.codestream()?.into_owned();
                let JxlFile::Boxes(boxes) = self else { unreachable!() };
                let mut joined = head.to_vec();
                joined.extend_from_slice(&cs[old_len..]);
                boxes[first] = JxlBox { ty: *b"jxlc", data: joined };
                boxes.retain(|b| &b.ty != b"jxlp");
                Ok(())
            }
        }
    }

    /// Insert a metadata box (turning a bare codestream into a container first).
    pub fn add_box(&mut self, b: JxlBox) {
        if let JxlFile::Bare(cs) = self {
            let cs = std::mem::take(cs);
            *self = JxlFile::Boxes(vec![
                JxlBox { ty: *b"JXL ", data: vec![0x0D, 0x0A, 0x87, 0x0A] },
                JxlBox { ty: *b"ftyp", data: b"jxl \0\0\0\0jxl ".to_vec() },
                JxlBox { ty: *b"jxlc", data: cs },
            ]);
        }
        let JxlFile::Boxes(boxes) = self else { unreachable!() };
        // Next to the other metadata boxes, else just before the codestream.
        let at = boxes
            .iter()
            .rposition(|x| matches!(&x.ty, b"Exif" | b"xml " | b"jumb" | b"brob"))
            .map(|p| p + 1)
            .or_else(|| boxes.iter().position(|x| &x.ty == b"jxlc" || &x.ty == b"jxlp"))
            .unwrap_or(boxes.len());
        boxes.insert(at, b);
    }
}

/// A `brob` box's real type and decompressed content.
pub fn unbrob(b: &JxlBox) -> Result<([u8; 4], Vec<u8>), String> {
    let ty: [u8; 4] = b.data.get(0..4).ok_or("empty brob box")?.try_into().unwrap();
    let mut out = Vec::new();
    brotli::Decompressor::new(&b.data[4..], 1 << 16).read_to_end(&mut out).map_err(|e| format!("brob {}: {e}", String::from_utf8_lossy(&ty)))?;
    Ok((ty, out))
}

/// The content of the first box of type `ty`, plain or Brotli-compressed.
pub fn metadata(f: &JxlFile, ty: &[u8; 4]) -> Option<Vec<u8>> {
    for b in f.boxes() {
        if &b.ty == ty {
            return Some(b.data.clone());
        }
        if &b.ty == b"brob" && b.data.get(0..4) == Some(&ty[..]) {
            return unbrob(b).ok().map(|(_, d)| d);
        }
    }
    None
}
