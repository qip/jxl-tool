//! JPEG XL bit I/O: bits are packed least-significant first.

#[derive(Debug)]
pub struct Eof;

/// One choice of a `U32(d0, d1, d2, d3)` field: a constant, or `offset + u(bits)`.
#[derive(Clone, Copy)]
pub enum D {
    C(u32),
    B(u32, u32),
}

pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }

    /// Bits read so far.
    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn bits(&mut self, n: u32) -> Result<u64, Eof> {
        debug_assert!(n <= 64);
        if self.pos + n as usize > self.data.len() * 8 {
            return Err(Eof);
        }
        let mut v = 0u64;
        for i in 0..n as usize {
            let p = self.pos + i;
            v |= u64::from((self.data[p / 8] >> (p % 8)) & 1) << i;
        }
        self.pos += n as usize;
        Ok(v)
    }

    pub fn bool(&mut self) -> Result<bool, Eof> {
        Ok(self.bits(1)? == 1)
    }

    pub fn u32(&mut self, d: [D; 4]) -> Result<u32, Eof> {
        match d[self.bits(2)? as usize] {
            D::C(c) => Ok(c),
            D::B(off, n) => Ok(off.wrapping_add(self.bits(n)? as u32)),
        }
    }

    pub fn u64(&mut self) -> Result<u64, Eof> {
        Ok(match self.bits(2)? {
            0 => 0,
            1 => 1 + self.bits(4)?,
            2 => 17 + self.bits(8)?,
            _ => {
                let mut v = self.bits(12)?;
                let mut shift = 12;
                while self.bool()? {
                    if shift == 60 {
                        v |= self.bits(4)? << shift;
                        break;
                    }
                    v |= self.bits(8)? << shift;
                    shift += 8;
                }
                v
            }
        })
    }

    pub fn enumv(&mut self) -> Result<u32, Eof> {
        self.u32([D::C(0), D::C(1), D::B(2, 4), D::B(18, 6)])
    }

    pub fn skip(&mut self, n: u64) -> Result<(), Eof> {
        let end = (self.pos as u64).checked_add(n).ok_or(Eof)?;
        if end > self.data.len() as u64 * 8 {
            return Err(Eof);
        }
        self.pos = end as usize;
        Ok(())
    }
}

#[derive(Default)]
pub struct BitWriter {
    buf: Vec<u8>,
    nbits: usize,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.nbits
    }

    pub fn is_empty(&self) -> bool {
        self.nbits == 0
    }

    /// The bytes written so far (the last one may be partial).
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    pub fn write(&mut self, v: u64, n: u32) {
        for i in 0..n {
            if self.nbits % 8 == 0 {
                self.buf.push(0);
            }
            if (v >> i) & 1 == 1 {
                *self.buf.last_mut().unwrap() |= 1 << (self.nbits % 8);
            }
            self.nbits += 1;
        }
    }

    pub fn bool(&mut self, b: bool) {
        self.write(b as u64, 1);
    }

    /// Copy bits `from..to` of `src` verbatim.
    pub fn copy(&mut self, src: &[u8], from: usize, to: usize) {
        let mut p = from;
        while p < to {
            if self.nbits % 8 == 0 && p % 8 == 0 && to - p >= 8 {
                // Both aligned: whole bytes.
                let n = (to - p) / 8;
                self.buf.extend_from_slice(&src[p / 8..p / 8 + n]);
                self.nbits += n * 8;
                p += n * 8;
                continue;
            }
            self.write(u64::from((src[p / 8] >> (p % 8)) & 1), 1);
            p += 1;
        }
    }

    /// `U64` as JPEG XL codes it.
    pub fn u64(&mut self, v: u64) {
        if v == 0 {
            self.write(0, 2);
        } else if v <= 16 {
            self.write(1, 2);
            self.write(v - 1, 4);
        } else if v <= 272 {
            self.write(2, 2);
            self.write(v - 17, 8);
        } else {
            self.write(3, 2);
            self.write(v & 0xFFF, 12);
            let mut rest = v >> 12;
            let mut shift = 12;
            while rest != 0 {
                self.bool(true);
                if shift == 60 {
                    self.write(rest & 0xF, 4);
                    return;
                }
                self.write(rest & 0xFF, 8);
                rest >>= 8;
                shift += 8;
            }
            self.bool(false);
        }
    }

    pub fn enumv(&mut self, v: u32) {
        match v {
            0 => self.write(0, 2),
            1 => self.write(1, 2),
            2..=17 => {
                self.write(2, 2);
                self.write(u64::from(v - 2), 4);
            }
            _ => {
                self.write(3, 2);
                self.write(u64::from(v - 18), 6);
            }
        }
    }

    /// Zero bits up to the next byte boundary.
    pub fn pad(&mut self) {
        self.nbits = self.buf.len() * 8;
    }

    pub fn into_bytes(mut self) -> Vec<u8> {
        self.pad();
        self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut w = BitWriter::new();
        let vals = [0u64, 1, 16, 17, 272, 273, 4095, 4096, 1 << 20, u64::MAX >> 1, u64::MAX];
        for &v in &vals {
            w.u64(v);
        }
        for v in [0u32, 1, 2, 17, 18, 81] {
            w.enumv(v);
        }
        w.write(0b101, 3);
        let b = w.into_bytes();
        let mut r = BitReader::new(&b);
        for &v in &vals {
            assert_eq!(r.u64().unwrap(), v);
        }
        for v in [0u32, 1, 2, 17, 18, 81] {
            assert_eq!(r.enumv().unwrap(), v);
        }
        assert_eq!(r.bits(3).unwrap(), 0b101);
    }

    #[test]
    fn copy_unaligned() {
        let src = [0xA5u8, 0x3C, 0xFF, 0x01];
        let mut w = BitWriter::new();
        w.write(1, 3);
        w.copy(&src, 5, 29);
        let b = w.into_bytes();
        let mut r = BitReader::new(&b);
        assert_eq!(r.bits(3).unwrap(), 1);
        let mut s = BitReader::new(&src);
        s.skip(5).unwrap();
        assert_eq!(r.bits(24).unwrap(), s.bits(24).unwrap());
    }
}
