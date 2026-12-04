//! ICC / IPTC / repair tests against the real cjxl/djxl (skipped when they're missing).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jxl_tool::jxlfile::{self, IccEmbed};

fn tool(name: &str) -> Option<PathBuf> {
    jxl_tool::tools::find_tool(name, None)
}

fn workdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("jxltool-meta-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run(exe: &Path, args: &[&str], stdin: &[u8]) -> Vec<u8> {
    let mut c = Command::new(exe).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut i = c.stdin.take().unwrap();
    let data = stdin.to_vec();
    let h = std::thread::spawn(move || {
        let _ = i.write_all(&data);
    });
    let o = c.wait_with_output().unwrap();
    h.join().unwrap();
    assert!(o.status.success(), "{} failed: {}", exe.display(), String::from_utf8_lossy(&o.stderr));
    o.stdout
}

fn s15(v: f64) -> [u8; 4] {
    ((v * 65536.0).round() as i32).to_be_bytes()
}

/// A small matrix/TRC ICC v2 profile (Adobe RGB-like primaries, gamma 2.2), or a gray one.
pub fn test_profile(gray: bool) -> Vec<u8> {
    let desc_text = if gray { "jxl-tool test gray" } else { "jxl-tool test RGB" };
    let mut desc = b"desc\0\0\0\0".to_vec();
    desc.extend_from_slice(&((desc_text.len() + 1) as u32).to_be_bytes());
    desc.extend_from_slice(desc_text.as_bytes());
    desc.push(0);
    desc.extend_from_slice(&[0; 4 + 4 + 2 + 1 + 67]);
    let xyz = |x: f64, y: f64, z: f64| {
        let mut v = b"XYZ \0\0\0\0".to_vec();
        v.extend(s15(x));
        v.extend(s15(y));
        v.extend(s15(z));
        v
    };
    let curv = b"curv\0\0\0\0\0\0\0\x01\x02\x33\0\0".to_vec();
    let cprt = b"text\0\0\0\0no copyright\0\0\0\0".to_vec();
    let mut tags: Vec<(&[u8; 4], Vec<u8>)> = vec![(b"desc", desc), (b"cprt", cprt), (b"wtpt", xyz(0.9642, 1.0, 0.8249))];
    if gray {
        tags.push((b"kTRC", curv));
    } else {
        tags.push((b"rXYZ", xyz(0.6097, 0.3111, 0.0195)));
        tags.push((b"gXYZ", xyz(0.2053, 0.6257, 0.0609)));
        tags.push((b"bXYZ", xyz(0.1492, 0.0632, 0.7446)));
        tags.push((b"rTRC", curv.clone()));
        tags.push((b"gTRC", curv.clone()));
        tags.push((b"bTRC", curv));
    }
    let table_end = 128 + 4 + 12 * tags.len();
    let mut body = Vec::new();
    let mut table = (tags.len() as u32).to_be_bytes().to_vec();
    for (sig, data) in &tags {
        let off = table_end + body.len();
        table.extend_from_slice(*sig);
        table.extend_from_slice(&(off as u32).to_be_bytes());
        table.extend_from_slice(&(data.len() as u32).to_be_bytes());
        body.extend_from_slice(data);
        while body.len() % 4 != 0 {
            body.push(0);
        }
    }
    let total = table_end + body.len();
    let mut h = vec![0u8; 128];
    h[0..4].copy_from_slice(&(total as u32).to_be_bytes());
    h[8..12].copy_from_slice(&[2, 0x10, 0, 0]);
    h[12..16].copy_from_slice(b"mntr");
    h[16..20].copy_from_slice(if gray { b"GRAY" } else { b"RGB " });
    h[20..24].copy_from_slice(b"XYZ ");
    h[24..36].copy_from_slice(&[0x07, 0xE6, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0]);
    h[36..40].copy_from_slice(b"acsp");
    h[68..72].copy_from_slice(&s15(0.9642));
    h[72..76].copy_from_slice(&s15(1.0));
    h[76..80].copy_from_slice(&s15(0.8249));
    let mut icc = h;
    icc.extend(table);
    icc.extend(body);
    icc
}

fn png_with_icc(w: u32, h: u32, icc: Option<&[u8]>, gray: bool) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(if gray { png::ColorType::Grayscale } else { png::ColorType::Rgb });
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().unwrap();
        if let Some(icc) = icc {
            let mut chunk = b"test\0\0".to_vec();
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            z.write_all(icc).unwrap();
            chunk.extend(z.finish().unwrap());
            wr.write_chunk(png::chunk::ChunkType(*b"iCCP"), &chunk).unwrap();
        }
        let ch = if gray { 1 } else { 3 };
        let data: Vec<u8> = (0..w * h * ch).map(|i| ((i * 7 + i / (w * ch) * 3) % 251) as u8).collect();
        wr.write_image_data(&data).unwrap();
    }
    out
}

fn orig_icc(djxl: &Path, dir: &Path, jxl: &[u8], name: &str) -> Vec<u8> {
    let src = dir.join(format!("{name}.jxl"));
    let icc = dir.join(format!("{name}.icc"));
    let out = dir.join(format!("{name}.png"));
    std::fs::write(&src, jxl).unwrap();
    let o = Command::new(djxl)
        .arg(&src)
        .arg(&out)
        .arg(format!("--orig_icc_out={}", icc.display()))
        .output()
        .unwrap();
    assert!(o.status.success(), "djxl: {}", String::from_utf8_lossy(&o.stderr));
    std::fs::read(&icc).unwrap_or_default()
}

#[test]
fn embedded_icc_round_trips_through_djxl() {
    let (Some(cjxl), Some(djxl)) = (tool("cjxl"), tool("djxl")) else {
        eprintln!("cjxl/djxl missing; skipped");
        return;
    };
    let dir = workdir("icc");
    for (gray, extra) in [(false, &[][..]), (true, &[][..]), (false, &["--container=1"][..]), (false, &["-e", "1"][..])] {
        let icc = test_profile(gray);
        let png = png_with_icc(97, 61, Some(&icc), gray);
        let mut args = vec!["-", "-", "-d", "1.5"];
        args.extend_from_slice(extra);
        let jxl = run(&cjxl, &args, &png);
        let before = orig_icc(&djxl, &dir, &jxl, "before");
        assert!(before.is_empty() || before != icc, "cjxl already kept the profile?");
        let mut f = jxlfile::container::parse(&jxl).unwrap();
        assert_eq!(jxlfile::embed_icc(&mut f, &icc).unwrap(), IccEmbed::Added, "gray={gray} {extra:?}");
        let fixed = f.to_bytes();
        let after = orig_icc(&djxl, &dir, &fixed, &format!("after-{}-{}", gray, extra.len()));
        assert_eq!(after, icc, "gray={gray} {extra:?}");
        // Pixels decode the same way apart from the color conversion: same size output.
        let f2 = jxlfile::container::parse(&fixed).unwrap();
        assert!(matches!(jxlfile::color(&f2).unwrap(), jxlfile::header::Color::Icc { .. }));
        // A second pass leaves it alone.
        let mut f3 = f2.clone();
        assert_eq!(jxlfile::embed_icc(&mut f3, &icc).unwrap(), IccEmbed::AlreadyIcc);
    }
    if std::env::var_os("JXLTOOL_KEEP_TEST").is_none() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------- through convert::convert

use jxl_tool::config::{CpuPriority, OptionSet, Settings};
use jxl_tool::convert::{self, Outcome};

fn segment(marker: u8, parts: &[&[u8]]) -> Vec<u8> {
    let body: Vec<u8> = parts.concat();
    let mut s = vec![0xFF, marker];
    s.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
    s.extend_from_slice(&body);
    s
}

fn iim(sets: &[(u8, u8, &str)]) -> Vec<u8> {
    let mut o = Vec::new();
    for (r, n, v) in sets {
        o.extend_from_slice(&[0x1C, *r, *n]);
        o.extend_from_slice(&(v.len() as u16).to_be_bytes());
        o.extend_from_slice(v.as_bytes());
    }
    o
}

fn exif_artist(artist: &str) -> Vec<u8> {
    let mut v = artist.as_bytes().to_vec();
    v.push(0);
    let mut b = b"II*\0\x08\0\0\0\x01\0".to_vec();
    b.extend_from_slice(&0x013Bu16.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&(v.len() as u32).to_le_bytes());
    b.extend_from_slice(&26u32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&v);
    b
}

const XMP_ID: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";

fn jpeg_with(icc: Option<&[u8]>, iptc: Option<&[u8]>, xmp: Option<&str>, exif: Option<&[u8]>) -> Vec<u8> {
    let img = image::RgbImage::from_fn(64, 48, |x, y| image::Rgb([(x * 4) as u8, (y * 5) as u8, ((x + y) * 2) as u8]));
    let mut j = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut j, 90).encode_image(&img).unwrap();
    // After SOI and the JFIF APP0.
    let app0_end = 2 + 2 + u16::from_be_bytes([j[4], j[5]]) as usize;
    let mut out = j[..app0_end].to_vec();
    if let Some(e) = exif {
        out.extend(segment(0xE1, &[b"Exif\0\0", e]));
    }
    if let Some(x) = xmp {
        out.extend(segment(0xE1, &[XMP_ID, x.as_bytes()]));
    }
    if let Some(icc) = icc {
        out.extend(segment(0xE2, &[b"ICC_PROFILE\0\x01\x01", icc]));
    }
    if let Some(iim) = iptc {
        let mut irb = b"8BIM\x04\x04\0\0".to_vec();
        irb.extend_from_slice(&(iim.len() as u32).to_be_bytes());
        irb.extend_from_slice(iim);
        if iim.len() % 2 == 1 {
            irb.push(0);
        }
        out.extend(segment(0xED, &[b"Photoshop 3.0\0", &irb]));
    }
    out.extend_from_slice(&j[app0_end..]);
    out
}

fn convert_with(s: &Settings, name: &str, bytes: &[u8]) -> (Vec<u8>, Option<String>, Option<String>) {
    let tools = jxl_tool::tools::Tools::discover(&s.tools);
    let proc = jxl_tool::process::ProcRegistry::new(CpuPriority::Normal);
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let p = convert::Params { settings: s, tools: &tools, proc: &proc, job: 1, cancel: &cancel, label: name, threads: 2, verify: false, min_saving_pct: None };
    match convert::convert(&p, name, bytes) {
        Outcome::Converted { jxl, note, warn, .. } => (jxl, note, warn),
        o => panic!("{name}: {o:?}"),
    }
}

fn djxl_jpeg(djxl: &Path, jxl: &[u8]) -> Vec<u8> {
    run(djxl, &["-", "-", "--output_format", "jpg"], jxl)
}

#[test]
fn jpeg_icc_and_iptc_through_convert() {
    let (Some(_), Some(djxl)) = (tool("cjxl"), tool("djxl")) else {
        eprintln!("cjxl/djxl missing; skipped");
        return;
    };
    let dir = workdir("conv");
    let icc = test_profile(false);
    let city = iim(&[(1, 90, "\x1b%G"), (2, 0, "\0\x04"), (2, 90, "Zürich"), (2, 25, "cats")]);
    let jpg = jpeg_with(Some(&icc), Some(&city), None, None);

    // Lossless transcode: the profile is already exact; IPTC only lives in the JPEG rebuild data.
    let mut s = Settings::default();
    let (jxl, note, warn) = convert_with(&s, "a.jpg", &jpg);
    assert!(note.is_none(), "{note:?}");
    let w = warn.expect("IPTC warning");
    assert!(w.contains("City") && w.contains("Keywords") && w.contains("converted back to JPEG"), "{w}");
    assert_eq!(djxl_jpeg(&djxl, &jxl), jpg, "JPEG rebuild must stay exact");
    assert_eq!(orig_icc(&djxl, &dir, &jxl, "t1"), icc);

    // With "IPTC into XMP": the JPEG has no XMP, so an XMP box can be added without touching
    // the rebuild.
    s.output.iptc_to_xmp = true;
    let (jxl, note, warn) = convert_with(&s, "a.jpg", &jpg);
    assert!(warn.is_none(), "{warn:?}");
    assert!(note.unwrap().contains("IPTC carried into XMP"));
    let f = jxlfile::container::parse(&jxl).unwrap();
    let xmp = String::from_utf8(jxlfile::xmp(&f).unwrap()).unwrap();
    assert_eq!(jxl_tool::iptc::from_xmp(&xmp).unwrap(), city);
    assert!(f.boxes().iter().any(|b| &b.ty == b"xml "), "plain XMP box");
    assert_eq!(djxl_jpeg(&djxl, &jxl), jpg, "JPEG rebuild must stay exact with the added XMP");

    // A JPEG with XMP: its XMP can't change (the rebuild needs it as it is) → warning instead.
    let with_xmp = jpeg_with(Some(&icc), Some(&city), Some("<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"></rdf:RDF></x:xmpmeta>"), None);
    let (jxl, _note, warn) = convert_with(&s, "b.jpg", &with_xmp);
    assert!(warn.unwrap().contains("converted back to JPEG"));
    assert_eq!(djxl_jpeg(&djxl, &jxl), with_xmp);

    // Lossy re-encode: the exact profile goes back in, IPTC into the XMP.
    s.profiles.jpeg = OptionSet::default().with("lossless_jpeg", "0").with("distance", "1.0").with("effort", "3");
    let (jxl, note, warn) = convert_with(&s, "a.jpg", &jpg);
    assert!(warn.is_none(), "{warn:?}");
    let note = note.unwrap();
    assert!(note.contains("ICC profile kept (jxl-tool test RGB") && note.contains("IPTC carried into XMP"), "{note}");
    assert_eq!(orig_icc(&djxl, &dir, &jxl, "t2"), icc);
    let f = jxlfile::container::parse(&jxl).unwrap();
    assert_eq!(jxl_tool::iptc::from_xmp(&String::from_utf8(jxlfile::xmp(&f).unwrap()).unwrap()).unwrap(), city);

    // cjxl drops a JPEG's XMP when re-encoding it: it goes back in (with the IPTC added).
    let (jxl, note, _warn) = convert_with(&s, "b.jpg", &with_xmp);
    assert!(note.unwrap().contains("XMP kept"));
    let f = jxlfile::container::parse(&jxl).unwrap();
    let x = String::from_utf8(jxlfile::xmp(&f).unwrap()).unwrap();
    assert!(x.starts_with("<x:xmpmeta") && jxl_tool::iptc::from_xmp(&x).unwrap() == city, "{x}");
    // ...unless the user strips XMP.
    let mut stripping = s.clone();
    stripping.profiles.jpeg = stripping.profiles.jpeg.clone().with("x_strip", "xmp");
    let (jxl, _note, _warn) = convert_with(&stripping, "b.jpg", &with_xmp);
    assert!(jxlfile::xmp(&jxlfile::container::parse(&jxl).unwrap()).is_none());

    // ...and without the option, a warning that it will be lost.
    s.output.iptc_to_xmp = false;
    let (_jxl, _note, warn) = convert_with(&s, "a.jpg", &jpg);
    assert!(warn.unwrap().contains("will be lost"));

    // IPTC that only repeats the Exif: nothing to say.
    let copy = iim(&[(2, 0, "\0\x04"), (2, 80, "Some One")]);
    let plain = jpeg_with(None, Some(&copy), None, Some(&exif_artist("Some One")));
    let (_jxl, note, warn) = convert_with(&s, "c.jpg", &plain);
    assert!(warn.is_none() && note.is_none(), "{note:?} {warn:?}");

    // keep_icc off: cjxl's own color encoding stays.
    s.output.keep_icc = false;
    let (jxl, _note, _warn) = convert_with(&s, "a.jpg", &jpg);
    assert_ne!(orig_icc(&djxl, &dir, &jxl, "t3"), icc);
    if std::env::var_os("JXLTOOL_KEEP_TEST").is_none() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------- jxl-repair

fn set_mtime(p: &Path, t: std::time::SystemTime) {
    jxl_tool::meta::apply_times(p, &jxl_tool::meta::Times { modified: Some(t), accessed: Some(t), created: None }).unwrap();
}

fn has_brob(jxl: &[u8]) -> bool {
    jxlfile::container::parse(jxl).unwrap().boxes().iter().any(|b| &b.ty == b"brob")
}

#[test]
fn repair_fixes_in_place_and_keeps_dates() {
    let (Some(cjxl), Some(djxl)) = (tool("cjxl"), tool("djxl")) else {
        eprintln!("cjxl/djxl missing; skipped");
        return;
    };
    let dir = workdir("repair");
    let icc = test_profile(false);
    let city = iim(&[(2, 0, "\0\x04"), (2, 90, "Kyoto")]);
    let exif = exif_artist("Some One");
    // Old-style outputs: compressed boxes, lossy files with cjxl's built-in color space.
    let packet = "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description rdf:about=\"\" xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\" xmp:Rating=\"4\"/></rdf:RDF></x:xmpmeta>";
    let a_jpg = jpeg_with(Some(&icc), Some(&city), Some(packet), Some(&exif));
    let b_jpg = jpeg_with(None, None, None, Some(&exif));
    let lossy = ["-", "-", "-j", "0", "-d", "1", "-e", "3", "--compress_boxes=1"];
    let a_jxl = run(&cjxl, &lossy, &a_jpg);
    let b_jxl = run(&cjxl, &["-", "-", "--compress_boxes=1"], &b_jpg);
    assert!(has_brob(&a_jxl) && has_brob(&b_jxl));
    std::fs::write(dir.join("a.jpg"), &a_jpg).unwrap();
    std::fs::write(dir.join("a.jxl"), &a_jxl).unwrap();
    std::fs::write(dir.join("b.jpg"), &b_jpg).unwrap();
    std::fs::write(dir.join("b.jxl"), &b_jxl).unwrap();
    // An archive extracted with its single top folder as the output folder ("smart root").
    {
        let f = std::fs::File::create(dir.join("pack.zip")).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let o: zip::write::SimpleFileOptions = Default::default();
        z.start_file("Pics/p1.jpg", o).unwrap();
        z.write_all(&a_jpg).unwrap();
        z.finish().unwrap();
    }
    std::fs::create_dir_all(dir.join("Pics")).unwrap();
    std::fs::write(dir.join("Pics").join("p1.jxl"), &a_jxl).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    for p in [dir.join("a.jxl"), dir.join("b.jxl"), dir.join("Pics").join("p1.jxl"), dir.join("Pics"), dir.clone()] {
        set_mtime(&p, old);
    }
    let o = jxl_tool::repair::Options {
        dry_run: false,
        keep_icc: true,
        iptc_to_xmp: true,
        archives: true,
        sources: None,
        passwords: std::sync::Arc::new(jxl_tool::passwords::PasswordCtx::new(&[], &[])),
        zip_encoding: "auto".into(),
        bsdtar: None,
    };
    let mut events = Vec::new();
    let s = jxl_tool::repair::run(&[dir.clone()], &o, &mut |e| events.push(format!("{e:?}")));
    assert_eq!((s.checked, s.fixed, s.errors), (3, 3, 0), "{events:#?}");
    assert_eq!((s.plain_boxes, s.xmp, s.icc, s.iptc), (3, 2, 2, 2), "{events:#?}");

    let a = std::fs::read(dir.join("a.jxl")).unwrap();
    assert!(!has_brob(&a));
    let f = jxlfile::container::parse(&a).unwrap();
    assert!(f.boxes().iter().any(|b| &b.ty == b"Exif"));
    let x = String::from_utf8(jxlfile::xmp(&f).unwrap()).unwrap();
    assert!(x.contains("xmp:Rating=\"4\""), "{x}");
    assert_eq!(jxl_tool::iptc::from_xmp(&x).unwrap(), city);
    assert_eq!(orig_icc(&djxl, &workdir("repair-out"), &a, "a"), icc);
    let p1 = std::fs::read(dir.join("Pics").join("p1.jxl")).unwrap();
    assert_eq!(orig_icc(&djxl, &workdir("repair-out2"), &p1, "p1"), icc);
    // The JPEG transcode still rebuilds the exact JPEG.
    let b = std::fs::read(dir.join("b.jxl")).unwrap();
    assert!(!has_brob(&b));
    assert_eq!(djxl_jpeg(&djxl, &b), b_jpg);
    // Dates untouched: files and folders.
    for p in [dir.join("a.jxl"), dir.join("b.jxl"), dir.join("Pics").join("p1.jxl"), dir.join("Pics"), dir.clone()] {
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), old, "{}", p.display());
    }
    assert!(std::fs::read_dir(&dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with('~')));

    // A second run has nothing left to do.
    let s2 = jxl_tool::repair::run(&[dir.clone()], &o, &mut |_| {});
    assert_eq!((s2.checked, s2.fixed, s2.errors), (3, 0, 0));
    if std::env::var_os("JXLTOOL_KEEP_TEST").is_none() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn repair_finds_originals_under_sources() {
    let (Some(cjxl), Some(djxl)) = (tool("cjxl"), tool("djxl")) else {
        eprintln!("cjxl/djxl missing; skipped");
        return;
    };
    let dir = workdir("repair-sources");
    let (src, out) = (dir.join("src"), dir.join("out"));
    let icc = test_profile(false);
    let city = iim(&[(2, 0, " "), (2, 90, "Kyoto")]);
    let a_jpg = jpeg_with(Some(&icc), Some(&city), None, Some(&exif_artist("Some One")));
    let a_jxl = run(&cjxl, &["-", "-", "-j", "0", "-d", "1", "-e", "3"], &a_jpg);
    // Outputs of `convert src/Trip src/pack.zip --out out`: out/Trip/a.jxl, out/Pics/p1.jxl.
    std::fs::create_dir_all(src.join("Trip")).unwrap();
    std::fs::write(src.join("Trip").join("a.jpg"), &a_jpg).unwrap();
    {
        let f = std::fs::File::create(src.join("pack.zip")).unwrap();
        let mut z = zip::ZipWriter::new(f);
        z.start_file("Pics/p1.jpg", zip::write::SimpleFileOptions::default()).unwrap();
        z.write_all(&a_jpg).unwrap();
        z.finish().unwrap();
    }
    for d in ["Trip", "Pics"] {
        std::fs::create_dir_all(out.join(d)).unwrap();
    }
    std::fs::write(out.join("Trip").join("a.jxl"), &a_jxl).unwrap();
    std::fs::write(out.join("Pics").join("p1.jxl"), &a_jxl).unwrap();
    let mut o = jxl_tool::repair::Options {
        dry_run: true,
        keep_icc: true,
        iptc_to_xmp: true,
        archives: true,
        sources: None,
        passwords: std::sync::Arc::new(jxl_tool::passwords::PasswordCtx::new(&[], &[])),
        zip_encoding: "auto".into(),
        bsdtar: None,
    };
    let s = jxl_tool::repair::run(&[out.clone()], &o, &mut |_| {});
    assert_eq!((s.checked, s.no_original), (2, 2));

    o.dry_run = false;
    o.sources = Some(src.clone());
    let mut events = Vec::new();
    let s = jxl_tool::repair::run(&[out.clone()], &o, &mut |e| events.push(format!("{e:?}")));
    assert_eq!((s.checked, s.fixed, s.no_original, s.errors), (2, 2, 0, 0), "{events:#?}");
    assert_eq!((s.icc, s.iptc), (2, 2), "{events:#?}");
    for (f, name) in [(out.join("Trip").join("a.jxl"), "a"), (out.join("Pics").join("p1.jxl"), "p1")] {
        let b = std::fs::read(&f).unwrap();
        assert_eq!(orig_icc(&djxl, &workdir("repair-sources-out"), &b, name), icc, "{}", f.display());
        let x = String::from_utf8(jxlfile::xmp(&jxlfile::container::parse(&b).unwrap()).unwrap()).unwrap();
        assert_eq!(jxl_tool::iptc::from_xmp(&x).unwrap(), city);
    }
    // The sources stay as they were.
    assert_eq!(std::fs::read(src.join("Trip").join("a.jpg")).unwrap(), a_jpg);
    if std::env::var_os("JXLTOOL_KEEP_TEST").is_none() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}
