//! Format sniffing (by magic bytes, with the extension only as a hint) and format groups.

use serde::{Deserialize, Serialize};

/// Image formats the tool knows about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ImageKind {
    Jpeg,
    Png,
    Apng,
    Gif,
    Bmp,
    Tiff,
    WebpLossless,
    WebpLossy,
    WebpAnimated,
    Tga,
    Qoi,
    /// Binary PPM/PGM/PAM (P5/P6/P7): cjxl reads these directly.
    Pnm,
    /// ASCII PNM or PBM (P1-P4): decoded by the tool.
    PnmOther,
    Pfm,
    Jxl,
}

impl ImageKind {
    pub fn label(self) -> &'static str {
        match self {
            ImageKind::Jpeg => "JPEG",
            ImageKind::Png => "PNG",
            ImageKind::Apng => "APNG",
            ImageKind::Gif => "GIF",
            ImageKind::Bmp => "BMP",
            ImageKind::Tiff => "TIFF",
            ImageKind::WebpLossless => "WebP (lossless)",
            ImageKind::WebpLossy => "WebP (lossy)",
            ImageKind::WebpAnimated => "WebP (animated)",
            ImageKind::Tga => "TGA",
            ImageKind::Qoi => "QOI",
            ImageKind::Pnm => "PNM/PAM",
            ImageKind::PnmOther => "PNM (ascii/bitmap)",
            ImageKind::Pfm => "PFM",
            ImageKind::Jxl => "JPEG XL",
        }
    }

    /// Which cjxl option profile applies.
    pub fn group(self) -> Group {
        match self {
            ImageKind::Jpeg => Group::Jpeg,
            ImageKind::Gif | ImageKind::Apng | ImageKind::WebpAnimated => Group::Animated,
            _ => Group::Lossless,
        }
    }
}

/// Encoding profile groups (each has its own cjxl options).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
pub enum Group {
    Jpeg,
    Lossless,
    Animated,
}

impl Group {
    pub const ALL: [Group; 3] = [Group::Jpeg, Group::Lossless, Group::Animated];
    pub fn index(self) -> usize {
        self as usize
    }
    pub fn label(self) -> &'static str {
        match self {
            Group::Jpeg => "JPEG input",
            Group::Lossless => "Other still images",
            Group::Animated => "Animated (GIF/APNG)",
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Group::Jpeg => "jpeg",
            Group::Lossless => "lossless",
            Group::Animated => "animated",
        }
    }
    pub fn from_key(s: &str) -> Option<Group> {
        match s.to_ascii_lowercase().as_str() {
            "jpeg" | "jpg" => Some(Group::Jpeg),
            "lossless" | "still" | "png" | "other" => Some(Group::Lossless),
            "animated" | "anim" | "gif" => Some(Group::Animated),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ArchiveKind {
    Zip,
    SevenZ,
    Rar,
    Tar,
    TarGz,
    /// tar.xz / tar.zst / tar.bz2: read through bsdtar.
    TarOther,
}

impl ArchiveKind {
    pub fn label(self) -> &'static str {
        match self {
            ArchiveKind::Zip => "ZIP",
            ArchiveKind::SevenZ => "7z",
            ArchiveKind::Rar => "RAR",
            ArchiveKind::Tar => "TAR",
            ArchiveKind::TarGz => "TAR.GZ",
            ArchiveKind::TarOther => "TAR (compressed)",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sniffed {
    Image(ImageKind),
    Archive(ArchiveKind),
    Other,
}

fn ext_of(name: &str) -> String {
    let base = crate::util::lower_name(name);
    match base.rfind('.') {
        Some(i) => base[i + 1..].to_string(),
        None => String::new(),
    }
}

/// Archive kind implied by the file name alone (only these extensions are treated as archives, so
/// zip-based documents such as .docx/.epub/.jar are left alone).
pub fn archive_kind_from_name(name: &str) -> Option<ArchiveKind> {
    let base = crate::util::lower_name(name);
    if base.ends_with(".tar.gz") || base.ends_with(".tgz") || base.ends_with(".cbt.gz") {
        return Some(ArchiveKind::TarGz);
    }
    for suf in [".tar.xz", ".txz", ".tar.zst", ".tzst", ".tar.bz2", ".tbz2", ".tbz", ".tar.lzma"] {
        if base.ends_with(suf) {
            return Some(ArchiveKind::TarOther);
        }
    }
    match ext_of(name).as_str() {
        "zip" | "cbz" => Some(ArchiveKind::Zip),
        "7z" | "cb7" => Some(ArchiveKind::SevenZ),
        "rar" | "cbr" => Some(ArchiveKind::Rar),
        "tar" | "cbt" => Some(ArchiveKind::Tar),
        _ => None,
    }
}

/// Strip archive extensions (`a.tar.gz` -> `a`, `b.cbz` -> `b`).
pub fn archive_stem(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).to_string();
    let lower = base.to_lowercase();
    for suf in [
        ".tar.gz", ".cbt.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tar.lzma", ".tgz", ".txz", ".tzst", ".tbz2", ".tbz",
    ] {
        if lower.ends_with(suf) && base.len() > suf.len() {
            return base[..base.len() - suf.len()].to_string();
        }
    }
    // multi-volume: name.part1.rar -> name
    if lower.ends_with(".rar") {
        if let Some(i) = lower[..lower.len() - 4].rfind(".part") {
            let digits = &lower[i + 5..lower.len() - 4];
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                return base[..i].to_string();
            }
        }
    }
    match base.rfind('.') {
        Some(i) if i > 0 => base[..i].to_string(),
        _ => base,
    }
}

/// Is this a non-first volume of a multi-volume RAR set (`.part2.rar`, `.r00`, ...)?
pub fn is_continuation_volume(name: &str) -> bool {
    let lower = crate::util::lower_name(name);
    if lower.ends_with(".rar") {
        if let Some(i) = lower[..lower.len() - 4].rfind(".part") {
            let digits = &lower[i + 5..lower.len() - 4];
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                return digits.trim_start_matches('0') != "1";
            }
        }
        return false;
    }
    let ext = ext_of(&lower);
    ext.len() == 3 && ext.starts_with('r') && ext[1..].chars().all(|c| c.is_ascii_digit())
}

pub fn is_image_ext(ext: &str) -> bool {
    matches!(
        ext,
        "jpg" | "jpeg" | "jpe" | "jfif" | "png" | "apng" | "gif" | "bmp" | "dib" | "tif" | "tiff" | "webp" | "tga" | "icb"
            | "vda" | "vst" | "qoi" | "ppm" | "pgm" | "pbm" | "pnm" | "pam" | "pfm" | "jxl"
    )
}

/// Cheap classification from the name only (used when scanning big folders).
pub fn guess_from_name(name: &str) -> Sniffed {
    if let Some(a) = archive_kind_from_name(name) {
        return Sniffed::Archive(a);
    }
    let ext = ext_of(name);
    let k = match ext.as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => ImageKind::Jpeg,
        "png" => ImageKind::Png,
        "apng" => ImageKind::Apng,
        "gif" => ImageKind::Gif,
        "bmp" | "dib" => ImageKind::Bmp,
        "tif" | "tiff" => ImageKind::Tiff,
        "webp" => ImageKind::WebpLossless,
        "tga" | "icb" | "vda" | "vst" => ImageKind::Tga,
        "qoi" => ImageKind::Qoi,
        "ppm" | "pgm" | "pnm" | "pam" => ImageKind::Pnm,
        "pbm" => ImageKind::PnmOther,
        "pfm" => ImageKind::Pfm,
        "jxl" => ImageKind::Jxl,
        _ => return Sniffed::Other,
    };
    Sniffed::Image(k)
}

/// Classify by content. `head` may be the whole file or just its first few KiB.
pub fn sniff(name: &str, head: &[u8]) -> Sniffed {
    let ext = ext_of(name);
    if let Some(a) = sniff_archive(name, head) {
        return Sniffed::Archive(a);
    }
    if head.len() >= 3 && head[..3] == [0xFF, 0xD8, 0xFF] {
        return Sniffed::Image(ImageKind::Jpeg);
    }
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Sniffed::Image(if png_is_animated(head) { ImageKind::Apng } else { ImageKind::Png });
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Sniffed::Image(ImageKind::Gif);
    }
    if head.starts_with(&[0xFF, 0x0A]) || head.starts_with(b"\0\0\0\x0cJXL \r\n\x87\n") {
        return Sniffed::Image(ImageKind::Jxl);
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Sniffed::Image(webp_kind(head));
    }
    if head.starts_with(b"II*\0") || head.starts_with(b"MM\0*") || head.starts_with(b"II+\0") || head.starts_with(b"MM\0+")
    {
        return Sniffed::Image(ImageKind::Tiff);
    }
    if head.starts_with(b"qoif") {
        return Sniffed::Image(ImageKind::Qoi);
    }
    if head.len() >= 2 && head[0] == b'B' && head[1] == b'M' && matches!(ext.as_str(), "bmp" | "dib" | "") {
        return Sniffed::Image(ImageKind::Bmp);
    }
    if head.len() >= 3 && head[0] == b'P' && (head[2] as char).is_ascii_whitespace() {
        match head[1] {
            b'5' | b'6' | b'7' => return Sniffed::Image(ImageKind::Pnm),
            b'1' | b'2' | b'3' | b'4' => return Sniffed::Image(ImageKind::PnmOther),
            b'F' | b'f' => return Sniffed::Image(ImageKind::Pfm),
            _ => {}
        }
    }
    if head.len() >= 2 && head[0] == b'B' && head[1] == b'M' {
        return Sniffed::Image(ImageKind::Bmp);
    }
    // TGA has no magic: trust the extension.
    if matches!(ext.as_str(), "tga" | "icb" | "vda" | "vst") && head.len() >= 18 {
        return Sniffed::Image(ImageKind::Tga);
    }
    Sniffed::Other
}

fn sniff_archive(name: &str, head: &[u8]) -> Option<ArchiveKind> {
    let by_name = archive_kind_from_name(name)?;
    let magic_ok = match by_name {
        ArchiveKind::Zip => head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") || head.starts_with(b"PK\x07\x08"),
        ArchiveKind::SevenZ => head.starts_with(&[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C]),
        ArchiveKind::Rar => head.starts_with(b"Rar!\x1a\x07"),
        ArchiveKind::Tar => head.len() >= 262 && &head[257..262] == b"ustar" || head.len() >= 512,
        ArchiveKind::TarGz => head.starts_with(&[0x1f, 0x8b]),
        ArchiveKind::TarOther => {
            head.starts_with(&[0xFD, b'7', b'z', b'X', b'Z', 0])
                || head.starts_with(&[0x28, 0xB5, 0x2F, 0xFD])
                || head.starts_with(b"BZh")
                || head.starts_with(&[0x5D, 0, 0])
        }
    };
    if magic_ok {
        return Some(by_name);
    }
    // Mislabeled archives (e.g. a .cbr that is really a zip) are common with comics.
    if head.starts_with(b"PK\x03\x04") {
        return Some(ArchiveKind::Zip);
    }
    if head.starts_with(b"Rar!\x1a\x07") {
        return Some(ArchiveKind::Rar);
    }
    if head.starts_with(&[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C]) {
        return Some(ArchiveKind::SevenZ);
    }
    None
}

/// APNG has an `acTL` chunk before the first `IDAT`.
fn png_is_animated(data: &[u8]) -> bool {
    let mut i = 8;
    while i + 8 <= data.len() {
        let len = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        let ty = &data[i + 4..i + 8];
        if ty == b"acTL" {
            return true;
        }
        if ty == b"IDAT" {
            return false;
        }
        i = i.saturating_add(12 + len);
    }
    false
}

/// Inspect the RIFF chunks of a WebP file.
pub fn webp_kind(data: &[u8]) -> ImageKind {
    let mut i = 12;
    let mut animated = false;
    while i + 8 <= data.len() {
        let fourcc = &data[i..i + 4];
        let len = u32::from_le_bytes([data[i + 4], data[i + 5], data[i + 6], data[i + 7]]) as usize;
        match fourcc {
            b"VP8L" => return if animated { ImageKind::WebpAnimated } else { ImageKind::WebpLossless },
            b"VP8 " => return if animated { ImageKind::WebpAnimated } else { ImageKind::WebpLossy },
            b"ANIM" | b"ANMF" => return ImageKind::WebpAnimated,
            b"VP8X" => {
                if i + 9 <= data.len() && data[i + 8] & 0x02 != 0 {
                    animated = true;
                }
            }
            _ => {}
        }
        i = i.saturating_add(8 + len + (len & 1));
    }
    if animated { ImageKind::WebpAnimated } else { ImageKind::WebpLossy }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_names() {
        assert_eq!(archive_kind_from_name("a/b/Comic.CBR"), Some(ArchiveKind::Rar));
        assert_eq!(archive_kind_from_name("x.tar.gz"), Some(ArchiveKind::TarGz));
        assert_eq!(archive_kind_from_name("doc.docx"), None);
        assert_eq!(archive_stem("Vol 1.part01.rar"), "Vol 1");
        assert_eq!(archive_stem("a.tar.gz"), "a");
        assert_eq!(archive_stem("b.cbz"), "b");
        assert!(is_continuation_volume("x.part2.rar"));
        assert!(is_continuation_volume("x.part02.rar"));
        assert!(!is_continuation_volume("x.part1.rar"));
        assert!(!is_continuation_volume("x.part001.rar"));
        assert!(is_continuation_volume("x.r00"));
        assert!(!is_continuation_volume("x.rar"));
    }

    #[test]
    fn webp_detection() {
        let mut lossless = b"RIFF\0\0\0\0WEBPVP8L".to_vec();
        lossless.extend_from_slice(&[4, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(webp_kind(&lossless), ImageKind::WebpLossless);
        let mut lossy = b"RIFF\0\0\0\0WEBPVP8 ".to_vec();
        lossy.extend_from_slice(&[4, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(webp_kind(&lossy), ImageKind::WebpLossy);
        let mut anim = b"RIFF\0\0\0\0WEBPVP8X".to_vec();
        anim.extend_from_slice(&[10, 0, 0, 0, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        anim.extend_from_slice(b"ANIM\x06\0\0\0\0\0\0\0\0\0");
        assert_eq!(webp_kind(&anim), ImageKind::WebpAnimated);
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff("a.jpg", &[0xFF, 0xD8, 0xFF, 0xE0]), Sniffed::Image(ImageKind::Jpeg));
        assert_eq!(sniff("a.png", b"\x89PNG\r\n\x1a\n"), Sniffed::Image(ImageKind::Png));
        assert_eq!(sniff("a.cbr", b"PK\x03\x04rest"), Sniffed::Archive(ArchiveKind::Zip));
        assert_eq!(sniff("a.docx", b"PK\x03\x04rest"), Sniffed::Other);
        assert_eq!(sniff("a.pgm", b"P5\n1 1\n255\n\0"), Sniffed::Image(ImageKind::Pnm));
    }
}
