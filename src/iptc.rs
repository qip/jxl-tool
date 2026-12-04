//! IPTC (IIM) in source images. JPEG XL has no place for it: unless the same information is
//! already in the Exif or XMP (which JPEG XL keeps), it would be lost.

use base64::Engine as _;

#[cfg(test)]
use crate::imgmeta;
use crate::imgmeta::SourceMeta;

pub const NS_URI: &str = "https://jxl-tool.invalid/ns/iptc/1.0/";

#[derive(Debug, Clone)]
pub struct Dataset {
    pub record: u8,
    pub number: u8,
    pub value: Vec<u8>,
}

pub fn datasets(iim: &[u8]) -> Vec<Dataset> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 5 <= iim.len() && iim[i] == 0x1C {
        let (record, number) = (iim[i + 1], iim[i + 2]);
        let mut size = u16::from_be_bytes([iim[i + 3], iim[i + 4]]) as usize;
        let mut j = i + 5;
        if size & 0x8000 != 0 {
            // Extended dataset: the next (size & 0x7FFF) bytes hold the length.
            let n = size & 0x7FFF;
            if n == 0 || n > 8 || j + n > iim.len() {
                break;
            }
            size = iim[j..j + n].iter().fold(0usize, |a, &b| (a << 8) | b as usize);
            j += n;
        }
        let Some(v) = iim.get(j..j + size) else { break };
        out.push(Dataset { record, number, value: v.to_vec() });
        i = j + size;
    }
    out
}

pub fn name(record: u8, number: u8) -> String {
    if record != 2 {
        return format!("{record}:{number}");
    }
    let n = match number {
        5 => "ObjectName",
        7 => "EditStatus",
        10 => "Urgency",
        12 => "SubjectReference",
        15 => "Category",
        20 => "SupplementalCategories",
        22 => "FixtureIdentifier",
        25 => "Keywords",
        26 => "ContentLocationCode",
        27 => "ContentLocationName",
        30 => "ReleaseDate",
        35 => "ReleaseTime",
        37 => "ExpirationDate",
        38 => "ExpirationTime",
        40 => "SpecialInstructions",
        42 => "ActionAdvised",
        45 => "ReferenceService",
        47 => "ReferenceDate",
        50 => "ReferenceNumber",
        55 => "DateCreated",
        60 => "TimeCreated",
        62 => "DigitalCreationDate",
        63 => "DigitalCreationTime",
        65 => "OriginatingProgram",
        70 => "ProgramVersion",
        75 => "ObjectCycle",
        80 => "By-line",
        85 => "By-lineTitle",
        90 => "City",
        92 => "Sub-location",
        95 => "Province-State",
        100 => "Country-PrimaryLocationCode",
        101 => "Country-PrimaryLocationName",
        103 => "OriginalTransmissionReference",
        105 => "Headline",
        110 => "Credit",
        115 => "Source",
        116 => "CopyrightNotice",
        118 => "Contact",
        120 => "Caption-Abstract",
        121 => "LocalCaption",
        122 => "Writer-Editor",
        130 => "ImageType",
        131 => "ImageOrientation",
        135 => "LanguageIdentifier",
        _ => return format!("2:{number}"),
    };
    n.to_string()
}

#[derive(Debug, Clone)]
pub struct Report {
    /// The whole IIM block.
    pub iim: Vec<u8>,
    /// Datasets with information found in neither the Exif nor the XMP.
    pub missing: Vec<String>,
}

impl Report {
    pub fn summary(&self) -> String {
        let mut names = self.missing.clone();
        names.dedup();
        if names.len() > 6 {
            let more = names.len() - 5;
            names.truncate(5);
            names.push(format!("{more} more"));
        }
        names.join(", ")
    }
}

fn unescape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let Some(end) = rest.find(';').filter(|&e| e <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..end];
        let c = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            e if e.starts_with("#x") || e.starts_with("#X") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match c {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn text(v: &[u8], utf8: bool) -> String {
    let s = match std::str::from_utf8(v) {
        Ok(s) => s.to_string(),
        Err(_) if !utf8 => v.iter().map(|&b| b as char).collect(),
        Err(_) => String::from_utf8_lossy(v).into_owned(),
    };
    s.trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string()
}

/// Check a source's IPTC against its Exif and XMP. `None` when there's no IPTC.
pub fn check(m: &SourceMeta) -> Option<Report> {
    let iim = m.iptc.as_ref()?;
    let sets = datasets(iim);
    if sets.is_empty() {
        return None;
    }
    let exif = &m.exif_text;
    let xmp = m.xmp.as_deref().map(|x| unescape_xml(&String::from_utf8_lossy(x))).unwrap_or_default();
    // Exif dates: "YYYY:MM:DD HH:MM:SS" (DateTime, DateTimeOriginal, DateTimeDigitized).
    let exif_dates: Vec<&str> = exif.iter().filter(|(t, _)| matches!(*t, 0x0132 | 0x9003 | 0x9004)).map(|(_, s)| s.as_str()).collect();
    let utf8 = sets.iter().any(|d| d.record == 1 && d.number == 90 && d.value.windows(3).any(|w| w == b"\x1b%G"));
    let in_exif = |s: &str| exif.iter().any(|(_, e)| e.contains(s));
    let mut missing = Vec::new();
    for d in &sets {
        // Envelope record and the record version are structure, not information. Originating
        // Program and Program Version (2:65, 2:70) only name the software that wrote the
        // IPTC block itself (e.g. a batch tool stamping an otherwise empty block).
        if d.record != 2 || matches!(d.number, 0 | 65 | 70) {
            continue;
        }
        let v = text(&d.value, utf8);
        if v.is_empty() {
            continue;
        }
        let covered = match d.number {
            // Dates YYYYMMDD
            30 | 37 | 47 | 55 | 62 if v.len() == 8 && v.bytes().all(|b| b.is_ascii_digit()) => {
                let (y, mo, da) = (&v[0..4], &v[4..6], &v[6..8]);
                exif_dates.iter().any(|e| e.starts_with(&format!("{y}:{mo}:{da}"))) || xmp.contains(&format!("{y}-{mo}-{da}"))
            }
            // Times HHMMSS±HHMM
            35 | 38 | 60 | 63 if v.len() >= 6 && v[..6].bytes().all(|b| b.is_ascii_digit()) => {
                let (h, mi, s) = (&v[0..2], &v[2..4], &v[4..6]);
                let hms = format!("{h}:{mi}:{s}");
                exif_dates.iter().any(|e| e.contains(&format!(" {hms}")))
                    || xmp.contains(&format!("T{hms}"))
                    || (s == "00" && xmp.contains(&format!("T{h}:{mi}")))
            }
            _ => in_exif(&v) || xmp.contains(&v),
        };
        if !covered {
            missing.push(name(d.record, d.number));
        }
    }
    Some(Report { iim: iim.clone(), missing })
}

/// An `rdf:Description` holding the whole IPTC block (base64).
pub fn xmp_description(iim: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(iim);
    format!(
        "  <rdf:Description rdf:about=\"\" xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:jxliptc=\"{NS_URI}\">\n   <jxliptc:IIM>{b64}</jxliptc:IIM>\n  </rdf:Description>\n"
    )
}

/// The IPTC block stored by `xmp_description`, if the packet has one.
pub fn from_xmp(xmp: &str) -> Option<Vec<u8>> {
    let start = xmp.find("<jxliptc:IIM>")? + "<jxliptc:IIM>".len();
    let end = start + xmp[start..].find("</jxliptc:IIM>")?;
    base64::engine::general_purpose::STANDARD.decode(xmp[start..end].trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ds(rec: u8, num: u8, v: &[u8]) -> Vec<u8> {
        let mut o = vec![0x1C, rec, num];
        o.extend_from_slice(&(v.len() as u16).to_be_bytes());
        o.extend_from_slice(v);
        o
    }

    fn exif_with(tags: &[(u16, &str)]) -> Vec<u8> {
        // Little-endian TIFF with IFD0 holding ASCII tags (all values out of line).
        let mut b = b"II*\0\x08\0\0\0".to_vec();
        let n = tags.len();
        let data_start = 8 + 2 + n * 12 + 4;
        let mut data = Vec::new();
        b.extend_from_slice(&(n as u16).to_le_bytes());
        for (tag, s) in tags {
            let mut v = s.as_bytes().to_vec();
            v.push(0);
            b.extend_from_slice(&tag.to_le_bytes());
            b.extend_from_slice(&2u16.to_le_bytes());
            b.extend_from_slice(&(v.len() as u32).to_le_bytes());
            b.extend_from_slice(&((data_start + data.len()) as u32).to_le_bytes());
            data.extend_from_slice(&v);
        }
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&data);
        b
    }

    #[test]
    fn copy_of_exif_is_not_reported() {
        let mut iim = ds(1, 90, b"\x1b%G");
        iim.extend(ds(2, 0, &[0, 4]));
        iim.extend(ds(2, 55, b"20240102"));
        iim.extend(ds(2, 60, b"030405+0900"));
        iim.extend(ds(2, 80, b"Someone"));
        let m = SourceMeta {
            iptc: Some(iim.clone()),
            exif_text: imgmeta::exif_strings(&exif_with(&[(0x013B, "Someone"), (0x0132, "2024:01:02 03:04:05")])),
            ..Default::default()
        };
        let r = check(&m).unwrap();
        assert!(r.missing.is_empty(), "{:?}", r.missing);

        let mut iim2 = iim.clone();
        iim2.extend(ds(2, 90, "Zürich".as_bytes()));
        iim2.extend(ds(2, 25, b"cats"));
        let m2 = SourceMeta { iptc: Some(iim2.clone()), ..m.clone() };
        assert_eq!(check(&m2).unwrap().missing, vec!["City", "Keywords"]);

        // The same in XMP counts as kept.
        let xmp = "<x><photoshop:City>Z&#xFC;rich</photoshop:City><dc:subject><rdf:Bag><rdf:li>cats</rdf:li></rdf:Bag></dc:subject></x>";
        let m3 = SourceMeta { xmp: Some(xmp.as_bytes().to_vec()), ..m2 };
        assert!(check(&m3).unwrap().missing.is_empty());
        assert_eq!(from_xmp(&xmp_description(&iim2)).unwrap(), iim2);
    }

    #[test]
    fn program_stamp_alone_is_not_reported() {
        // What a batch tool leaves behind: character set + its own name, nothing else.
        let mut iim = ds(1, 90, b"\x1b%G");
        iim.extend(ds(2, 65, b"BatchInpaint\0"));
        iim.extend(ds(2, 70, b"1.0"));
        let m = SourceMeta { iptc: Some(iim), ..Default::default() };
        assert!(check(&m).unwrap().missing.is_empty());
    }
}
