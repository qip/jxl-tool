//! The cjxl option table: drives GUI widgets, CLI `--opt key=value`, validation and argv building.

use std::collections::HashSet;

use crate::config::OptionSet;
use crate::formats::Group;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// Present or absent (`--progressive`). Value "1"/"true" = present.
    Flag,
    Int(i64, i64),
    Float(f64, f64),
    /// Fixed choices: (value, description).
    Choice(&'static [(&'static str, &'static str)]),
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Basic,
    Advanced,
    Expert,
}

#[derive(Clone, Copy, Debug)]
pub struct OptDef {
    /// Key used in settings and `--opt key=value`.
    pub key: &'static str,
    /// The long flag as cjxl spells it (without `=`). `-x` hints use a pseudo flag.
    pub flag: &'static str,
    pub kind: Kind,
    pub level: Level,
    pub label: &'static str,
    pub help: &'static str,
}

const B01: &[(&str, &str)] = &[("0", "off"), ("1", "on")];
const RESAMPLING: &[(&str, &str)] = &[("-1", "auto"), ("1", "1x1"), ("2", "2x2"), ("4", "4x4"), ("8", "8x8")];

pub const OPTIONS: &[OptDef] = &[
    // ---- basic
    OptDef { key: "distance", flag: "--distance", kind: Kind::Float(0.0, 25.0), level: Level::Basic, label: "Distance (-d)",
        help: "Target visual distance in JND units. 0 = mathematically lossless, 1 = visually lossless. Mutually exclusive with quality." },
    OptDef { key: "quality", flag: "--quality", kind: Kind::Float(0.0, 100.0), level: Level::Basic, label: "Quality (-q)",
        help: "Mapped to distance. 100 = lossless, 90 = visually lossless. Mutually exclusive with distance." },
    OptDef { key: "effort", flag: "--effort", kind: Kind::Int(1, 10), level: Level::Basic, label: "Effort (-e)",
        help: "Encoder effort 1..10 (default 7). Higher = smaller and slower." },
    OptDef { key: "lossless_jpeg", flag: "--lossless_jpeg", kind: Kind::Choice(&[("1", "transcode JPEG losslessly"), ("0", "decode to pixels and re-encode")]), level: Level::Basic, label: "JPEG mode (-j)",
        help: "1 = lossless JPEG transcode (bit-exact reconstruction, keeps all metadata). 0 = re-encode pixels (use with distance)." },
    OptDef { key: "alpha_distance", flag: "--alpha_distance", kind: Kind::Float(0.0, 25.0), level: Level::Basic, label: "Alpha distance (-a)",
        help: "Target distance for the alpha channel. 0 = lossless alpha (default)." },
    OptDef { key: "strip_alpha", flag: "--strip_alpha", kind: Kind::Choice(&[("-1", "encoder chooses"), ("0", "never strip"), ("1", "always strip"), ("2", "strip if fully opaque")]), level: Level::Basic, label: "Strip alpha",
        help: "-1 = encoder chooses (strip if empty for lossy, keep for lossless)." },
    OptDef { key: "progressive", flag: "--progressive", kind: Kind::Flag, level: Level::Basic, label: "Progressive (-p)",
        help: "More progressive/responsive decoding." },
    OptDef { key: "group_order", flag: "--group_order", kind: Kind::Choice(&[("0", "scanline"), ("1", "center-first")]), level: Level::Basic, label: "Group order",
        help: "Order of groups in the codestream." },
    OptDef { key: "container", flag: "--container", kind: Kind::Choice(B01), level: Level::Basic, label: "Container",
        help: "1 = always use the container format (otherwise only when needed, e.g. for metadata)." },
    OptDef { key: "compress_boxes", flag: "--compress_boxes", kind: Kind::Choice(B01), level: Level::Basic, label: "Brotli-compress metadata boxes",
        help: "cjxl's default is 1 (Exif/XMP Brotli-compressed into `brob` boxes), but many readers (e.g. ExifTool without Brotli support, image viewers) then see no metadata at all. This tool's default is 0: plain Exif/XMP boxes, a few KB larger." },
    OptDef { key: "brotli_effort", flag: "--brotli_effort", kind: Kind::Int(0, 11), level: Level::Basic, label: "Brotli effort",
        help: "0..11, default 9." },
    OptDef { key: "modular", flag: "--modular", kind: Kind::Choice(B01), level: Level::Basic, label: "Modular mode (-m)",
        help: "0 = VarDCT, 1 = modular. Default: encoder chooses." },
    OptDef { key: "photon_noise_iso", flag: "--photon_noise_iso", kind: Kind::Int(0, 1_000_000), level: Level::Basic, label: "Photon noise ISO",
        help: "Add synthetic film/sensor noise (lossy only)." },
    OptDef { key: "intensity_target", flag: "--intensity_target", kind: Kind::Float(0.0, 100_000.0), level: Level::Basic, label: "Intensity target (nits)",
        help: "Upper bound on intensity. 0 = choose from the color encoding." },
    OptDef { key: "x_strip", flag: "-x strip", kind: Kind::Text, level: Level::Basic, label: "Strip metadata",
        help: "Comma list of exif, xmp, jumbf. Stripping from a lossless JPEG transcode needs allow_jpeg_reconstruction=0." },
    OptDef { key: "x_color_space", flag: "-x color_space", kind: Kind::Text, level: Level::Basic, label: "Color space hint",
        help: "For raw inputs without color info, e.g. sRGB, DisplayP3, Rec2100PQ or RGB_D65_SRG_Per_SRG." },
    // ---- advanced
    OptDef { key: "allow_jpeg_reconstruction", flag: "--allow_jpeg_reconstruction", kind: Kind::Choice(B01), level: Level::Advanced, label: "Allow JPEG reconstruction",
        help: "Store JPEG reconstruction data on lossless transcode (default 1)." },
    OptDef { key: "codestream_level", flag: "--codestream_level", kind: Kind::Choice(&[("-1", "auto"), ("5", "5"), ("10", "10")]), level: Level::Advanced, label: "Codestream level",
        help: "-1 = auto." },
    OptDef { key: "buffering", flag: "--buffering", kind: Kind::Choice(&[("-1", "encoder chooses"), ("0", "buffer all (best)"), ("1", "stream large"), ("2", "stream, lower threshold")]), level: Level::Advanced, label: "Buffering",
        help: "Input buffering: affects memory use and density." },
    OptDef { key: "faster_decoding", flag: "--faster_decoding", kind: Kind::Int(0, 4), level: Level::Advanced, label: "Faster decoding",
        help: "0..4, higher = faster decoding at some density cost." },
    OptDef { key: "premultiply", flag: "--premultiply", kind: Kind::Choice(&[("-1", "auto"), ("0", "no"), ("1", "yes")]), level: Level::Advanced, label: "Premultiply alpha",
        help: "Force premultiplied (associated) alpha." },
    OptDef { key: "keep_invisible", flag: "--keep_invisible", kind: Kind::Choice(B01), level: Level::Advanced, label: "Keep invisible pixels",
        help: "1 = preserve color of fully transparent pixels (default for lossless)." },
    OptDef { key: "center_x", flag: "--center_x", kind: Kind::Int(-1, 1_000_000), level: Level::Advanced, label: "Center X",
        help: "Center for center-first group order, -1 = middle." },
    OptDef { key: "center_y", flag: "--center_y", kind: Kind::Int(-1, 1_000_000), level: Level::Advanced, label: "Center Y",
        help: "Center for center-first group order, -1 = middle." },
    OptDef { key: "progressive_ac", flag: "--progressive_ac", kind: Kind::Flag, level: Level::Advanced, label: "Progressive AC",
        help: "Use the progressive mode for AC." },
    OptDef { key: "qprogressive_ac", flag: "--qprogressive_ac", kind: Kind::Flag, level: Level::Advanced, label: "Q-progressive AC",
        help: "Progressive AC with shift quantization." },
    OptDef { key: "progressive_dc", flag: "--progressive_dc", kind: Kind::Choice(&[("-1", "auto"), ("0", "off"), ("1", "64x64 pass"), ("2", "512+64 passes")]), level: Level::Advanced, label: "Progressive DC",
        help: "Number of progressive DC frames." },
    OptDef { key: "resampling", flag: "--resampling", kind: Kind::Choice(RESAMPLING), level: Level::Advanced, label: "Resampling",
        help: "Downsampling of color channels." },
    OptDef { key: "ec_resampling", flag: "--ec_resampling", kind: Kind::Choice(RESAMPLING), level: Level::Advanced, label: "Extra channel resampling",
        help: "Downsampling of extra channels (alpha)." },
    OptDef { key: "already_downsampled", flag: "--already_downsampled", kind: Kind::Flag, level: Level::Advanced, label: "Already downsampled",
        help: "Input is already downsampled; only signal upsampling." },
    OptDef { key: "upsampling_mode", flag: "--upsampling_mode", kind: Kind::Choice(&[("-1", "non-separable"), ("0", "nearest neighbor")]), level: Level::Advanced, label: "Upsampling mode",
        help: "Decoder upsampling mode (0 = pixel art)." },
    OptDef { key: "epf", flag: "--epf", kind: Kind::Int(-1, 3), level: Level::Advanced, label: "Edge preserving filter",
        help: "-1 = encoder chooses, 0..3 strength." },
    OptDef { key: "gaborish", flag: "--gaborish", kind: Kind::Choice(B01), level: Level::Advanced, label: "Gaborish",
        help: "Default: encoder chooses." },
    OptDef { key: "override_bitdepth", flag: "--override_bitdepth", kind: Kind::Int(0, 32), level: Level::Advanced, label: "Override bit depth",
        help: "0 = use the input bit depth. Lower values are lossy." },
    // ---- expert
    OptDef { key: "noise", flag: "--noise", kind: Kind::Choice(B01), level: Level::Expert, label: "Noise",
        help: "Adaptive noise generation." },
    OptDef { key: "jpeg_reconstruction_cfl", flag: "--jpeg_reconstruction_cfl", kind: Kind::Choice(B01), level: Level::Expert, label: "JPEG reconstruction CfL",
        help: "Chroma-from-luma for JPEG transcode." },
    OptDef { key: "jpeg_reconstruction_lfs", flag: "--jpeg_reconstruction_lfs", kind: Kind::Choice(&[("-1", "auto"), ("0", "off"), ("1", "on")]), level: Level::Expert, label: "JPEG reconstruction LF smoothing",
        help: "LF smoothing for lossless JPEG reconstruction." },
    OptDef { key: "dots", flag: "--dots", kind: Kind::Choice(B01), level: Level::Expert, label: "Dots", help: "Dot detection." },
    OptDef { key: "patches", flag: "--patches", kind: Kind::Choice(B01), level: Level::Expert, label: "Patches", help: "Patch dictionary." },
    OptDef { key: "iterations", flag: "--iterations", kind: Kind::Int(-1, 100), level: Level::Expert, label: "MA tree iterations % (-I)",
        help: "Percentage of pixels used to learn MA trees. -1 = auto, 0 = no MA trees." },
    OptDef { key: "modular_colorspace", flag: "--modular_colorspace", kind: Kind::Int(-1, 41), level: Level::Expert, label: "Modular colorspace (-C)",
        help: "-1 = auto, 0..41 reversible color transforms." },
    OptDef { key: "modular_group_size", flag: "--modular_group_size", kind: Kind::Choice(&[("-1", "auto"), ("0", "128"), ("1", "256"), ("2", "512"), ("3", "1024")]), level: Level::Expert, label: "Modular group size (-g)",
        help: "Group size for modular mode." },
    OptDef { key: "modular_predictor", flag: "--modular_predictor", kind: Kind::Int(0, 15), level: Level::Expert, label: "Modular predictor (-P)",
        help: "0..15 (14 = mix, 15 = try all)." },
    OptDef { key: "modular_nb_prev_channels", flag: "--modular_nb_prev_channels", kind: Kind::Int(-1, 11), level: Level::Expert, label: "Previous channels for MA (-E)",
        help: "Number of extra previous channels used by MA trees." },
    OptDef { key: "modular_palette_colors", flag: "--modular_palette_colors", kind: Kind::Int(-1, 1_000_000), level: Level::Expert, label: "Palette colors",
        help: "Use a palette when fewer than N colors." },
    OptDef { key: "modular_lossy_palette", flag: "--modular_lossy_palette", kind: Kind::Flag, level: Level::Expert, label: "Lossy palette",
        help: "Delta palette (lossy, even at distance 0)." },
    OptDef { key: "pre_compact", flag: "--pre-compact", kind: Kind::Int(-1, 100), level: Level::Expert, label: "Pre-compact % (-X)",
        help: "Channel palette before transforms." },
    OptDef { key: "post_compact", flag: "--post-compact", kind: Kind::Int(-1, 100), level: Level::Expert, label: "Post-compact % (-Y)",
        help: "Channel palette after transforms." },
    OptDef { key: "responsive", flag: "--responsive", kind: Kind::Choice(B01), level: Level::Expert, label: "Responsive (-R)",
        help: "Squeeze transform for progressive lossless." },
    OptDef { key: "disable_perceptual_optimizations", flag: "--disable_perceptual_optimizations", kind: Kind::Flag, level: Level::Expert, label: "Disable perceptual optimizations",
        help: "Optimize for numeric error instead of perception." },
    OptDef { key: "allow_expert_options", flag: "--allow_expert_options", kind: Kind::Flag, level: Level::Expert, label: "Allow expert options",
        help: "Allow effort 11 and other expert settings." },
];

/// Flags the tool controls itself; refuse them in extra args.
pub const RESERVED_FLAGS: &[&str] = &[
    "--num_threads", "--streaming_input", "--streaming_output", "--output_mode", "--disable_output", "--num_reps",
    "--quiet", "--verbose", "-v", "-V", "--version", "--frame_indexing", "-h", "--help",
];

pub fn find(key: &str) -> Option<&'static OptDef> {
    let k = key.trim().trim_start_matches('-').replace('-', "_");
    OPTIONS.iter().find(|o| o.key == k || o.flag.trim_start_matches('-').replace('-', "_") == k || short_alias(&k) == Some(o.key))
}

fn short_alias(k: &str) -> Option<&'static str> {
    Some(match k {
        "d" => "distance",
        "q" => "quality",
        "e" => "effort",
        "j" => "lossless_jpeg",
        "a" => "alpha_distance",
        "p" => "progressive",
        "m" => "modular",
        "I" | "i" => "iterations",
        "C" | "c" => "modular_colorspace",
        "g" => "modular_group_size",
        "P" => "modular_predictor",
        "E" => "modular_nb_prev_channels",
        "X" | "x_" => "pre_compact",
        "Y" | "y" => "post_compact",
        "R" | "r" => "responsive",
        _ => return None,
    })
}

/// Validate one value for an option. Returns the normalized value.
pub fn validate(def: &OptDef, value: &str) -> Result<String, String> {
    let v = value.trim();
    match def.kind {
        Kind::Flag => match v.to_ascii_lowercase().as_str() {
            "" | "1" | "true" | "on" | "yes" => Ok("1".into()),
            "0" | "false" | "off" | "no" => Ok("0".into()),
            _ => Err(format!("{}: expected on/off", def.key)),
        },
        Kind::Int(lo, hi) => {
            let n: i64 = v.parse().map_err(|_| format!("{}: '{}' is not an integer", def.key, v))?;
            if n < lo || n > hi {
                return Err(format!("{}: {} is outside {}..{}", def.key, n, lo, hi));
            }
            Ok(n.to_string())
        }
        Kind::Float(lo, hi) => {
            let n: f64 = v.parse().map_err(|_| format!("{}: '{}' is not a number", def.key, v))?;
            if !(lo..=hi).contains(&n) {
                return Err(format!("{}: {} is outside {}..{}", def.key, n, lo, hi));
            }
            Ok(v.to_string())
        }
        Kind::Choice(choices) => {
            if choices.iter().any(|(c, _)| *c == v) {
                Ok(v.to_string())
            } else {
                Err(format!(
                    "{}: '{}' is not one of {}",
                    def.key,
                    v,
                    choices.iter().map(|(c, _)| *c).collect::<Vec<_>>().join(", ")
                ))
            }
        }
        Kind::Text => {
            if def.key == "x_strip" {
                for t in v.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                    if !matches!(t, "exif" | "xmp" | "jumbf") {
                        return Err(format!("x_strip: unknown metadata type '{t}' (exif, xmp, jumbf)"));
                    }
                }
            }
            Ok(v.to_string())
        }
    }
}

/// Parse `[group:]key=value` (value optional for flags). Returns the target groups.
pub fn parse_assignment(s: &str) -> Result<(Vec<Group>, &'static OptDef, String), String> {
    let (groups, rest) = match s.split_once(':') {
        Some((g, r)) if Group::from_key(g).is_some() || g.eq_ignore_ascii_case("all") => {
            let gs = if g.eq_ignore_ascii_case("all") { Group::ALL.to_vec() } else { vec![Group::from_key(g).unwrap()] };
            (gs, r)
        }
        _ => (Group::ALL.to_vec(), s),
    };
    let (k, v) = match rest.split_once('=') {
        Some((k, v)) => (k, v),
        None => (rest, ""),
    };
    let def = find(k).ok_or_else(|| format!("unknown cjxl option '{k}'"))?;
    if v.is_empty() && def.kind != Kind::Flag {
        return Err(format!("{}: needs a value", def.key));
    }
    let v = validate(def, v)?;
    Ok((groups, def, v))
}

/// Long flags (and `-x`) supported by the installed cjxl, parsed from `cjxl -h -v -v -v -v`.
#[derive(Clone, Debug, Default)]
pub struct Capabilities {
    pub flags: HashSet<String>,
    pub known: bool,
}

impl Capabilities {
    pub fn from_help(help: &str) -> Self {
        let mut flags = HashSet::new();
        for line in help.lines() {
            let t = line.trim_start();
            if !t.starts_with('-') {
                continue;
            }
            for tok in t.split([' ', ',', '=']) {
                let tok = tok.trim();
                if tok.starts_with("--") && tok.len() > 2 {
                    flags.insert(tok.to_string());
                } else if tok == "-x" {
                    flags.insert("-x".to_string());
                }
            }
        }
        Capabilities { known: !flags.is_empty(), flags }
    }

    pub fn supports(&self, def: &OptDef) -> bool {
        if !self.known {
            return true;
        }
        let f = def.flag.split(' ').next().unwrap_or(def.flag);
        self.flags.contains(f)
    }
}

/// Is this option set lossless for the given group (so pixels/bytes can be verified exactly)?
pub fn is_lossless(set: &OptionSet, group: Group) -> bool {
    let flag_on = |k: &str| matches!(set.get(k), Some("1"));
    if flag_on("modular_lossy_palette") {
        return false;
    }
    if set.get("override_bitdepth").is_some_and(|v| v != "0") {
        return false;
    }
    if set.get("resampling").is_some_and(|v| v != "-1" && v != "1") {
        return false;
    }
    if group == Group::Jpeg {
        return set.get("lossless_jpeg") != Some("0");
    }
    match (set.get("distance"), set.get("quality")) {
        (Some(d), _) => d.parse::<f64>().map(|d| d == 0.0).unwrap_or(false),
        (None, Some(q)) => q.parse::<f64>().map(|q| q >= 100.0).unwrap_or(false),
        (None, None) => group == Group::Animated, // cjxl defaults to lossless for GIF
    }
}

/// Warnings and errors for an option set. Errors make encoding refuse to start.
pub fn check(set: &OptionSet, group: Group, caps: &Capabilities) -> (Vec<String>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    for (k, v) in &set.values {
        match OPTIONS.iter().find(|o| o.key == k) {
            None => errors.push(format!("unknown option '{k}'")),
            Some(def) => {
                if let Err(e) = validate(def, v) {
                    errors.push(e);
                } else if !caps.supports(def) {
                    warnings.push(format!("{} is not supported by this cjxl build and will be skipped", def.flag));
                }
            }
        }
    }
    if set.get("distance").is_some() && set.get("quality").is_some() {
        errors.push("distance and quality are mutually exclusive".into());
    }
    if group == Group::Jpeg && set.get("lossless_jpeg") != Some("0") {
        if set.get("distance").is_some_and(|d| d != "0") || set.get("quality").is_some_and(|q| q != "100") {
            warnings.push("JPEG lossless transcode ignores distance/quality; set JPEG mode to 0 to re-encode".into());
        }
        if set.get("x_strip").is_some_and(|s| !s.trim().is_empty()) && set.get("allow_jpeg_reconstruction") != Some("0") {
            errors.push("stripping metadata from a lossless JPEG transcode requires allow_jpeg_reconstruction=0".into());
        }
    }
    if set.get("effort").is_some_and(|e| e == "10") && set.get("allow_expert_options") != Some("1") {
        // effort 10 is allowed without expert mode in cjxl 0.13; nothing to do.
    }
    for a in crate::util::split_args(&set.extra_args) {
        let f = a.split('=').next().unwrap_or("");
        if RESERVED_FLAGS.contains(&f) {
            errors.push(format!("{f} is managed by jxl-tool and cannot be used in extra args"));
        }
    }
    (warnings, errors)
}

/// Options this tool passes when they are not set, instead of leaving them to cjxl.
const TOOL_DEFAULTS: &[(&str, &str)] = &[
    // cjxl Brotli-compresses Exif/XMP by default; many readers can't open those boxes and show no
    // metadata. Plain boxes cost a few KB.
    ("compress_boxes", "0"),
];

/// This tool's default for an option it doesn't leave to cjxl.
pub fn tool_default(key: &str) -> Option<&'static str> {
    TOOL_DEFAULTS.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// Build the cjxl arguments (after `- -`) for an option set.
pub fn build_args(set: &OptionSet, caps: &Capabilities, threads: i32) -> Vec<String> {
    let mut args = Vec::new();
    for def in OPTIONS {
        let Some(v) = set.values.get(def.key).map(String::as_str).or_else(|| tool_default(def.key)) else { continue };
        if !caps.supports(def) {
            continue;
        }
        match def.kind {
            Kind::Flag => {
                if v == "1" {
                    args.push(def.flag.to_string());
                }
            }
            _ if def.key == "x_strip" => {
                for t in v.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                    args.push("-x".into());
                    args.push(format!("strip={t}"));
                }
            }
            _ if def.key == "x_color_space" => {
                if !v.trim().is_empty() {
                    args.push("-x".into());
                    args.push(format!("color_space={}", v.trim()));
                }
            }
            _ => args.push(format!("{}={}", def.flag, v)),
        }
    }
    args.extend(crate::util::split_args(&set.extra_args));
    args.push(format!("--num_threads={threads}"));
    args
}

/// The full command line, for display.
pub fn preview(set: &OptionSet, caps: &Capabilities, threads: i32) -> String {
    let mut s = String::from("cjxl - -");
    for a in build_args(set, caps, threads) {
        s.push(' ');
        if a.contains(' ') {
            s.push('"');
            s.push_str(&a);
            s.push('"');
        } else {
            s.push_str(&a);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assignments() {
        let (g, d, v) = parse_assignment("jpeg:epf=2").unwrap();
        assert_eq!(g, vec![Group::Jpeg]);
        assert_eq!(d.key, "epf");
        assert_eq!(v, "2");
        let (g, d, v) = parse_assignment("progressive").unwrap();
        assert_eq!(g.len(), 3);
        assert_eq!((d.key, v.as_str()), ("progressive", "1"));
        assert_eq!(parse_assignment("e=9").unwrap().1.key, "effort");
        assert!(parse_assignment("effort=12").is_err());
        assert!(parse_assignment("bogus=1").is_err());
        assert_eq!(parse_assignment("lossless:pre-compact=50").unwrap().1.key, "pre_compact");
    }

    #[test]
    fn argv() {
        let set = OptionSet::default().with("distance", "0").with("effort", "9").with("progressive", "1").with("x_strip", "exif, xmp");
        let caps = Capabilities::default();
        let a = build_args(&set, &caps, 2);
        // compress_boxes unset: this tool's default (plain Exif/XMP boxes), not cjxl's.
        assert_eq!(a, vec!["--distance=0", "--effort=9", "--progressive", "--compress_boxes=0", "-x", "strip=exif", "-x", "strip=xmp", "--num_threads=2"]);
        // Set explicitly, it wins.
        let on = build_args(&OptionSet::default().with("compress_boxes", "1"), &caps, 2);
        assert_eq!(on, vec!["--compress_boxes=1", "--num_threads=2"]);
    }

    #[test]
    fn lossless_detection() {
        assert!(is_lossless(&OptionSet::default().with("distance", "0"), Group::Lossless));
        assert!(!is_lossless(&OptionSet::default().with("distance", "1"), Group::Lossless));
        assert!(!is_lossless(&OptionSet::default(), Group::Lossless));
        assert!(is_lossless(&OptionSet::default(), Group::Jpeg));
        assert!(!is_lossless(&OptionSet::default().with("lossless_jpeg", "0"), Group::Jpeg));
        assert!(!is_lossless(&OptionSet::default().with("distance", "0").with("modular_lossy_palette", "1"), Group::Lossless));
    }

    #[test]
    fn conflicts() {
        let caps = Capabilities::default();
        let (_, e) = check(&OptionSet::default().with("distance", "1").with("quality", "90"), Group::Lossless, &caps);
        assert!(!e.is_empty());
        let (_, e) = check(&OptionSet::default().with("x_strip", "exif"), Group::Jpeg, &caps);
        assert!(!e.is_empty());
        let mut s = OptionSet::default();
        s.extra_args = "--num_threads=4".into();
        assert!(!check(&s, Group::Lossless, &caps).1.is_empty());
    }

    #[test]
    fn caps_parse() {
        let help = " -d DISTANCE, --distance=DISTANCE\n --progressive_dc=-1..2\n -x key=value, --dec-hints=key=value\n";
        let c = Capabilities::from_help(help);
        assert!(c.flags.contains("--distance"));
        assert!(c.flags.contains("--progressive_dc"));
        assert!(c.flags.contains("-x"));
        assert!(!c.supports(find("epf").unwrap()));
    }
}
