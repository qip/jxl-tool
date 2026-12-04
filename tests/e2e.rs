//! End-to-end tests through the engine. Fixtures are generated at test time; every test is
//! skipped (passes with a note) when cjxl/djxl are not installed.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use jxl_tool::config::{GateAction, OriginalsPolicy, Settings, ToolPaths};
use jxl_tool::engine::{AddOptions, Engine, EngineOptions, JobStatus, JobView};
use jxl_tool::report::ItemResult;
use jxl_tool::tools::Tools;

// ---------------------------------------------------------------- harness

fn tools() -> Option<Tools> {
    let t = Tools::discover(&ToolPaths::default());
    if t.cjxl.path.is_some() && t.djxl.path.is_some() {
        Some(t)
    } else {
        eprintln!("cjxl/djxl not found on PATH; skipping");
        None
    }
}

/// A fresh, empty directory for one test. The config dir is shared and set once, so saved
/// passwords, queue and rates never touch the user's real config.
fn workdir(name: &str) -> PathBuf {
    static ONCE: std::sync::Once = std::sync::Once::new();
    let base = std::env::temp_dir().join("jxl-tool-tests");
    ONCE.call_once(|| {
        std::fs::create_dir_all(base.join("config")).unwrap();
        // SAFETY: set once before any engine starts; tests only read it afterwards.
        unsafe { std::env::set_var("JXL_TOOL_CONFIG_DIR", base.join("config")) };
    });
    let d = base.join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn settings() -> Settings {
    let mut s = Settings::default();
    s.use_saved_passwords = false;
    s.perf.workers = 2;
    s
}

fn run(s: Settings, paths: &[&Path], o: AddOptions) -> (Vec<JobView>, Vec<ItemResult>) {
    let (engine, _events) = Engine::new(s, EngineOptions { interactive: false, persist_queue: false, restore_queue: false });
    for p in paths {
        engine.add_path(p, o.clone()).unwrap();
    }
    engine.start();
    assert!(engine.wait_idle(Some(Duration::from_secs(180))), "engine did not finish in time");
    let jobs = engine.snapshot().jobs;
    let results = engine.results();
    engine.shutdown();
    (jobs, results)
}

fn djxl_to(tools: &Tools, jxl: &[u8], fmt: &str) -> Vec<u8> {
    use std::process::{Command, Stdio};
    let mut c = Command::new(tools.djxl.path.as_ref().unwrap())
        .args(["-", "-", "--output_format", fmt])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = c.stdin.take().unwrap();
    let data = jxl.to_vec();
    let feeder = std::thread::spawn(move || stdin.write_all(&data));
    let out = c.wait_with_output().unwrap();
    feeder.join().unwrap().unwrap();
    assert!(out.status.success(), "djxl failed");
    out.stdout
}

/// The top-level boxes of a JXL container file: (type, payload).
fn jxl_boxes(d: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 8 <= d.len() {
        let mut size = u32::from_be_bytes(d[i..i + 4].try_into().unwrap()) as u64;
        let t: [u8; 4] = d[i + 4..i + 8].try_into().unwrap();
        let mut hdr = 8;
        if size == 1 {
            size = u64::from_be_bytes(d[i + 8..i + 16].try_into().unwrap());
            hdr = 16;
        } else if size == 0 {
            size = (d.len() - i) as u64;
        }
        let end = (i + size as usize).min(d.len());
        out.push((t, d[i + hdr..end].to_vec()));
        i = end;
    }
    out
}

fn mtime(p: &Path) -> SystemTime {
    std::fs::metadata(p).unwrap().modified().unwrap()
}

// ---------------------------------------------------------------- fixtures

fn gradient(w: u32, h: u32) -> image::RgbImage {
    image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x * 255 / w) as u8, (y * 255 / h) as u8, ((x + y) % 256) as u8]))
}

fn noise(w: u32, h: u32, mut seed: u32) -> image::RgbImage {
    image::RgbImage::from_fn(w, h, |_, _| {
        let mut px = [0u8; 3];
        for c in &mut px {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *c = seed as u8;
        }
        image::Rgb(px)
    })
}

fn png(img: &image::RgbImage) -> Vec<u8> {
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(img.clone()).write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
    out
}

/// Baseline JPEG with a minimal Exif APP1 segment spliced in after SOI.
fn jpeg_with_exif(img: &image::RgbImage) -> Vec<u8> {
    let mut j = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut j, 90).encode_image(img).unwrap();
    let mut payload = b"Exif\0\0".to_vec();
    // Little-endian TIFF header, one IFD with zero entries, no next IFD.
    payload.extend_from_slice(b"II*\0\x08\0\0\0\0\0\0\0\0\0");
    let mut out = j[..2].to_vec();
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(&j[2..]);
    out
}

/// Zip with every entry dated 2020-01-02 03:04:06 (DOS time, local), optionally AES-256 encrypted.
fn write_zip(path: &Path, entries: &[(&str, Vec<u8>)], password: Option<&str>) {
    use zip::write::SimpleFileOptions;
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let dt = zip::DateTime::from_date_and_time(2020, 1, 2, 3, 4, 6).unwrap();
    for (name, data) in entries {
        let mut o = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored).last_modified_time(dt);
        if let Some(pw) = password {
            o = o.with_aes_encryption(zip::AesMode::Aes256, pw);
        }
        z.start_file(*name, o).unwrap();
        z.write_all(data).unwrap();
    }
    z.finish().unwrap();
}

fn local(t: SystemTime) -> chrono::NaiveDateTime {
    chrono::DateTime::<chrono::Local>::from(t).naive_local()
}

fn no_partials(dir: &Path) {
    for e in walkdir::WalkDir::new(dir) {
        let n = e.unwrap().file_name().to_string_lossy().to_string();
        assert!(!n.ends_with(".jxl-partial") && !n.ends_with(".tmp~"), "leftover {n}");
    }
}

// ---------------------------------------------------------------- tests

#[test]
fn folder_png_and_jpeg() {
    let Some(tools) = tools() else { return };
    let d = workdir("folder");
    let src = d.join("pics");
    std::fs::create_dir_all(&src).unwrap();
    let jpg = jpeg_with_exif(&gradient(96, 64));
    std::fs::write(src.join("a.png"), png(&gradient(64, 48))).unwrap();
    std::fs::write(src.join("b.jpg"), &jpg).unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    for f in ["a.png", "b.jpg"] {
        filetime::set_file_mtime(src.join(f), filetime::FileTime::from_system_time(old)).unwrap();
    }

    let (jobs, results) = run(settings(), &[&src], AddOptions::default());
    assert_eq!(jobs[0].status, JobStatus::Done, "{:?}", jobs[0].note);
    assert_eq!(results.iter().filter(|r| r.outcome.label() == "converted").count(), 2);

    // JPEG: lossless transcode reconstructs the identical file, Exif carried along.
    let bj = std::fs::read(src.join("b.jxl")).unwrap();
    assert_eq!(djxl_to(&tools, &bj, "jpg"), jpg, "JPEG not reconstructed bit-exact");
    // A plain Exif box (not Brotli-compressed into `brob`, which many readers can't open).
    let boxes = jxl_boxes(&bj);
    let exif = boxes.iter().find(|(t, _)| t == b"Exif").unwrap_or_else(|| panic!("no plain Exif box: {:?}", boxes.iter().map(|(t, _)| String::from_utf8_lossy(t).to_string()).collect::<Vec<_>>()));
    assert!(exif.1[4..].starts_with(b"II*\0") || exif.1[4..].starts_with(b"MM\0*"), "Exif box without a TIFF header");
    assert!(!boxes.iter().any(|(t, _)| t == b"brob"), "metadata Brotli-compressed");

    // PNG: lossless pixels and original mtime.
    let aj = std::fs::read(src.join("a.jxl")).unwrap();
    let decoded = image::load_from_memory(&djxl_to(&tools, &aj, "png")).unwrap().to_rgb8();
    assert_eq!(decoded, gradient(64, 48));
    assert_eq!(mtime(&src.join("a.jxl")), old);
    assert!(src.join("a.png").exists(), "originals are kept by default");
    no_partials(&d);
}

#[test]
fn archive_to_folder_with_smart_root_and_entry_times() {
    if tools().is_none() {
        return;
    }
    let d = workdir("archive");
    let zip_path = d.join("book.cbz");
    write_zip(
        &zip_path,
        &[("Book/p1.png", png(&gradient(40, 30))), ("Book/sub/p2.png", png(&gradient(30, 40))), ("Book/info.txt", b"hello".to_vec())],
        None,
    );

    let (jobs, _) = run(settings(), &[&zip_path], AddOptions::default());
    assert_eq!(jobs[0].status, JobStatus::Done, "{:?}", jobs[0].note);
    let out = d.join("Book");
    assert!(out.join("p1.jxl").is_file() && out.join("sub").join("p2.jxl").is_file());
    assert_eq!(std::fs::read(out.join("info.txt")).unwrap(), b"hello");
    let want = chrono::NaiveDate::from_ymd_opt(2020, 1, 2).unwrap().and_hms_opt(3, 4, 6).unwrap();
    assert_eq!(local(mtime(&out.join("p1.jxl"))), want, "entry time not kept");
    assert!(zip_path.exists(), "archive kept by default");
    no_partials(&d);
}

#[test]
fn encrypted_zip_needs_password_then_succeeds() {
    if tools().is_none() {
        return;
    }
    let d = workdir("encrypted");
    let zip_path = d.join("locked.zip");
    write_zip(&zip_path, &[("x.png", png(&gradient(32, 32))), ("y.png", png(&gradient(48, 16)))], Some("s3cret"));

    let (jobs, _) = run(settings(), &[&zip_path], AddOptions::default());
    assert_eq!(jobs[0].status, JobStatus::NeedsPassword);
    assert!(!d.join("locked").exists(), "no output without the password");
    no_partials(&d);

    let o = AddOptions { passwords: vec!["wrong".into(), "s3cret".into()], ..Default::default() };
    let (jobs, results) = run(settings(), &[&zip_path], o);
    assert_eq!(jobs[0].status, JobStatus::Done, "{:?}", jobs[0].note);
    assert!(d.join("locked").join("x.jxl").is_file() && d.join("locked").join("y.jxl").is_file());
    let dump = format!("{:?}", results);
    assert!(!dump.contains("s3cret"), "password leaked into results");
}

#[test]
fn gate_skips_incompressible_archive() {
    if tools().is_none() {
        return;
    }
    let d = workdir("gate");
    let zip_path = d.join("noise.zip");
    let entries: Vec<(String, Vec<u8>)> = (0..4).map(|i| (format!("n{i}.png"), png(&noise(96, 96, 7 + i)))).collect();
    let entries: Vec<(&str, Vec<u8>)> = entries.iter().map(|(n, b)| (n.as_str(), b.clone())).collect();
    write_zip(&zip_path, &entries, None);

    let mut s = settings();
    s.gate.enabled = true;
    s.gate.min_saving_pct = 10.0;
    s.gate.action = GateAction::Skip;
    let (jobs, _) = run(s, &[&zip_path], AddOptions::default());
    assert_eq!(jobs[0].status, JobStatus::Skipped, "{:?}", jobs[0].note);
    assert!(jobs[0].note.starts_with("low gain"), "{}", jobs[0].note);
    assert!(!d.join("noise").exists(), "skipped archive must not be extracted");
    assert!(zip_path.exists());
    no_partials(&d);
}

/// The bsdtar fallback (used for formats without a built-in reader) driven directly on zips,
/// which bsdtar also reads: early stop, full read, and passwords.
#[test]
fn bsdtar_fallback_reader() {
    use jxl_tool::passwords::PasswordCtx;
    use jxl_tool::source::bsdtar::BsdtarReader;
    use jxl_tool::source::{ArchiveRead, Flow, SourceError};
    use std::sync::Arc;

    let Some(exe) = Tools::discover(&ToolPaths::default()).bsdtar.path else {
        eprintln!("bsdtar not found; skipping");
        return;
    };
    let d = workdir("bsdtar");
    let files: Vec<(String, Vec<u8>)> = (0..6).map(|i| (format!("p{i}.png"), png(&noise(64, 64, 3 + i)))).collect();
    let refs: Vec<(&str, Vec<u8>)> = files.iter().map(|(n, b)| (n.as_str(), b.clone())).collect();
    let plain = d.join("plain.zip");
    write_zip(&plain, &refs, None);

    let read_all = |r: &mut BsdtarReader| {
        let mut got = Vec::new();
        r.read(&|_| true, &mut |i, b| {
            got.push((i.name.clone(), b));
            Ok(Flow::Continue)
        })
        .map(|_| got)
    };

    // Stopping after the first entry cuts bsdtar off mid-stream; that is not an error.
    let ctx = Arc::new(PasswordCtx::new(&[], &[]));
    let mut r = BsdtarReader::new(exe.clone(), plain.clone(), ctx.clone());
    assert_eq!(r.list().unwrap().file_count(), 6);
    let mut n = 0;
    r.read(&|_| true, &mut |_, _| {
        n += 1;
        Ok(Flow::Stop)
    })
    .unwrap();
    assert_eq!(n, 1);
    let got = read_all(&mut r).unwrap();
    assert_eq!(got.len(), 6);
    assert_eq!(got[2], files[2]);

    // A password remembered from another archive of the job doesn't break an unencrypted one.
    ctx.set_found("from-another-archive");
    let mut r = BsdtarReader::new(exe.clone(), plain, ctx);
    r.list().unwrap();
    assert_eq!(read_all(&mut r).unwrap().len(), 6);

    // ZipCrypto: libarchive reads it without a crypto library.
    let enc = d.join("enc.zip");
    {
        use zip::unstable::write::FileOptionsExt;
        let mut z = zip::ZipWriter::new(std::fs::File::create(&enc).unwrap());
        for (name, data) in &files[..2] {
            let o = zip::write::SimpleFileOptions::default().with_deprecated_encryption(b"s3cret").unwrap();
            z.start_file(name.as_str(), o).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap();
    }
    let mut r = BsdtarReader::new(exe.clone(), enc.clone(), Arc::new(PasswordCtx::new(&[], &[])));
    match r.list() {
        // Windows tar.exe can't take a password from a pipe: a clear error, not "needs password".
        Err(SourceError::Other(m)) if cfg!(windows) => assert!(m.contains("password"), "{m}"),
        Err(SourceError::NeedsPassword) if cfg!(unix) => {}
        other => panic!("unexpected: {:?}", other.map(|l| l.file_count())),
    }
    if cfg!(unix) {
        let ctx = Arc::new(PasswordCtx::new(&["wrong".into(), "s3cret".into()], &[]));
        let mut r = BsdtarReader::new(exe, enc, ctx.clone());
        assert_eq!(r.list().unwrap().file_count(), 2);
        assert_eq!(ctx.found().as_deref(), Some("s3cret"));
        let got = read_all(&mut r).unwrap();
        assert_eq!(got, files[..2].to_vec());
    }
    no_partials(&d);
}

#[test]
fn delete_originals_after_verification() {
    if tools().is_none() {
        return;
    }
    let d = workdir("delete");
    std::fs::write(d.join("c.png"), png(&gradient(50, 50))).unwrap();
    let mut s = settings();
    s.originals.policy = OriginalsPolicy::Delete;
    s.originals.verify = true;
    let (jobs, results) = run(s, &[&d.join("c.png")], AddOptions::default());
    assert_eq!(jobs[0].status, JobStatus::Done, "{:?}", jobs[0].note);
    assert!(d.join("c.jxl").is_file());
    assert!(!d.join("c.png").exists(), "original should be deleted");
    assert!(results.iter().all(|r| r.verified), "result must be verified before deleting");
}

fn failed_store() -> PathBuf {
    jxl_tool::config::config_dir().join("failed_outputs.json")
}

fn failed_paths() -> Vec<PathBuf> {
    let t = std::fs::read_to_string(failed_store()).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or(serde_json::json!({ "paths": [] }));
    v["paths"].as_array().unwrap().iter().map(|p| PathBuf::from(p.as_str().unwrap())).collect()
}

fn set_failed_paths(paths: &[PathBuf]) {
    std::fs::write(failed_store(), serde_json::json!({ "paths": paths }).to_string()).unwrap();
}

#[test]
fn existing_archive_folder_is_checked_file_by_file() {
    if tools().is_none() {
        return;
    }
    let d = workdir("resume");
    let zip_path = d.join("book.cbz");
    // A PNG signature and header, then nothing: cjxl fails on it.
    let mut bad = png(&gradient(20, 20));
    bad.truncate(40);
    write_zip(
        &zip_path,
        &[
            ("Book/p1.png", png(&gradient(40, 30))),
            ("Book/p2.png", png(&gradient(30, 40))),
            ("Book/p3.png", png(&gradient(36, 20))),
            ("Book/noise.png", png(&noise(24, 24, 7))),
            ("Book/bad.png", bad.clone()),
            ("Book/info.txt", b"hello".to_vec()),
        ],
        None,
    );
    let out = d.join("Book");
    let names = |results: &[ItemResult], outcome: &str| -> Vec<String> {
        let mut v: Vec<String> = results.iter().filter(|r| r.outcome.label() == outcome).map(|r| r.name.rsplit('/').next().unwrap().to_string()).collect();
        v.sort();
        v
    };

    // First run: the bad image's original is written instead and remembered as failed.
    let (jobs, results) = run(settings(), &[&zip_path], AddOptions::default());
    assert_eq!(jobs[0].status, JobStatus::DoneWithErrors, "{:?}", jobs[0].note);
    assert_eq!(names(&results, "failed"), ["bad.png"]);
    assert_eq!(std::fs::read(out.join("bad.png")).unwrap(), bad);
    assert!(out.join("p1.jxl").is_file() && out.join("p2.jxl").is_file() && out.join("p3.jxl").is_file());
    // Noise doesn't compress: its original is kept on purpose (not a failure).
    assert_eq!(names(&results, "kept original"), ["noise.png"]);
    assert!(out.join("noise.png").is_file() && !out.join("noise.jxl").exists());
    assert!(failed_paths().iter().any(|p| p.ends_with("bad.png")), "failed original not recorded");
    no_partials(&d);

    // Checked again with two files gone: only those and the failed image are processed; what is
    // there is left alone.
    std::fs::remove_file(out.join("p2.jxl")).unwrap();
    std::fs::remove_file(out.join("info.txt")).unwrap();
    std::fs::write(out.join("p1.jxl"), b"left alone").unwrap();
    let (jobs, results) = run(settings(), &[&zip_path], AddOptions::default());
    assert_eq!(jobs[0].status, JobStatus::DoneWithErrors, "{:?}", jobs[0].note);
    assert_eq!(names(&results, "converted"), ["p2.png"]);
    assert_eq!(names(&results, "copied"), ["info.txt"]);
    assert_eq!(names(&results, "failed"), ["bad.png"]);
    assert!(names(&results, "kept original").is_empty(), "kept-on-purpose original was redone");
    assert_eq!(std::fs::read(out.join("p1.jxl")).unwrap(), b"left alone");
    assert!(out.join("p2.jxl").is_file() && out.join("info.txt").is_file());
    assert!(!d.join("Book (2)").exists(), "must complete the existing folder, not make another");
    no_partials(&d);

    // An image recorded as failed that converts now replaces its original copy.
    std::fs::remove_file(out.join("p3.jxl")).unwrap();
    std::fs::write(out.join("p3.png"), png(&gradient(36, 20))).unwrap();
    let mut recorded = failed_paths();
    recorded.push(out.join("p3.png"));
    set_failed_paths(&recorded);
    let (_, results) = run(settings(), &[&zip_path], AddOptions::default());
    assert_eq!(names(&results, "converted"), ["p3.png"]);
    assert!(out.join("p3.jxl").is_file() && !out.join("p3.png").exists(), "stale original not replaced");
    assert!(!failed_paths().iter().any(|p| p.ends_with("p3.png")));

    // Nothing missing and nothing recorded as failed: skipped without converting anything.
    // An original that is there without a failure record was kept on purpose (not redone).
    set_failed_paths(&[]);
    let (jobs, results) = run(settings(), &[&zip_path], AddOptions::default());
    assert_eq!(jobs[0].status, JobStatus::Done, "{:?}", jobs[0].note);
    assert!(names(&results, "converted").is_empty() && names(&results, "failed").is_empty());
    assert!(results.iter().any(|r| r.note.contains("already converted")), "{results:?}");
    no_partials(&d);
}

#[test]
fn scanning_and_compression_are_timed_apart() {
    if tools().is_none() {
        return;
    }
    let dir = workdir("scan_then_compress");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..3 {
        std::fs::write(src.join(format!("p{i}.png")), png(&gradient(160, 120))).unwrap();
    }
    let mut s = settings();
    s.output.out_dir = Some(dir.join("out"));
    let (engine, _events) = Engine::new(s, EngineOptions { interactive: false, persist_queue: false, restore_queue: false });
    // Readers wait while items are being added (and while scans run): the job is started but
    // its clock doesn't run and it says why.
    let hold = engine.hold_reads();
    engine.add_path(&src, AddOptions::default()).unwrap();
    engine.start();
    let waited = |f: &dyn Fn(&JobView) -> bool| {
        let t = std::time::Instant::now();
        while t.elapsed() < Duration::from_secs(10) {
            if f(&engine.snapshot().jobs[0]) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    };
    assert!(waited(&|j| j.note == "waiting for scans to finish"), "job doesn't say it waits for scans");
    std::thread::sleep(Duration::from_millis(400));
    let j = engine.snapshot().jobs[0].clone();
    assert_eq!(j.elapsed, 0.0, "time waiting for scans counted as compression time");
    assert!(j.eta_secs.is_some(), "the scanned job has a compression estimate");
    drop(hold);
    assert!(engine.wait_idle(Some(Duration::from_secs(120))));
    let snap = engine.snapshot();
    let j = &snap.jobs[0];
    assert_eq!(j.stats.converted, 3);
    assert!(j.note.is_empty(), "stale note: {}", j.note);
    assert!(j.elapsed > 0.0 && j.elapsed < 60.0);
    assert_eq!((snap.scans_pending, snap.scan_eta_secs), (0, None));
    engine.shutdown();
}

#[test]
fn pausing_freezes_elapsed_time_and_speed() {
    if tools().is_none() {
        return;
    }
    let dir = workdir("pause_clock");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..60 {
        std::fs::write(src.join(format!("p{i:02}.png")), png(&noise(320, 240, i + 1))).unwrap();
    }
    let mut s = settings();
    s.output.out_dir = Some(dir.join("out"));
    let (engine, _events) = Engine::new(s, EngineOptions { interactive: false, persist_queue: false, restore_queue: false });
    engine.add_path(&src, AddOptions::default()).unwrap();
    engine.start();
    let until = |f: &dyn Fn() -> bool| {
        let t = std::time::Instant::now();
        while t.elapsed() < Duration::from_secs(60) {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    };
    // Speed shows after 1 s of encoding.
    assert!(until(&|| engine.snapshot().encode_secs > 1.1), "nothing converted");
    engine.pause();
    // Encodes already running finish; then nothing works and the clocks stand still.
    assert!(until(&|| engine.snapshot().jobs[0].in_flight == 0));
    let a = engine.snapshot();
    std::thread::sleep(Duration::from_millis(700));
    let b = engine.snapshot();
    assert!(a.jobs[0].stats.images() < 60, "finished before the pause took effect");
    assert_eq!(a.jobs[0].elapsed, b.jobs[0].elapsed, "job clock ran while paused");
    assert_eq!(a.bytes_per_sec, b.bytes_per_sec, "average speed changed while paused");
    assert!(a.bytes_per_sec > 0.0);
    engine.resume();
    assert!(engine.wait_idle(Some(Duration::from_secs(120))));
    let c = engine.snapshot();
    assert_eq!(c.jobs[0].stats.images(), 60);
    assert!(c.jobs[0].elapsed > b.jobs[0].elapsed);
    engine.shutdown();
}

/// A zip cut short inside its last file (no central directory, no EOCD).
fn cut_zip(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let p = std::env::temp_dir().join(format!("jxl-tool-cut-{}.zip", std::process::id()));
    write_zip(&p, entries, None);
    let z = std::fs::read(&p).unwrap();
    let _ = std::fs::remove_file(&p);
    let e = z.len() - 22;
    let directory = u32::from_le_bytes(z[e + 16..e + 20].try_into().unwrap()) as usize;
    z[..directory - 30].to_vec()
}

/// Damaged archives in a folder job, read as far as they go, with every loss in the job's counts:
/// - a zip with one damaged entry: the others converted, that one failed;
/// - a zip cut short (no central directory: "Could not find EOCD"), also nested in another zip:
///   read from its local headers, the files before the cut converted, the cut one failed;
/// - a tar that breaks partway through: what came before the break converted and kept.
/// Each damaged archive is one archive error.
#[test]
fn damaged_archives_are_counted_and_the_rest_converted() {
    if tools().is_none() {
        return;
    }
    let d = workdir("damaged");
    let src = d.join("2019");
    std::fs::create_dir_all(&src).unwrap();
    // A stored entry whose data no longer matches its CRC.
    let damaged = png(&gradient(30, 30));
    let crc_zip = src.join("crc.zip");
    write_zip(
        &crc_zip,
        &[
            ("a.png", png(&gradient(40, 30))),
            ("b.png", damaged.clone()),
            ("c.png", png(&gradient(30, 40))),
            ("readme.txt", b"hello".to_vec()),
        ],
        None,
    );
    let mut z = std::fs::read(&crc_zip).unwrap();
    let at = z.windows(damaged.len()).position(|w| w == damaged.as_slice()).unwrap() + damaged.len() / 2;
    z[at] ^= 0xff;
    std::fs::write(&crc_zip, &z).unwrap();
    // Cut short inside its last file: "Could not find EOCD".
    std::fs::write(src.join("cut.zip"), cut_zip(&[("x.png", png(&gradient(20, 20))), ("y.png", png(&gradient(24, 20)))])).unwrap();
    // The same, nested in an intact zip.
    let inner = cut_zip(&[("i1.png", png(&gradient(22, 20))), ("i2.png", png(&gradient(20, 22)))]);
    write_zip(&src.join("outer.zip"), &[("inner.zip", inner)], None);
    // The second header's checksum is wrong: reading stops there.
    let first = png(&gradient(20, 30));
    let mut t = tar::Builder::new(Vec::new());
    for (name, data) in [("t1.png", first.clone()), ("t2.png", png(&gradient(30, 20)))] {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(1_600_000_000);
        h.set_cksum();
        t.append_data(&mut h, name, data.as_slice()).unwrap();
    }
    let mut tb = t.into_inner().unwrap();
    tb[512 + first.len().div_ceil(512) * 512 + 148] ^= 0x01;
    std::fs::write(src.join("broken.tar"), &tb).unwrap();

    let (jobs, results) = run(settings(), &[&src], AddOptions::default());
    let j = &jobs[0];
    assert_eq!(j.status, JobStatus::DoneWithErrors, "{:?}", j.note);
    let mut converted: Vec<&str> = results.iter().filter(|r| r.outcome.label() == "converted").map(|r| r.name.rsplit(['/', ' ']).next().unwrap()).collect();
    converted.sort();
    assert_eq!(converted, ["a.png", "c.png", "i1.png", "t1.png", "x.png"]);
    let failed = |name: &str| results.iter().find(|r| r.outcome.label() == "failed" && r.name.ends_with(name)).map(|r| r.note.clone()).unwrap_or_default();
    assert!(failed("b.png").contains("CRC"), "{results:?}");
    assert!(failed("y.png").contains("cut off") && failed("i2.png").contains("cut off"), "{results:?}");
    // cut.zip, inner.zip and broken.tar.
    assert_eq!((j.stats.converted, j.stats.failed, j.stats.archive_errors), (5, 3, 3), "{:?}", j.stats);
    // The damaged entry is left out; the rest of its archive is there.
    let crc_out = src.join("crc");
    assert!(crc_out.join("a.jxl").is_file() && crc_out.join("c.jxl").is_file() && crc_out.join("readme.txt").is_file());
    assert!(!crc_out.join("b.jxl").exists() && !crc_out.join("b.png").exists());
    // What came before each break is kept.
    assert!(src.join("broken").join("t1.jxl").is_file());
    assert!(src.join("cut").join("x.jxl").is_file() && !src.join("cut").join("y.jxl").exists());
    // outer.zip holds only the nested archive: its folder is the output (smart root).
    assert!(src.join("inner").join("i1.jxl").is_file() && !src.join("inner").join("i2.jxl").exists());
    // Damaged archives are never removed.
    assert!(src.join("cut.zip").is_file() && src.join("outer.zip").is_file() && crc_zip.is_file());
    no_partials(&d);
}

/// Closing the GUI drops jobs that are done, but a job that finished with errors comes back on
/// the next start as it ended (counts, and its error lines in the log), and can be retried.
#[test]
fn jobs_done_with_errors_are_kept_across_a_restart() {
    if tools().is_none() {
        return;
    }
    use jxl_tool::engine::{Event, LogLevel};
    let d = workdir("keep_errors");
    let queue = std::env::temp_dir().join("jxl-tool-tests").join("config").join("queue.json");
    let _ = std::fs::remove_file(&queue);
    let damaged = png(&gradient(30, 30));
    let zip_path = d.join("book.zip");
    write_zip(&zip_path, &[("a.png", png(&gradient(40, 30))), ("b.png", damaged.clone())], None);
    let mut z = std::fs::read(&zip_path).unwrap();
    let at = z.windows(damaged.len()).position(|w| w == damaged.as_slice()).unwrap() + damaged.len() / 2;
    z[at] ^= 0xff;
    std::fs::write(&zip_path, &z).unwrap();
    let good = d.join("good.png");
    std::fs::write(&good, png(&gradient(32, 32))).unwrap();
    let persist = |restore| EngineOptions { interactive: true, persist_queue: true, restore_queue: restore };
    let logs = |rx: &crossbeam_channel::Receiver<Event>| -> Vec<(LogLevel, String)> {
        rx.try_iter().filter_map(|e| if let Event::Log { level, msg, .. } = e { Some((level, msg)) } else { None }).collect()
    };

    // First session: one job ends with errors, the other is done.
    let (engine, _rx) = Engine::new(settings(), persist(false));
    engine.add_path(&zip_path, AddOptions::default()).unwrap();
    engine.add_path(&good, AddOptions::default()).unwrap();
    engine.start();
    assert!(engine.wait_idle(Some(Duration::from_secs(120))));
    let before = engine.snapshot().jobs;
    assert_eq!(before.iter().map(|j| j.status).collect::<Vec<_>>(), [JobStatus::DoneWithErrors, JobStatus::Done]);
    engine.shutdown();

    // Next start: only the job with errors, finished as it was, its errors in the log again.
    let (engine, rx) = Engine::new(settings(), persist(true));
    let jobs = engine.snapshot().jobs;
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    let j = &jobs[0];
    assert_eq!((j.status, j.path.clone()), (JobStatus::DoneWithErrors, zip_path.clone()));
    assert_eq!((j.stats.converted, j.stats.failed), (1, 1), "{:?}", j.stats);
    assert!(j.elapsed > 0.0);
    let lines = logs(&rx);
    assert!(lines.iter().any(|(_, m)| m.contains("kept from the last session") && m.contains("1 failed")), "{lines:?}");
    assert!(lines.iter().any(|(l, m)| *l == LogLevel::Error && m.contains("b.png") && m.contains("CRC")), "{lines:?}");

    // Retried: scanned again and run (the damaged file fails again; the rest is already there).
    engine.retry_job(j.id);
    engine.start();
    assert!(engine.wait_idle(Some(Duration::from_secs(120))));
    let j = engine.snapshot().jobs.remove(0);
    assert_eq!(j.status, JobStatus::DoneWithErrors);
    assert_eq!(j.stats.failed, 1);
    assert_eq!(j.files_total, Some(2), "scanned again");
    engine.shutdown();

    // Still kept, with this run's errors only.
    let (engine, rx) = Engine::new(settings(), persist(true));
    assert_eq!(engine.snapshot().jobs.len(), 1);
    let errors = logs(&rx).into_iter().filter(|(l, _)| *l == LogLevel::Error).count();
    assert_eq!(errors, 1, "errors of the last run, not piled up");
    engine.remove_jobs(&[engine.snapshot().jobs[0].id]);
    engine.shutdown();
    let _ = std::fs::remove_file(&queue);
}

type Snap = jxl_tool::engine::Snapshot;

fn until(engine: &Engine, f: &dyn Fn(&Snap) -> bool) -> Option<Snap> {
    let t = std::time::Instant::now();
    while t.elapsed() < Duration::from_secs(90) {
        let s = engine.snapshot();
        if f(&s) {
            return Some(s);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

fn queued(s: &Snap) -> usize {
    s.jobs.iter().filter(|j| j.status == JobStatus::Queued).count()
}

fn in_memory(s: &Snap) -> usize {
    s.jobs.iter().filter(|j| j.in_memory()).count()
}

fn add_all(engine: &Engine, files: &[PathBuf]) {
    for r in engine.add_paths(files, &AddOptions::default()) {
        r.unwrap();
    }
}

/// Loose files (one job each) are read in batches, one after another: until the read-ahead
/// memory is full, then nothing until the files waiting are down to the refill mark. A file
/// waiting there doesn't run its job's clock.
#[test]
fn loose_files_are_read_in_batches() {
    if tools().is_none() {
        return;
    }
    let dir = workdir("read_batches");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    // Noise doesn't compress (originals kept, nothing written): ~4.3 MB each, so 32 MiB hold 7
    // and the refill mark (20%, 6.7 MB) is one file waiting.
    let files: Vec<PathBuf> = (0..12)
        .map(|i| {
            let p = src.join(format!("n{i:02}.png"));
            std::fs::write(&p, png(&noise(1200, 1200, i + 7))).unwrap();
            p
        })
        .collect();
    let mut s = settings();
    s.perf.workers = 1;
    s.perf.memory_budget_mb = 32;
    s.perf.refill_pct = 20;
    s.profiles = jxl_tool::config::Profiles::lossless(4);
    s.output.out_dir = Some(dir.join("out"));
    let (engine, _events) = Engine::new(s, EngineOptions { interactive: false, persist_queue: false, restore_queue: false });
    add_all(&engine, &files);
    let started = std::time::Instant::now();
    engine.start();
    // The first batch: 7 files read, one of them encoding.
    let full = until(&engine, &|s| queued(s) == 5 && in_memory(s) >= 5).expect("first batch not read");
    assert!(full.mem_used <= 32 << 20, "over budget: {}", full.mem_used);
    // Drained to 2 waiting: still nothing more read.
    let drained = until(&engine, &|s| in_memory(s) <= 2).expect("not drained");
    assert_eq!(queued(&drained), 5, "files were read while the memory drained");
    // At the refill mark the next batch is read.
    until(&engine, &|s| queued(s) < 5).expect("next batch not read");
    assert!(engine.wait_idle(Some(Duration::from_secs(300))));
    let total = started.elapsed().as_secs_f64();
    let jobs = engine.snapshot().jobs;
    assert!(jobs.iter().all(|j| j.status == JobStatus::Done && j.stats.images() == 1 && j.stats.failed == 0));
    // The last files waited in memory for much of the run; their clocks ran only while they were
    // read and encoded.
    let last = jobs.iter().map(|j| j.elapsed).fold(0.0, f64::max);
    assert!(last < total / 2.0, "a job's clock ran while it waited: {last:.2}s of {total:.2}s");
    engine.shutdown();
}

/// Workers only encode; one writer writes the outputs in batches: held until the encoders are
/// done (the batch isn't reached here), or each at once with a write batch of 0.
#[test]
fn outputs_are_written_in_batches_by_one_writer() {
    if tools().is_none() {
        return;
    }
    let dir = workdir("write_batches");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let files: Vec<PathBuf> = (0..8)
        .map(|i| {
            let p = src.join(format!("g{i}.png"));
            std::fs::write(&p, png(&gradient(1500 + i, 1500))).unwrap();
            p
        })
        .collect();
    let jxls = |out: &Path| std::fs::read_dir(out).map(|d| d.filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "jxl")).count()).unwrap_or(0);
    for batch_mb in [256, 0] {
        let out = dir.join(format!("out{batch_mb}"));
        let mut s = settings();
        s.perf.workers = 1;
        s.perf.write_batch_mb = batch_mb;
        s.output.out_dir = Some(out.clone());
        let (engine, _events) = Engine::new(s, EngineOptions { interactive: false, persist_queue: false, restore_queue: false });
        add_all(&engine, &files);
        engine.start();
        if batch_mb > 0 {
            // Encoded outputs wait in the write queue; nothing is on disk yet.
            let s = until(&engine, &|s| s.jobs.iter().filter(|j| j.to_write()).count() >= 4).expect("outputs not queued");
            assert_eq!(jxls(&out), 0, "written before the batch");
            assert!(s.jobs.iter().all(|j| j.status != JobStatus::Done), "a job finished before its output was written");
            // Progress, speed and time left count them as done already (no jump at each batch).
            let done: u64 = s.jobs.iter().map(|j| j.files_done()).sum();
            assert!(done >= 4 && s.files_done >= 4 && s.in_done > 0, "{done} files / {} bytes counted", s.in_done);
        } else {
            // Written as they come: outputs on disk while files still wait to be encoded.
            until(&engine, &|s| jxls(&out) >= 1 && s.jobs.iter().any(|j| j.status != JobStatus::Done)).expect("outputs not written as they came");
        }
        assert!(engine.wait_idle(Some(Duration::from_secs(300))));
        let jobs = engine.snapshot().jobs;
        assert!(jobs.iter().all(|j| j.status == JobStatus::Done && j.stats.converted == 1), "{:?}", jobs.iter().map(|j| (j.status, j.stats.converted)).collect::<Vec<_>>());
        assert_eq!(jxls(&out), 8);
        // Converted outputs are complete JXL files.
        for i in 0..8 {
            let data = std::fs::read(out.join(format!("g{i}.jxl"))).unwrap();
            assert!(data.starts_with(&[0xff, 0x0a]) || data.starts_with(&[0, 0, 0, 0x0c, b'J', b'X', b'L', b' ']));
        }
        engine.shutdown();
    }
}

/// A probe encodes the number of samples asked for, picks the same files every time, and a
/// larger count keeps the earlier picks. Files already encoded with the same settings are reused,
/// also across compared settings that share a format group's options; an edited file isn't.
#[test]
fn probe_samples_are_fixed_and_reused() {
    if tools().is_none() {
        return;
    }
    let dir = workdir("probe_fixed");
    let src = dir.join("pics");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..20 {
        std::fs::write(src.join(format!("g{i:02}.png")), png(&gradient(32 + i, 32))).unwrap();
    }
    let (engine, _events) = Engine::new(settings(), EngineOptions { interactive: false, persist_queue: false, restore_queue: false });
    engine.add_path(&src, AddOptions::default()).unwrap();
    let id = engine.job_ids()[0];
    let probe = |variants: Vec<(String, jxl_tool::config::Profiles)>, n: usize| -> Vec<jxl_tool::probe::ProbeResult> {
        let want = variants.len().max(1);
        engine.probe_job(id, variants, n);
        let s = until(&engine, &|s| s.jobs.iter().any(|j| j.id == id && !j.probing && j.probe.as_ref().is_some_and(|r| r.len() == want && r[0].samples.len() == n)))
            .expect("probe did not finish");
        s.jobs.iter().find(|j| j.id == id).unwrap().probe.as_ref().unwrap().to_vec()
    };
    let names = |r: &jxl_tool::probe::ProbeResult| r.samples.iter().map(|x| x.name.clone()).collect::<std::collections::BTreeSet<_>>();
    let cached = |r: &jxl_tool::probe::ProbeResult| r.samples.iter().filter(|x| x.cached).count();

    let a = probe(Vec::new(), 3).remove(0);
    assert_eq!((names(&a).len(), cached(&a)), (3, 0));
    let again = probe(Vec::new(), 3).remove(0);
    assert_eq!(names(&again), names(&a), "the same count must pick the same files");
    assert_eq!(cached(&again), 3, "nothing should be encoded twice");
    assert_eq!(again.saving_pct, a.saving_pct);
    let b = probe(Vec::new(), 7).remove(0);
    assert!(names(&a).is_subset(&names(&b)), "{:?} not kept in {:?}", names(&a), names(&b));
    assert_eq!(cached(&b), 3);

    // Two settings that differ only in their JPEG options: the PNGs are encoded once.
    let base = jxl_tool::config::Profiles::lossless(7);
    let mut other = base.clone();
    other.jpeg = jxl_tool::config::Profiles::lossless(9).jpeg;
    let mut lossy = base.clone();
    lossy.lossless = jxl_tool::config::Profiles::lossless(3).lossless;
    let rs = probe(vec![("x".into(), base.clone()), ("y".into(), other), ("z".into(), lossy)], 7);
    assert_eq!(rs.iter().map(cached).collect::<Vec<_>>(), vec![7, 7, 0], "lossless e7 was probed above; e3 is new");

    // An edited file is encoded again.
    let first = src.join(std::path::Path::new(&a.samples[0].name).file_name().unwrap());
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&first, png(&gradient(40, 40))).unwrap();
    let c = probe(Vec::new(), 3).remove(0);
    assert_eq!(cached(&c), 2, "{:?}", c.samples.iter().map(|x| (&x.name, x.cached)).collect::<Vec<_>>());

    assert!(engine.probe_cache_len() > 0);
    engine.clear_probe_cache();
    assert_eq!(cached(&probe(Vec::new(), 3).remove(0)), 0);
    // Nothing was converted: probing doesn't start the job.
    assert_eq!(engine.snapshot().jobs[0].status, JobStatus::Queued);
    engine.shutdown();
}

/// A JPEG with an IPTC block (City) that its Exif doesn't have.
fn with_iptc_city(jpg: &[u8], city: &str) -> Vec<u8> {
    let mut iim = vec![0x1C, 2, 90, 0, city.len() as u8];
    iim.extend_from_slice(city.as_bytes());
    let mut irb = b"Photoshop 3.0\0".to_vec();
    irb.extend_from_slice(b"8BIM\x04\x04\0\0");
    irb.extend_from_slice(&(iim.len() as u32).to_be_bytes());
    irb.extend_from_slice(&iim);
    if iim.len() % 2 == 1 {
        irb.push(0);
    }
    // After the first segment (cjxl doesn't take a JPEG that starts with APP13).
    let first_end = 4 + u16::from_be_bytes([jpg[4], jpg[5]]) as usize;
    let mut out = jpg[..first_end].to_vec();
    out.extend_from_slice(&[0xFF, 0xED]);
    out.extend_from_slice(&((irb.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(&irb);
    out.extend_from_slice(&jpg[first_end..]);
    out
}

/// Originals are only removed when nothing was lost: a JPEG whose IPTC the lossy output can't
/// carry stays, and so does an archive holding one; the others go, and so do lossless
/// transcodes, whose IPTC comes back with the JPEG.
#[test]
fn originals_with_lost_metadata_are_kept() {
    if tools().is_none() {
        return;
    }
    let dir = workdir("keep_warned");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let plain = jpeg_with_exif(&gradient(64, 48));
    let iptc = with_iptc_city(&plain, "Kyoto");
    std::fs::write(src.join("plain.jpg"), &plain).unwrap();
    std::fs::write(src.join("iptc.jpg"), &iptc).unwrap();
    write_zip(&src.join("plain.zip"), &[("p.jpg", plain.clone())], None);
    write_zip(&src.join("iptc.zip"), &[("i.jpg", iptc.clone())], None);
    let mut s = settings();
    s.originals.policy = OriginalsPolicy::Delete;
    s.profiles = jxl_tool::config::builtin_presets()["Photo lossy d1.0"].clone();
    s.output.min_file_saving_pct = -1000.0;
    let (jobs, results) = run(s, &[&src], AddOptions::default());
    assert!(jobs.iter().all(|j| j.status == JobStatus::Done), "{:?}
{results:#?}", jobs.iter().map(|j| &j.status).collect::<Vec<_>>());
    let warned: Vec<&ItemResult> = results.iter().filter(|r| r.note.contains("IPTC")).collect();
    assert_eq!(warned.len(), 2, "{results:#?}");
    assert!(!src.join("plain.jpg").exists() && !src.join("plain.zip").exists(), "clean originals must go");
    assert!(src.join("iptc.jpg").exists() && src.join("iptc.zip").exists(), "originals with lost IPTC must stay");
    assert!(src.join("iptc.jxl").exists() && src.join("plain.jxl").exists());

    // A lossless transcode keeps the IPTC in its JPEG rebuild data: warned, but nothing is lost,
    // so the originals go.
    let src2 = dir.join("src2");
    std::fs::create_dir_all(&src2).unwrap();
    std::fs::write(src2.join("iptc.jpg"), &iptc).unwrap();
    write_zip(&src2.join("iptc.zip"), &[("i.jpg", iptc.clone())], None);
    let mut s = settings();
    s.originals.policy = OriginalsPolicy::Delete;
    let (jobs, results) = run(s, &[&src2], AddOptions::default());
    assert!(jobs.iter().all(|j| j.status == JobStatus::Done), "{results:#?}");
    assert_eq!(results.iter().filter(|r| r.note.contains("converted back to JPEG")).count(), 2, "{results:#?}");
    assert!(!src2.join("iptc.jpg").exists() && !src2.join("iptc.zip").exists(), "nothing lost: the originals go");
    assert!(src2.join("iptc.jxl").exists());
}
