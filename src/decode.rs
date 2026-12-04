//! Preparing the bytes that go into cjxl's stdin.
//!
//! cjxl reads JPEG/PNG/APNG/GIF/PNM/PAM/PFM itself. Everything else is decoded here (in memory)
//! and handed over as PAM, or as a quickly-compressed PNG when ICC/EXIF/XMP must travel along.

use std::borrow::Cow;
use std::io::{Cursor, Write};

use image::{DynamicImage, ImageDecoder};

use crate::config::PngTextPolicy;
use crate::formats::ImageKind;

#[derive(Debug)]
pub enum Prepared<'a> {
    /// Feed these bytes to cjxl.
    Ready { data: Cow<'a, [u8]>, note: Option<String>, decoded: Option<DynamicImage> },
    /// Not converted (the original stays as it is).
    Skip(String),
}

pub fn prepare<'a>(kind: ImageKind, bytes: &'a [u8], png_text: PngTextPolicy) -> Prepared<'a> {
    match kind {
        ImageKind::Jpeg | ImageKind::Gif | ImageKind::Pnm | ImageKind::Pfm => {
            Prepared::Ready { data: Cow::Borrowed(bytes), note: None, decoded: None }
        }
        ImageKind::Png | ImageKind::Apng => prepare_png(bytes, png_text),
        ImageKind::Jxl => Prepared::Skip("already JPEG XL".into()),
        ImageKind::WebpLossy => Prepared::Skip("lossy WebP (re-encoding it losslessly would grow it)".into()),
        ImageKind::WebpAnimated => Prepared::Skip("animated WebP is not supported".into()),
        ImageKind::Bmp | ImageKind::Tga | ImageKind::Qoi | ImageKind::PnmOther | ImageKind::Tiff | ImageKind::WebpLossless => {
            match decode_other(kind, bytes) {
                Ok(p) => p,
                Err(e) => Prepared::Skip(e),
            }
        }
    }
}

fn prepare_png(bytes: &[u8], policy: PngTextPolicy) -> Prepared<'_> {
    let dropped = crate::pngtext::droppable_text(bytes);
    if dropped.is_empty() {
        return Prepared::Ready { data: Cow::Borrowed(bytes), note: None, decoded: None };
    }
    let keys: Vec<_> = dropped.iter().map(|t| t.keyword.clone()).collect();
    match policy {
        PngTextPolicy::Xmp => match crate::pngtext::carry_text_into_xmp(bytes) {
            Some(v) => Prepared::Ready {
                data: Cow::Owned(v),
                note: Some(format!("PNG text moved into XMP: {}", keys.join(", "))),
                decoded: None,
            },
            None => Prepared::Ready { data: Cow::Borrowed(bytes), note: None, decoded: None },
        },
        PngTextPolicy::Drop => Prepared::Ready {
            data: Cow::Borrowed(bytes),
            note: Some(format!("PNG text dropped by cjxl: {}", keys.join(", "))),
            decoded: None,
        },
        PngTextPolicy::Skip => Prepared::Skip(format!("PNG has text chunks cjxl would drop: {}", keys.join(", "))),
    }
}

fn image_format(kind: ImageKind) -> image::ImageFormat {
    match kind {
        ImageKind::Bmp => image::ImageFormat::Bmp,
        ImageKind::Tga => image::ImageFormat::Tga,
        ImageKind::Qoi => image::ImageFormat::Qoi,
        ImageKind::PnmOther => image::ImageFormat::Pnm,
        ImageKind::Tiff => image::ImageFormat::Tiff,
        ImageKind::WebpLossless => image::ImageFormat::WebP,
        _ => image::ImageFormat::Png,
    }
}

struct Meta {
    icc: Option<Vec<u8>>,
    exif: Option<Vec<u8>>,
    xmp: Option<Vec<u8>>,
}

fn tiff_page_count(bytes: &[u8]) -> Result<usize, String> {
    let mut dec = tiff::decoder::Decoder::new(Cursor::new(bytes)).map_err(|e| format!("TIFF: {e}"))?;
    let mut n = 1;
    while dec.more_images() {
        dec.next_image().map_err(|e| format!("TIFF: {e}"))?;
        n += 1;
        if n > 1 {
            break;
        }
    }
    Ok(n)
}

fn decode_other(kind: ImageKind, bytes: &[u8]) -> Result<Prepared<'static>, String> {
    if kind == ImageKind::Tiff && tiff_page_count(bytes)? > 1 {
        return Err("multi-page TIFF (only single images are converted)".into());
    }
    let reader = image::ImageReader::with_format(Cursor::new(bytes), image_format(kind));
    let mut dec = reader.into_decoder().map_err(|e| format!("decode: {e}"))?;
    let meta = Meta {
        icc: dec.icc_profile().ok().flatten(),
        exif: dec.exif_metadata().ok().flatten().map(normalize_exif),
        xmp: dec.xmp_metadata().ok().flatten(),
    };
    let img = DynamicImage::from_decoder(dec).map_err(|e| format!("decode: {e}"))?;
    let has_meta = meta.icc.is_some() || meta.exif.is_some() || meta.xmp.is_some();
    let data = if has_meta { to_png(&img, &meta)? } else { to_netpbm(&img)? };
    let note = has_meta.then(|| {
        let mut parts = Vec::new();
        if meta.icc.is_some() {
            parts.push("ICC");
        }
        if meta.exif.is_some() {
            parts.push("EXIF");
        }
        if meta.xmp.is_some() {
            parts.push("XMP");
        }
        format!("carried {}", parts.join("+"))
    });
    Ok(Prepared::Ready { data: Cow::Owned(data), note, decoded: Some(img) })
}

/// Strip an `Exif\0\0` prefix (seen in WebP/JPEG APP1 payloads); cjxl wants raw TIFF data.
fn normalize_exif(mut e: Vec<u8>) -> Vec<u8> {
    if e.starts_with(b"Exif\0\0") {
        e.drain(..6);
    }
    e
}

/// Binary PAM/PFM for cjxl (no compression, keeps 16-bit and float).
pub fn to_netpbm(img: &DynamicImage) -> Result<Vec<u8>, String> {
    let (w, h) = (img.width(), img.height());
    let pam = |depth: u32, maxval: u32, tupl: &str, data: &[u8]| {
        let mut v = format!("P7\nWIDTH {w}\nHEIGHT {h}\nDEPTH {depth}\nMAXVAL {maxval}\nTUPLTYPE {tupl}\nENDHDR\n").into_bytes();
        v.extend_from_slice(data);
        v
    };
    let be16 = |s: &[u16]| s.iter().flat_map(|v| v.to_be_bytes()).collect::<Vec<u8>>();
    Ok(match img {
        DynamicImage::ImageLuma8(b) => pam(1, 255, "GRAYSCALE", b.as_raw()),
        DynamicImage::ImageLumaA8(b) => pam(2, 255, "GRAYSCALE_ALPHA", b.as_raw()),
        DynamicImage::ImageRgb8(b) => pam(3, 255, "RGB", b.as_raw()),
        DynamicImage::ImageRgba8(b) => pam(4, 255, "RGB_ALPHA", b.as_raw()),
        DynamicImage::ImageLuma16(b) => pam(1, 65535, "GRAYSCALE", &be16(b.as_raw())),
        DynamicImage::ImageLumaA16(b) => pam(2, 65535, "GRAYSCALE_ALPHA", &be16(b.as_raw())),
        DynamicImage::ImageRgb16(b) => pam(3, 65535, "RGB", &be16(b.as_raw())),
        DynamicImage::ImageRgba16(b) => pam(4, 65535, "RGB_ALPHA", &be16(b.as_raw())),
        DynamicImage::ImageRgb32F(b) => {
            // PFM: bottom-to-top rows, little endian (negative scale).
            let mut v = format!("PF\n{w} {h}\n-1.0\n").into_bytes();
            let raw = b.as_raw();
            let row = (w * 3) as usize;
            for y in (0..h as usize).rev() {
                for f in &raw[y * row..(y + 1) * row] {
                    v.extend_from_slice(&f.to_le_bytes());
                }
            }
            v
        }
        DynamicImage::ImageRgba32F(_) => return Err("floating point images with alpha are not supported".into()),
        other => pam(4, 255, "RGB_ALPHA", other.to_rgba8().as_raw()),
    })
}

/// PNG with iCCP / eXIf / XMP iTXt chunks so cjxl picks the metadata up.
fn to_png(img: &DynamicImage, meta: &Meta) -> Result<Vec<u8>, String> {
    let (color, depth, data): (png::ColorType, png::BitDepth, Cow<[u8]>) = match img {
        DynamicImage::ImageLuma8(b) => (png::ColorType::Grayscale, png::BitDepth::Eight, Cow::Borrowed(b.as_raw())),
        DynamicImage::ImageLumaA8(b) => (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight, Cow::Borrowed(b.as_raw())),
        DynamicImage::ImageRgb8(b) => (png::ColorType::Rgb, png::BitDepth::Eight, Cow::Borrowed(b.as_raw())),
        DynamicImage::ImageRgba8(b) => (png::ColorType::Rgba, png::BitDepth::Eight, Cow::Borrowed(b.as_raw())),
        DynamicImage::ImageLuma16(b) => (png::ColorType::Grayscale, png::BitDepth::Sixteen, Cow::Owned(be16(b.as_raw()))),
        DynamicImage::ImageLumaA16(b) => (png::ColorType::GrayscaleAlpha, png::BitDepth::Sixteen, Cow::Owned(be16(b.as_raw()))),
        DynamicImage::ImageRgb16(b) => (png::ColorType::Rgb, png::BitDepth::Sixteen, Cow::Owned(be16(b.as_raw()))),
        DynamicImage::ImageRgba16(b) => (png::ColorType::Rgba, png::BitDepth::Sixteen, Cow::Owned(be16(b.as_raw()))),
        DynamicImage::ImageRgb32F(_) | DynamicImage::ImageRgba32F(_) => {
            // PNG can't carry float; keep the pixels exact via PFM and accept metadata loss.
            return to_netpbm(img);
        }
        other => (png::ColorType::Rgba, png::BitDepth::Eight, Cow::Owned(other.to_rgba8().into_raw())),
    };
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, img.width(), img.height());
        enc.set_color(color);
        enc.set_depth(depth);
        enc.set_compression(png::Compression::Fastest);
        let mut w = enc.write_header().map_err(|e| format!("png: {e}"))?;
        if let Some(icc) = &meta.icc {
            let mut chunk = b"ICC Profile\0\0".to_vec();
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            z.write_all(icc).map_err(|e| e.to_string())?;
            chunk.extend(z.finish().map_err(|e| e.to_string())?);
            w.write_chunk(png::chunk::ChunkType(*b"iCCP"), &chunk).map_err(|e| format!("png: {e}"))?;
        }
        if let Some(exif) = &meta.exif {
            w.write_chunk(png::chunk::ChunkType(*b"eXIf"), exif).map_err(|e| format!("png: {e}"))?;
        }
        if let Some(xmp) = &meta.xmp {
            let c = crate::pngtext::xmp_itxt(&String::from_utf8_lossy(xmp));
            // xmp_itxt returns a full chunk (len+type+data+crc); write only its data part.
            let data_part = &c[8..c.len() - 4];
            w.write_chunk(png::chunk::ChunkType(*b"iTXt"), data_part).map_err(|e| format!("png: {e}"))?;
        }
        w.write_image_data(&data).map_err(|e| format!("png: {e}"))?;
        w.finish().map_err(|e| format!("png: {e}"))?;
    }
    Ok(out)
}

fn be16(s: &[u16]) -> Vec<u8> {
    s.iter().flat_map(|v| v.to_be_bytes()).collect()
}

/// Image dimensions from the header only (cheap).
pub fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    image::ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?.into_dimensions().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bmp_to_pam() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_fn(3, 2, |x, y| image::Rgb([x as u8, y as u8, 7])));
        let mut bmp = Vec::new();
        img.write_to(&mut Cursor::new(&mut bmp), image::ImageFormat::Bmp).unwrap();
        match prepare(ImageKind::Bmp, &bmp, PngTextPolicy::Xmp) {
            Prepared::Ready { data, .. } => {
                assert!(data.starts_with(b"P7\nWIDTH 3\nHEIGHT 2\nDEPTH 3"));
                assert_eq!(data.len(), "P7\nWIDTH 3\nHEIGHT 2\nDEPTH 3\nMAXVAL 255\nTUPLTYPE RGB\nENDHDR\n".len() + 18);
            }
            Prepared::Skip(s) => panic!("{s}"),
        }
    }

    #[test]
    fn lossy_webp_skipped() {
        assert!(matches!(prepare(ImageKind::WebpLossy, b"", PngTextPolicy::Xmp), Prepared::Skip(_)));
    }
}
