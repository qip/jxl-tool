//! `jxl-repair`: fix JPEG XL files that were already written, in place, keeping their file
//! times and attributes (and their folder's modification time).
//!
//! - Brotli-compressed metadata boxes (`brob`) become plain `Exif` / `xml ` boxes.
//! - Lossy files whose ICC profile cjxl replaced by a built-in color space (other than sRGB)
//!   get the original's exact profile back, when the original is found.
//! - Optionally, the original's IPTC goes into the XMP (when it isn't already in Exif/XMP).
//!
//! Originals are looked up next to the file (same name, any image extension; `a.png.jxl` →
//! `a.png`) and, with `archives`, inside the archive an output folder was extracted from.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::PngTextPolicy;
use crate::convert;
use crate::decode::{self, Prepared};
use crate::formats::{self, ArchiveKind, Sniffed};
use crate::fsops::{sanitize_component, sanitize_rel_path};
use crate::jxlfile::{self, header::Color, JxlFile};
use crate::meta::{self, Attrs, Times};
use crate::passwords::PasswordCtx;
use crate::source::{self, ArchiveInput, Flow, OpenOptions};

pub struct Options {
    pub dry_run: bool,
    pub keep_icc: bool,
    pub iptc_to_xmp: bool,
    /// Look for originals inside archives next to the output folders.
    pub archives: bool,
    /// Where the originals are when the outputs were written to another folder (`--out`):
    /// the folder that corresponds to each path given to `run`.
    pub sources: Option<PathBuf>,
    pub passwords: Arc<PasswordCtx>,
    pub zip_encoding: String,
    pub bsdtar: Option<PathBuf>,
}

#[derive(Debug)]
pub enum Event {
    /// Rewritten (or would be, in a dry run): what changed.
    Fixed { path: PathBuf, what: String },
    Unchanged { path: PathBuf },
    Warn { path: PathBuf, msg: String },
    Error { path: PathBuf, msg: String },
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub checked: usize,
    pub fixed: usize,
    pub plain_boxes: usize,
    pub icc: usize,
    pub iptc: usize,
    /// Lossy files that got their JPEG original's XMP back.
    pub xmp: usize,
    /// Files that needed the original (for the ICC profile / IPTC) but it wasn't found.
    pub no_original: usize,
    pub errors: usize,
}

struct Pending {
    path: PathBuf,
    file: JxlFile,
    what: Vec<String>,
    warns: Vec<String>,
    needs_icc: bool,
    /// Lossy file without XMP: a JPEG original's XMP goes back in (cjxl drops it).
    needs_xmp: bool,
    width: u32,
    height: u32,
}

pub fn is_jxl(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("jxl"))
}

/// The .jxl files under `paths`, each with the folder it was found from (a file's own folder).
fn walk(paths: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    for p in paths {
        let p = &std::path::absolute(p).unwrap_or_else(|_| p.clone());
        if p.is_dir() {
            let mut v: Vec<PathBuf> = walkdir::WalkDir::new(p)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file() && is_jxl(e.path()))
                .map(|e| e.into_path())
                .collect();
            v.sort();
            out.extend(v.into_iter().map(|f| (f, p.clone())));
        } else {
            out.push((p.clone(), p.parent().map(Path::to_path_buf).unwrap_or_default()));
        }
    }
    out
}

pub struct Repair<'a> {
    o: &'a Options,
    report: &'a mut dyn FnMut(Event),
    pub summary: Summary,
    /// Folder → its modification/access time before we touched it.
    dir_times: HashMap<PathBuf, Times>,
    dir_lists: HashMap<PathBuf, Vec<PathBuf>>,
    archives: HashMap<PathBuf, Option<ArchiveIndex>>,
    /// Archive → (entry index → files waiting for that entry).
    deferred: HashMap<PathBuf, HashMap<usize, Vec<Pending>>>,
    /// The given path the current file was found from (mapped onto `Options::sources`).
    root: PathBuf,
}

struct ArchiveIndex {
    kind: ArchiveKind,
    /// Expected output path (normalized) → entry index.
    outputs: HashMap<String, usize>,
}

fn key(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    if cfg!(windows) { s.to_lowercase() } else { s }
}

impl<'a> Repair<'a> {
    pub fn new(o: &'a Options, report: &'a mut dyn FnMut(Event)) -> Self {
        Repair {
            o,
            report,
            summary: Summary::default(),
            dir_times: HashMap::new(),
            dir_lists: HashMap::new(),
            archives: HashMap::new(),
            deferred: HashMap::new(),
            root: PathBuf::new(),
        }
    }

    pub fn run(&mut self, paths: &[PathBuf]) {
        for (p, root) in walk(paths) {
            self.root = root;
            self.file(&p);
        }
        self.flush_archives();
        self.restore_dirs();
    }

    fn error(&mut self, path: &Path, msg: impl Into<String>) {
        self.summary.errors += 1;
        (self.report)(Event::Error { path: path.to_path_buf(), msg: msg.into() });
    }

    fn file(&mut self, path: &Path) {
        self.summary.checked += 1;
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => return self.error(path, format!("read: {e}")),
        };
        let mut file = match jxlfile::container::parse(&bytes) {
            Ok(f) => f,
            Err(e) => return self.error(path, e),
        };
        drop(bytes);
        let mut what = Vec::new();
        match jxlfile::plain_metadata(&mut file) {
            Ok(types) if !types.is_empty() => {
                self.summary.plain_boxes += 1;
                what.push(format!("plain {}", types.join(", ")));
            }
            Ok(_) => {}
            Err(e) => return self.error(path, format!("compressed metadata box: {e}")),
        }
        let layout = match jxlfile::layout(&file) {
            Ok(l) => l,
            Err(e) => return self.error(path, format!("codestream header: {e}")),
        };
        let needs_icc = self.o.keep_icc && !file.has(b"jbrd") && matches!(layout.color, Color::Enum { .. }) && !layout.color.is_srgb();
        let has_iptc = jxlfile::xmp(&file).is_some_and(|x| crate::iptc::from_xmp(&String::from_utf8_lossy(&x)).is_some());
        let needs_iptc = self.o.iptc_to_xmp && !has_iptc;
        let needs_xmp = !file.has(b"jbrd") && jxlfile::xmp(&file).is_none();
        let p = Pending { path: path.to_path_buf(), file, what, warns: Vec::new(), needs_icc, needs_xmp, width: layout.width, height: layout.height };
        if !needs_icc && !needs_iptc && !needs_xmp {
            return self.finish(p);
        }
        if let Some(src) = self.loose_original(path) {
            let jpeg = matches!(formats::guess_from_name(&src.to_string_lossy()), Sniffed::Image(formats::ImageKind::Jpeg));
            if !needs_icc && !needs_iptc && !jpeg {
                return self.finish(p); // only a JPEG's XMP is missing from lossy files
            }
            // A JPEG's metadata is all before the image data: read just the start.
            let read = if jpeg { read_jpeg_head(&src) } else { std::fs::read(&src) };
            match read {
                Ok(b) => {
                    let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let p = self.with_original(p, &name, &b);
                    return self.finish(p);
                }
                Err(e) => {
                    let mut p = p;
                    p.warns.push(format!("original {}: {e}", src.display()));
                    return self.finish(p);
                }
            }
        }
        if self.o.archives && (p.needs_icc || needs_iptc || p.needs_xmp) {
            if let Some((archive, index)) = self.archive_original(path) {
                self.deferred.entry(archive).or_default().entry(index).or_default().push(p);
                return;
            }
        }
        let mut p = p;
        if p.needs_icc || needs_iptc {
            self.summary.no_original += 1;
        }
        if p.needs_icc {
            p.warns.push("ICC profile not restored: original not found".into());
        }
        self.finish(p)
    }

    /// Apply the original's ICC profile / IPTC.
    fn with_original(&mut self, mut p: Pending, name: &str, bytes: &[u8]) -> Pending {
        let kind = match formats::sniff(name, bytes) {
            Sniffed::Image(k) => k,
            _ => {
                p.warns.push(format!("original {name} is not a supported image"));
                return p;
            }
        };
        if let Some((w, h)) = decode::dimensions(bytes) {
            if (w, h) != (p.width, p.height) && (h, w) != (p.width, p.height) {
                p.warns.push(format!("original {name} is {w}x{h}, not {}x{}: not used", p.width, p.height));
                return p;
            }
        }
        let fed = match decode::prepare(kind, bytes, PngTextPolicy::Xmp) {
            Prepared::Ready { data, .. } => data,
            Prepared::Skip(_) => std::borrow::Cow::Borrowed(bytes),
        };
        let mut m = convert::source_metadata(kind, bytes, &fed, p.needs_icc);
        if !self.o.iptc_to_xmp {
            m.iptc = None;
        }
        if !p.needs_xmp {
            m.xmp = None;
        }
        let fix = convert::apply_source_metadata(&mut p.file, &m, true);
        for n in &fix.notes {
            if n.starts_with("ICC") {
                self.summary.icc += 1;
            } else if n.starts_with("IPTC") {
                self.summary.iptc += 1;
            } else if n.starts_with("XMP") {
                self.summary.xmp += 1;
            }
        }
        p.what.extend(fix.notes);
        p.warns.extend(fix.warns);
        p
    }

    fn finish(&mut self, p: Pending) {
        for w in &p.warns {
            (self.report)(Event::Warn { path: p.path.clone(), msg: w.clone() });
        }
        if p.what.is_empty() {
            (self.report)(Event::Unchanged { path: p.path });
            return;
        }
        if !self.o.dry_run {
            if let Err(e) = self.write(&p.path, &p.file.to_bytes()) {
                return self.error(&p.path, format!("write: {e}"));
            }
        }
        self.summary.fixed += 1;
        (self.report)(Event::Fixed { path: p.path, what: p.what.join("; ") });
    }

    /// Replace the file's content; its times, attributes and its folder's times stay.
    fn write(&mut self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        let md = std::fs::metadata(path)?;
        let (times, attrs) = (Times::from_metadata(&md), Attrs::from_metadata(&md));
        if let Some(dir) = path.parent() {
            if !self.dir_times.contains_key(dir) {
                let t = Times::of(dir);
                self.dir_times.insert(dir.to_path_buf(), Times { created: None, ..t });
            }
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let tmp = path.with_file_name(format!("{name}.repair~"));
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            crate::ioprio::apply(&f);
            f.write_all(data)?;
            f.sync_all()?;
        }
        meta::clear_readonly(path);
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            let _ = meta::apply_attrs(path, &attrs);
            return Err(e);
        }
        meta::apply_times(path, &times)?;
        meta::apply_attrs(path, &attrs)?;
        Ok(())
    }

    fn restore_dirs(&mut self) {
        // Deepest first, so restoring a child doesn't disturb its parent again.
        let mut dirs: Vec<_> = self.dir_times.drain().collect();
        dirs.sort_by_key(|(d, _)| std::cmp::Reverse(d.components().count()));
        for (d, t) in dirs {
            let _ = meta::apply_times(&d, &t);
        }
    }

    fn list_dir(&mut self, dir: &Path) -> &Vec<PathBuf> {
        self.dir_lists.entry(dir.to_path_buf()).or_insert_with(|| {
            let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
                .map(|rd| rd.filter_map(|e| e.ok()).filter(|e| e.file_type().is_ok_and(|t| t.is_file())).map(|e| e.path()).collect())
                .unwrap_or_default();
            v.sort();
            v
        })
    }

    /// Where the original of `jxl` would be: beside it, then at the same place under `sources`.
    fn candidates(&self, jxl: &Path) -> Vec<PathBuf> {
        let mut v = vec![jxl.to_path_buf()];
        if let Some(src) = &self.o.sources {
            if let Ok(rel) = jxl.strip_prefix(&self.root) {
                let mapped = src.join(rel);
                if mapped != jxl {
                    v.push(mapped);
                }
            }
        }
        v
    }

    fn loose_original(&mut self, jxl: &Path) -> Option<PathBuf> {
        self.candidates(jxl).iter().find_map(|c| self.loose_original_at(c))
    }

    /// `a.jxl` → the one `a.<image ext>` beside it; `a.png.jxl` → `a.png`.
    fn loose_original_at(&mut self, jxl: &Path) -> Option<PathBuf> {
        let dir = jxl.parent()?.to_path_buf();
        let stem = jxl.file_stem()?.to_string_lossy().into_owned();
        let direct = dir.join(&stem);
        if matches!(formats::guess_from_name(&stem), Sniffed::Image(_)) && direct.is_file() {
            return Some(direct);
        }
        let want = stem.to_lowercase();
        let found: Vec<PathBuf> = self
            .list_dir(&dir)
            .iter()
            .filter(|p| !is_jxl(p))
            .filter(|p| p.file_stem().is_some_and(|s| s.to_string_lossy().to_lowercase() == want))
            .filter(|p| matches!(formats::guess_from_name(&p.to_string_lossy()), Sniffed::Image(_)))
            .cloned()
            .collect();
        if found.len() == 1 { found.into_iter().next() } else { None }
    }

    /// The archive (in this or a parent folder) whose extraction produced `jxl`, and the entry.
    fn archive_original(&mut self, jxl: &Path) -> Option<(PathBuf, usize)> {
        self.candidates(jxl).iter().find_map(|c| self.archive_original_at(c))
    }

    fn archive_original_at(&mut self, jxl: &Path) -> Option<(PathBuf, usize)> {
        let k = key(jxl);
        let dirs: Vec<PathBuf> = jxl.ancestors().skip(1).take(12).map(Path::to_path_buf).collect();
        for d in dirs {
            let archives: Vec<PathBuf> =
                self.list_dir(&d).iter().filter(|p| formats::archive_kind_from_name(&p.to_string_lossy()).is_some()).cloned().collect();
            for a in archives {
                if let Some(idx) = self.archive_index(&a) {
                    if let Some(&i) = idx.outputs.get(&k) {
                        return Some((a, i));
                    }
                }
            }
        }
        None
    }

    fn open_opts(&self) -> OpenOptions<'_> {
        OpenOptions { passwords: self.o.passwords.clone(), zip_encoding: &self.o.zip_encoding, bsdtar: self.o.bsdtar.as_deref(), rar_tmpfs: false }
    }

    fn archive_index(&mut self, a: &Path) -> Option<&ArchiveIndex> {
        if !self.archives.contains_key(a) {
            let idx = self.build_index(a);
            self.archives.insert(a.to_path_buf(), idx);
        }
        self.archives.get(a).and_then(|x| x.as_ref())
    }

    fn build_index(&self, a: &Path) -> Option<ArchiveIndex> {
        let name = a.file_name()?.to_string_lossy().into_owned();
        let kind = formats::archive_kind_from_name(&name)?;
        let mut r = source::open(kind, ArchiveInput::Path(a.to_path_buf()), &self.open_opts()).ok()?;
        let listing = r.list().ok()?;
        let q = a.parent()?.to_path_buf();
        let stem = sanitize_component(&formats::archive_stem(&name));
        // Smart root on: entries land under the archive's own top folder; off (or taken by
        // another archive): under a folder named after the archive.
        let mut bases = vec![q.join(&stem)];
        if source::single_root(&listing).is_some() {
            bases.push(q.clone());
        }
        let mut outputs = HashMap::new();
        for e in listing.entries.iter().filter(|e| !e.is_dir) {
            if !matches!(formats::guess_from_name(&e.name), Sniffed::Image(_)) {
                continue;
            }
            let Some(rel) = sanitize_rel_path(&e.name) else { continue };
            let file = rel.file_name()?.to_string_lossy().into_owned();
            for base in &bases {
                for full in [false, true] {
                    let out = base.join(&rel).with_file_name(crate::engine::jxl_name(&file, full));
                    outputs.entry(key(&out)).or_insert(e.index);
                }
            }
        }
        Some(ArchiveIndex { kind, outputs })
    }

    fn flush_archives(&mut self) {
        let deferred = std::mem::take(&mut self.deferred);
        for (archive, mut by_entry) in deferred {
            let kind = match self.archives.get(&archive).and_then(|x| x.as_ref()) {
                Some(i) => i.kind,
                None => continue,
            };
            let wanted: HashSet<usize> = by_entry.keys().copied().collect();
            let mut done: Vec<(Pending, String, Vec<u8>)> = Vec::new();
            let res = source::open(kind, ArchiveInput::Path(archive.clone()), &self.open_opts()).and_then(|mut r| {
                r.read(&|i| wanted.contains(&i), &mut |e, bytes| {
                    if let Some(ps) = by_entry.remove(&e.index) {
                        let name = e.name.rsplit(['/', '\\']).next().unwrap_or(&e.name).to_string();
                        for p in ps {
                            done.push((p, name.clone(), bytes.clone()));
                        }
                    }
                    Ok(Flow::Continue)
                })
            });
            // Process outside the reader callback (it borrows `self`).
            for (p, name, bytes) in done {
                let p = self.with_original(p, &name, &bytes);
                self.finish(p);
            }
            let failed = res.err().map(|e| e.to_string());
            for p in by_entry.into_values().flatten() {
                let mut p = p;
                self.summary.no_original += 1;
                let why = failed.clone().unwrap_or_else(|| "entry not read".into());
                p.warns.push(format!("original in {} not read: {why}", archive.display()));
                self.finish(p);
            }
        }
    }
}

/// The start of a JPEG, up to its image data (where all its metadata segments are).
fn read_jpeg_head(p: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut f = crate::ioprio::open(p)?;
    let mut buf = Vec::new();
    let mut chunk = 1 << 20;
    loop {
        let start = buf.len();
        buf.resize(start + chunk, 0);
        let n = f.read(&mut buf[start..])?;
        buf.truncate(start + n);
        if n == 0 || crate::imgmeta::jpeg_head_complete(&buf) {
            return Ok(buf);
        }
        chunk = (chunk * 2).min(16 << 20);
    }
}

/// Run over files and folders (recursively, `.jxl` files only).
pub fn run(paths: &[PathBuf], o: &Options, report: &mut dyn FnMut(Event)) -> Summary {
    let mut r = Repair::new(o, report);
    r.run(paths);
    r.summary.clone()
}
