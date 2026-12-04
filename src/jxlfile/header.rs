//! The codestream headers (SizeHeader, ImageMetadata, transform data) — parsed just far enough
//! to find the color encoding and where the headers end, so the color encoding can be
//! replaced by an embedded ICC profile without touching the frames.

use super::bits::{BitReader, BitWriter, D, Eof};

/// Color encoding as stored in the header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Color {
    /// An ICC profile follows the headers.
    Icc { space: u32 },
    Enum { space: u32, white: u32, primaries: u32, tf: Tf, intent: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tf {
    Gamma(u32),
    Enum(u32),
}

pub const SPACE_RGB: u32 = 0;
pub const SPACE_GRAY: u32 = 1;
const SPACE_XYB: u32 = 2;
const WHITE_D65: u32 = 1;
const CUSTOM: u32 = 2;
const PRIMARIES_SRGB: u32 = 1;
const TF_SRGB: u32 = 13;

impl Color {
    /// sRGB (or its gray counterpart): what a plain decoder shows correctly without a profile.
    pub fn is_srgb(&self) -> bool {
        match self {
            Color::Enum { space: SPACE_RGB, white: WHITE_D65, primaries: PRIMARIES_SRGB, tf: Tf::Enum(TF_SRGB), .. } => true,
            Color::Enum { space: SPACE_GRAY, white: WHITE_D65, tf: Tf::Enum(TF_SRGB), .. } => true,
            _ => false,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Color::Icc { .. } => "ICC profile".into(),
            Color::Enum { space, white, primaries, tf, .. } => {
                let space = match *space {
                    SPACE_RGB => "RGB",
                    SPACE_GRAY => "gray",
                    SPACE_XYB => "XYB",
                    _ => "unknown",
                };
                let white = match *white {
                    1 => "D65",
                    2 => "custom white",
                    10 => "E",
                    11 => "DCI",
                    _ => "?",
                };
                let prim = match *primaries {
                    1 => "sRGB",
                    2 => "custom",
                    9 => "BT.2100",
                    11 => "P3",
                    _ => "?",
                };
                let tf = match tf {
                    Tf::Gamma(g) => format!("gamma {:.3}", 1e7 / f64::from(*g)),
                    Tf::Enum(1) => "BT.709".into(),
                    Tf::Enum(8) => "linear".into(),
                    Tf::Enum(13) => "sRGB".into(),
                    Tf::Enum(16) => "PQ".into(),
                    Tf::Enum(17) => "DCI".into(),
                    Tf::Enum(18) => "HLG".into(),
                    Tf::Enum(_) => "?".into(),
                };
                format!("{space} {white} {prim} primaries {tf}")
            }
        }
    }
}

#[derive(Debug)]
pub struct Layout {
    /// Bit position of ImageMetadata's `all_default` flag.
    pub metadata_start: usize,
    pub metadata_all_default: bool,
    /// Bit range of the ColorEncoding bundle (empty when the metadata is all default).
    pub color_bits: (usize, usize),
    pub color: Color,
    /// Bit position where the headers end (before an ICC stream, if any, and the byte padding).
    pub headers_end: usize,
    /// Stored image size (before orientation).
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum HeaderError {
    #[error("not a JPEG XL codestream")]
    Signature,
    #[error("codestream header is truncated")]
    Truncated,
    #[error("{0}")]
    Unsupported(&'static str),
}

impl From<Eof> for HeaderError {
    fn from(_: Eof) -> Self {
        HeaderError::Truncated
    }
}

type R<T> = Result<T, HeaderError>;

const SIZE_D: [D; 4] = [D::B(1, 9), D::B(1, 13), D::B(1, 18), D::B(1, 30)];

/// (width, height)
fn size_header(r: &mut BitReader) -> R<(u32, u32)> {
    let div8 = r.bool()?;
    let height = if div8 { 8 * (1 + r.bits(5)? as u32) } else { r.u32(SIZE_D)? };
    let ratio = r.bits(3)?;
    let h = u64::from(height);
    let width = match ratio {
        0 if div8 => 8 * (1 + r.bits(5)? as u32),
        0 => r.u32(SIZE_D)?,
        1 => height,
        2 => (h * 12 / 10) as u32,
        3 => (h * 4 / 3) as u32,
        4 => (h * 3 / 2) as u32,
        5 => (h * 16 / 9) as u32,
        6 => (h * 5 / 4) as u32,
        _ => (h * 2) as u32,
    };
    Ok((width, height))
}

fn bit_depth(r: &mut BitReader) -> R<()> {
    if r.bool()? {
        r.u32([D::C(32), D::C(16), D::C(24), D::B(1, 6)])?;
        r.bits(4)?;
    } else {
        r.u32([D::C(8), D::C(10), D::C(12), D::B(1, 6)])?;
    }
    Ok(())
}

fn extra_channel(r: &mut BitReader) -> R<()> {
    if r.bool()? {
        return Ok(()); // default alpha channel
    }
    let ty = r.enumv()?;
    bit_depth(r)?;
    r.u32([D::C(0), D::C(3), D::C(4), D::B(1, 3)])?; // dim_shift
    let name_len = r.u32([D::C(0), D::B(0, 4), D::B(16, 5), D::B(48, 10)])?;
    r.skip(u64::from(name_len) * 8)?;
    match ty {
        0 => {
            r.bool()?; // alpha_associated
        }
        2 => r.skip(4 * 16)?, // spot color rgb + solidity
        5 => {
            r.u32([D::C(1), D::B(0, 2), D::B(3, 4), D::B(19, 8)])?; // cfa channel
        }
        1 | 3 | 4 | 6 | 15 | 16 => {}
        _ => return Err(HeaderError::Unsupported("unknown extra channel type")),
    }
    Ok(())
}

fn customxy(r: &mut BitReader) -> R<()> {
    let d = [D::B(0, 19), D::B(524_288, 19), D::B(1_048_576, 20), D::B(2_097_152, 21)];
    r.u32(d)?;
    r.u32(d)?;
    Ok(())
}

fn color_encoding(r: &mut BitReader) -> R<Color> {
    if r.bool()? {
        return Ok(Color::Enum { space: SPACE_RGB, white: WHITE_D65, primaries: PRIMARIES_SRGB, tf: Tf::Enum(TF_SRGB), intent: 1 });
    }
    let want_icc = r.bool()?;
    let space = r.enumv()?;
    if want_icc {
        return Ok(Color::Icc { space });
    }
    let mut white = WHITE_D65;
    if space != SPACE_XYB {
        white = r.enumv()?;
        if white == CUSTOM {
            customxy(r)?;
        }
    }
    let mut primaries = PRIMARIES_SRGB;
    if space != SPACE_XYB && space != SPACE_GRAY {
        primaries = r.enumv()?;
        if primaries == CUSTOM {
            customxy(r)?;
            customxy(r)?;
            customxy(r)?;
        }
    }
    let tf = if r.bool()? { Tf::Gamma(r.bits(24)? as u32) } else { Tf::Enum(r.enumv()?) };
    let intent = r.enumv()?;
    Ok(Color::Enum { space, white, primaries, tf, intent })
}

fn extensions(r: &mut BitReader) -> R<()> {
    let mask = r.u64()?;
    let mut total = 0u64;
    for i in 0..64 {
        if mask >> i & 1 == 1 {
            total = total.saturating_add(r.u64()?);
        }
    }
    r.skip(total)?;
    Ok(())
}

/// Parse the headers of a codestream (starting with `FF 0A`).
pub fn parse(cs: &[u8]) -> R<Layout> {
    let mut r = BitReader::new(cs);
    if r.bits(16).map_err(|_| HeaderError::Signature)? != 0x0AFF {
        return Err(HeaderError::Signature);
    }
    let (width, height) = size_header(&mut r)?;
    let metadata_start = r.pos();
    let all_default = r.bool()?;
    let mut color = Color::Enum { space: SPACE_RGB, white: WHITE_D65, primaries: PRIMARIES_SRGB, tf: Tf::Enum(TF_SRGB), intent: 1 };
    let mut color_bits = (r.pos(), r.pos());
    let mut xyb = true;
    if !all_default {
        let extra_fields = r.bool()?;
        if extra_fields {
            r.bits(3)?; // orientation
            if r.bool()? {
                size_header(&mut r)?; // intrinsic size
            }
            if r.bool()? {
                return Err(HeaderError::Unsupported("image has a preview frame"));
            }
            if r.bool()? {
                r.u32([D::C(100), D::C(1000), D::B(1, 10), D::B(1, 30)])?;
                r.u32([D::C(1), D::C(1001), D::B(1, 8), D::B(1, 10)])?;
                r.u32([D::C(0), D::B(0, 3), D::B(0, 16), D::B(0, 32)])?;
                r.bool()?; // have_timecodes
            }
        }
        bit_depth(&mut r)?;
        r.bool()?; // modular_16bit_buffers
        let num_extra = r.u32([D::C(0), D::C(1), D::B(2, 4), D::B(1, 12)])?;
        if num_extra > 256 {
            return Err(HeaderError::Unsupported("too many extra channels"));
        }
        for _ in 0..num_extra {
            extra_channel(&mut r)?;
        }
        xyb = r.bool()?;
        let start = r.pos();
        color = color_encoding(&mut r)?;
        color_bits = (start, r.pos());
        if extra_fields && !r.bool()? {
            // tone mapping, not all default: intensity_target, min_nits, relative, linear_below
            r.skip(16 + 16 + 1 + 16)?;
        }
        extensions(&mut r)?;
    }
    // Transform data (CustomTransformData).
    if !r.bool()? {
        if xyb && !r.bool()? {
            r.skip(16 * 16)?; // opsin inverse matrix: 9 + 3 + 3 + 1 F16
        }
        let cw = r.bits(3)?;
        let mut n = 0;
        if cw & 1 != 0 {
            n += 15;
        }
        if cw & 2 != 0 {
            n += 55;
        }
        if cw & 4 != 0 {
            n += 210;
        }
        r.skip(n * 16)?;
    }
    Ok(Layout { metadata_start, metadata_all_default: all_default, color_bits, color, headers_end: r.pos(), width, height })
}

/// The headers rewritten to say "ICC profile follows", with `icc_stream` (an encoded ICC, see
/// `icc::encode`) appended and padded to a byte. Returns the new header bytes and how many bytes
/// of the old codestream they replace.
pub fn with_icc(cs: &[u8], layout: &Layout, icc_stream: &BitWriter) -> R<(Vec<u8>, usize)> {
    let Color::Enum { space, .. } = layout.color else {
        return Err(HeaderError::Unsupported("codestream already has an ICC profile"));
    };
    if layout.metadata_all_default {
        // All-default metadata means sRGB; callers keep that as it is.
        return Err(HeaderError::Unsupported("all-default metadata"));
    }
    let old_len = layout.headers_end.div_ceil(8);
    // The padding after the headers must be zero (it is in a valid file); check it so a
    // misparse can't silently produce garbage.
    let mut pad = BitReader::new(cs);
    pad.skip(layout.headers_end as u64)?;
    if pad.bits((old_len * 8 - layout.headers_end) as u32)? != 0 {
        return Err(HeaderError::Unsupported("header padding is not zero (unexpected layout)"));
    }
    let mut w = BitWriter::new();
    w.copy(cs, 0, layout.color_bits.0);
    w.bool(false); // all_default
    w.bool(true); // want_icc
    w.enumv(space);
    w.copy(cs, layout.color_bits.1, layout.headers_end);
    w.copy(icc_stream.as_bytes(), 0, icc_stream.len());
    Ok((w.into_bytes(), old_len))
}
