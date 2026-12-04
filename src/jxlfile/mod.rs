//! Reading and patching JPEG XL files: boxes, the codestream header's color encoding, and an
//! embedded ICC profile.

pub mod bits;
pub mod container;
pub mod header;
pub mod icc;

pub use container::{JxlBox, JxlFile};
use header::Color;

/// What `embed_icc` did.
#[derive(Debug, PartialEq, Eq)]
pub enum IccEmbed {
    Added,
    /// The codestream already carries an ICC profile (lossless and JPEG transcodes do).
    AlreadyIcc,
    /// The color encoding is sRGB: left as cjxl wrote it so every decoder shows it right.
    Srgb,
}

/// Put `icc` into the codestream header in place of the enum color encoding cjxl chose (lossy
/// encodes replace an ICC profile with the nearest enum). The frames are not touched.
pub fn embed_icc(file: &mut JxlFile, icc: &[u8]) -> Result<IccEmbed, String> {
    if !icc::looks_valid(icc) {
        return Err("the source ICC profile is not valid".into());
    }
    if file.has(b"jbrd") {
        return Ok(IccEmbed::AlreadyIcc); // JPEG transcodes keep the original profile themselves
    }
    if file.has(b"jxli") {
        return Err("the file has a frame index (its offsets would move)".into());
    }
    let cs = file.codestream()?;
    let layout = header::parse(&cs).map_err(|e| e.to_string())?;
    match &layout.color {
        Color::Icc { .. } => return Ok(IccEmbed::AlreadyIcc),
        c if c.is_srgb() => return Ok(IccEmbed::Srgb),
        Color::Enum { space, .. } => {
            let want: &[u8] = match *space {
                header::SPACE_RGB => b"RGB ",
                header::SPACE_GRAY => b"GRAY",
                _ => return Err(format!("unsupported color space ({})", layout.color.describe())),
            };
            if icc::data_space(icc) != Some(want) {
                return Err(format!(
                    "the profile is for {} data, the image is {}",
                    String::from_utf8_lossy(icc::data_space(icc).unwrap_or(b"?")).trim(),
                    String::from_utf8_lossy(want).trim()
                ));
            }
        }
    }
    let stream = icc::encode(icc)?;
    let (head, old_len) = header::with_icc(&cs, &layout, &stream).map_err(|e| e.to_string())?;
    drop(cs);
    file.replace_codestream_start(old_len, &head)?;
    Ok(IccEmbed::Added)
}

/// The color encoding stored in the codestream header.
pub fn color(file: &JxlFile) -> Result<Color, String> {
    Ok(layout(file)?.color)
}

pub fn layout(file: &JxlFile) -> Result<header::Layout, String> {
    let cs = file.codestream()?;
    header::parse(&cs).map_err(|e| e.to_string())
}

/// The XMP packet (plain or Brotli-compressed box).
pub fn xmp(file: &JxlFile) -> Option<Vec<u8>> {
    container::metadata(file, b"xml ")
}

/// Replace the XMP box (a compressed one becomes plain) or add one.
pub fn set_xmp(file: &mut JxlFile, xmp: Vec<u8>) {
    if let JxlFile::Boxes(boxes) = file {
        if let Some(b) = boxes.iter_mut().find(|b| &b.ty == b"xml " || (&b.ty == b"brob" && b.data.get(0..4) == Some(b"xml "))) {
            *b = JxlBox { ty: *b"xml ", data: xmp };
            return;
        }
    }
    file.add_box(JxlBox { ty: *b"xml ", data: xmp });
}

/// Turn Brotli-compressed metadata boxes (`brob`) into plain ones, which ExifTool and most
/// viewers can read. Returns the box types changed.
pub fn plain_metadata(file: &mut JxlFile) -> Result<Vec<String>, String> {
    let mut changed = Vec::new();
    if let JxlFile::Boxes(boxes) = file {
        for b in boxes.iter_mut().filter(|b| &b.ty == b"brob") {
            let (ty, data) = container::unbrob(b)?;
            changed.push(String::from_utf8_lossy(&ty).trim().to_string());
            *b = JxlBox { ty, data };
        }
    }
    Ok(changed)
}
