//! Per-image pipeline shared by the engine and the probe: sniff → prepare → cjxl → size check → verify.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::cjxlopts;
use crate::config::{OriginalsPolicy, Settings};
use crate::decode::{self, Prepared};
use crate::formats::{Group, ImageKind, Sniffed, sniff};
use crate::jxlfile::{self, IccEmbed};
use crate::{imgmeta, iptc};
use crate::process::{ProcError, ProcRegistry};
use crate::tools::Tools;
use crate::verify::{self, Verifier};

pub struct Params<'a> {
    pub settings: &'a Settings,
    pub tools: &'a Tools,
    pub proc: &'a ProcRegistry,
    pub job: u64,
    pub cancel: &'a AtomicBool,
    /// Names the file in crash messages (e.g. `archive.zip :: page01.png`).
    pub label: &'a str,
    /// cjxl `--num_threads` for this file.
    pub threads: i32,
    /// Verify before accepting (lossless modes only).
    pub verify: bool,
    /// Keep the original when the saving is below this percentage (None = always accept).
    pub min_saving_pct: Option<f64>,
}

#[derive(Debug)]
pub enum Outcome {
    /// `warn`: something the output can't carry (logged as a warning).
    /// `warn`: metadata the output can't carry; `lost`: some of it can't be got back from the
    /// output either (the original is then kept). A lossless JPEG transcode's IPTC, for one, is
    /// a warning but comes back with the JPEG.
    Converted { jxl: Vec<u8>, kind: ImageKind, secs: f64, note: Option<String>, warn: Option<String>, lost: bool, verified: bool },
    /// The original stays (not an image, disabled format, skipped, larger output...).
    Keep { kind: Option<ImageKind>, reason: String, secs: f64, jxl_len: Option<u64> },
    Failed { kind: Option<ImageKind>, reason: String },
    Canceled,
}

impl Outcome {
    pub fn kind(&self) -> Option<ImageKind> {
        match self {
            Outcome::Converted { kind, .. } => Some(*kind),
            Outcome::Keep { kind, .. } | Outcome::Failed { kind, .. } => *kind,
            Outcome::Canceled => None,
        }
    }
}

/// Whether removing originals should be preceded by verification for these settings.
pub fn wants_verify(settings: &Settings) -> bool {
    settings.originals.verify && settings.originals.policy != OriginalsPolicy::Keep
}

pub fn convert(p: &Params<'_>, name: &str, bytes: &[u8]) -> Outcome {
    let kind = match sniff(name, bytes) {
        Sniffed::Image(k) => k,
        _ => return Outcome::Keep { kind: None, reason: "not an image".into(), secs: 0.0, jxl_len: None },
    };
    if !p.settings.formats.enabled(kind) {
        let reason = match kind {
            ImageKind::Jxl => "already JPEG XL".to_string(),
            ImageKind::WebpLossy => "lossy WebP is not converted".to_string(),
            ImageKind::WebpAnimated => "animated WebP is not supported".to_string(),
            k => format!("{} conversion is disabled", k.label()),
        };
        return Outcome::Keep { kind: Some(kind), reason, secs: 0.0, jxl_len: None };
    }
    let Some(cjxl) = p.tools.cjxl.path.as_deref() else {
        return Outcome::Failed { kind: Some(kind), reason: "cjxl not found".into() };
    };
    let (data, note, decoded) = match decode::prepare(kind, bytes, p.settings.output.png_text) {
        Prepared::Ready { data, note, decoded } => (data, note, decoded),
        Prepared::Skip(reason) => return Outcome::Keep { kind: Some(kind), reason, secs: 0.0, jxl_len: None },
    };
    let group = kind.group();
    let set = p.settings.profiles.get(group);
    let args_tail = cjxlopts::build_args(set, &p.tools.caps, p.threads);
    let mut args = vec!["-".to_string(), "-".to_string()];
    args.extend(args_tail);
    let t0 = Instant::now();
    let out = match p.proc.run(cjxl, &args, &data, p.job, p.cancel, p.label) {
        Ok(o) => o,
        Err(ProcError::Canceled) => return Outcome::Canceled,
        Err(e) => return Outcome::Failed { kind: Some(kind), reason: e.to_string() },
    };
    let secs = t0.elapsed().as_secs_f64();
    if p.cancel.load(Ordering::Relaxed) {
        return Outcome::Canceled;
    }
    if !out.success || out.stdout.is_empty() {
        return Outcome::Failed { kind: Some(kind), reason: out.failure("cjxl") };
    }
    let mut jxl = out.stdout;
    let mut notes: Vec<String> = note.into_iter().collect();
    let mut warns = Vec::new();
    let lost = fix_metadata(p.settings, kind, bytes, &data, &mut jxl, &mut notes, &mut warns);
    let note = (!notes.is_empty()).then(|| notes.join("; "));
    let warn = (!warns.is_empty()).then(|| warns.join("; "));
    if let Some(min) = p.min_saving_pct {
        let limit = bytes.len() as f64 * (1.0 - min / 100.0);
        if jxl.len() as f64 > limit || jxl.len() >= bytes.len() {
            let reason = if jxl.len() >= bytes.len() {
                format!("JXL not smaller ({} vs {} bytes)", jxl.len(), bytes.len())
            } else {
                format!("saving below {min}%")
            };
            return Outcome::Keep { kind: Some(kind), reason, secs, jxl_len: Some(jxl.len() as u64) };
        }
    }
    let mut verified = false;
    if p.verify {
        let lossless = cjxlopts::is_lossless(set, group);
        let mode = match (lossless, group, kind) {
            (true, Group::Jpeg, _) => verify::Mode::JpegExact,
            (true, Group::Lossless, ImageKind::Pfm) => verify::Mode::DecodeOnly,
            (true, Group::Lossless, _) => verify::Mode::Pixels,
            _ => verify::Mode::DecodeOnly,
        };
        let Some(djxl) = p.tools.djxl.path.as_deref() else {
            return Outcome::Failed { kind: Some(kind), reason: "verification requested but djxl was not found".into() };
        };
        let v = Verifier { djxl, proc: p.proc, job: p.job, cancel: p.cancel, label: p.label };
        if let Err(e) = v.verify(mode, bytes, &data, decoded.as_ref(), &jxl) {
            if p.cancel.load(Ordering::Relaxed) {
                return Outcome::Canceled;
            }
            return Outcome::Failed { kind: Some(kind), reason: format!("verification failed: {e}") };
        }
        verified = mode != verify::Mode::DecodeOnly;
    }
    Outcome::Converted { jxl, kind, secs, note, warn, lost, verified }
}

/// What cjxl can't do itself: the exact ICC profile in lossy outputs, and IPTC (which JPEG XL
/// has no place for) — a warning unless it is a copy of the Exif/XMP, or carried into the XMP.
/// Returns whether some metadata is lost for good.
fn fix_metadata(s: &Settings, kind: ImageKind, src: &[u8], fed: &[u8], jxl: &mut Vec<u8>, notes: &mut Vec<String>, warns: &mut Vec<String>) -> bool {
    let mut m = source_metadata(kind, src, fed, s.output.keep_icc);
    // Metadata the user strips on purpose stays out.
    let strip = s.profiles.get(kind.group()).get("x_strip").unwrap_or("").to_ascii_lowercase();
    if strip.contains("xmp") {
        m.xmp = None;
        m.iptc = None;
    }
    if m.icc.is_none() && m.iptc.is_none() && m.xmp.is_none() {
        return false;
    }
    let mut f = match jxlfile::container::parse(jxl) {
        Ok(f) => f,
        Err(e) => {
            warns.push(format!("could not read cjxl's output to add metadata: {e}"));
            return true;
        }
    };
    let fix = apply_source_metadata(&mut f, &m, s.output.iptc_to_xmp);
    notes.extend(fix.notes);
    warns.extend(fix.warns);
    if fix.changed {
        *jxl = f.to_bytes();
    }
    fix.lost
}

/// Source metadata cjxl may not carry over.
#[derive(Debug, Default)]
pub struct SourceInfo {
    pub icc: Option<Vec<u8>>,
    /// IPTC with information not found in the Exif/XMP.
    pub iptc: Option<iptc::Report>,
    /// A JPEG's XMP (cjxl drops it when re-encoding a JPEG instead of transcoding it).
    pub xmp: Option<Vec<u8>>,
}

/// `src` is the original file, `fed` what cjxl was given (the same, or a PNG/PAM made from it).
pub fn source_metadata(kind: ImageKind, src: &[u8], fed: &[u8], want_icc: bool) -> SourceInfo {
    let src_meta = match kind {
        ImageKind::Jpeg | ImageKind::Tiff => imgmeta::of(src),
        _ => Default::default(),
    };
    let icc = if !want_icc {
        None
    } else if kind == ImageKind::Jpeg {
        src_meta.icc.clone()
    } else {
        imgmeta::of(fed).icc
    };
    let iptc = iptc::check(&src_meta).filter(|r| !r.missing.is_empty());
    let xmp = if kind == ImageKind::Jpeg { src_meta.xmp } else { None };
    SourceInfo { icc, iptc, xmp }
}

#[derive(Debug, Default)]
pub struct MetaFix {
    pub notes: Vec<String>,
    pub warns: Vec<String>,
    /// Some of the warned metadata can't be got back from the file.
    pub lost: bool,
    pub changed: bool,
}

/// Put the source's XMP (when the file has none), ICC profile and IPTC into a JPEG XL file,
/// where possible.
pub fn apply_source_metadata(f: &mut jxlfile::JxlFile, m: &SourceInfo, iptc_to_xmp: bool) -> MetaFix {
    let mut fix = MetaFix::default();
    let transcode = f.has(b"jbrd");
    if let Some(x) = m.xmp.as_ref().filter(|_| !transcode) {
        if jxlfile::xmp(f).is_none() {
            jxlfile::set_xmp(f, x.clone());
            fix.changed = true;
            fix.notes.push("XMP kept".into());
        }
    }
    if let Some(icc) = &m.icc {
        match jxlfile::embed_icc(f, icc) {
            Ok(IccEmbed::Added) => {
                fix.changed = true;
                let d = jxlfile::icc::description(icc).unwrap_or_else(|| "unnamed".into());
                fix.notes.push(format!("ICC profile kept ({d}, {} bytes)", icc.len()));
            }
            Ok(_) => {}
            Err(e) => {
                fix.warns.push(format!("ICC profile not kept: {e}"));
                fix.lost = true;
            }
        }
    }
    if let Some(r) = &m.iptc {
        let xmp = jxlfile::xmp(f).map(|x| String::from_utf8_lossy(&x).into_owned());
        if xmp.as_deref().and_then(iptc::from_xmp).is_some() {
            // Already carried (an earlier run).
        } else if iptc_to_xmp && !(transcode && xmp.is_some()) {
            let new = crate::pngtext::insert_description(xmp.as_deref(), &iptc::xmp_description(&r.iim));
            jxlfile::set_xmp(f, new.into_bytes());
            fix.changed = true;
            fix.notes.push(format!("IPTC carried into XMP ({})", r.summary()));
        } else if transcode {
            // The JPEG reconstruction data keeps the IPTC; it is only invisible in the JXL.
            // (Its XMP can't grow without breaking the byte-exact JPEG rebuild.)
            fix.warns.push(format!("IPTC not in Exif/XMP ({}): only restored when converted back to JPEG", r.summary()));
        } else {
            fix.warns.push(format!("IPTC not in Exif/XMP will be lost ({}); the \"IPTC into XMP\" option keeps it", r.summary()));
            fix.lost = true;
        }
    }
    fix
}
