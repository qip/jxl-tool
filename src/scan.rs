//! Classifying inputs, walking folders and computing totals (for estimates, probes and `scan`).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::config::Settings;
use crate::estimate::Work;
use crate::formats::{ArchiveKind, Group, ImageKind, Sniffed, guess_from_name, is_continuation_volume, sniff};
use crate::passwords::PasswordCtx;
use crate::source::{self, ArchiveInput, OpenOptions};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobKind {
    File(ImageKind),
    Folder,
    Archive(ArchiveKind),
}

impl JobKind {
    pub fn label(&self) -> String {
        match self {
            JobKind::File(k) => k.label().to_string(),
            JobKind::Folder => "Folder".into(),
            JobKind::Archive(a) => a.label().to_string(),
        }
    }
}

pub fn read_head(path: &Path, n: usize) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(path)?;
    let mut buf = vec![0u8; n];
    let mut got = 0;
    while got < n {
        let r = f.read(&mut buf[got..])?;
        if r == 0 {
            break;
        }
        got += r;
    }
    buf.truncate(got);
    Ok(buf)
}

/// Decide what kind of job a path is.
pub fn classify_path(path: &Path) -> Result<JobKind, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.is_dir() {
        return Ok(JobKind::Folder);
    }
    let name = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    if is_continuation_volume(&name) {
        return Err(format!("{name} is a continuation volume; add the first volume instead"));
    }
    let head = read_head(path, 8192).map_err(|e| format!("{}: {e}", path.display()))?;
    match sniff(&name, &head) {
        Sniffed::Image(k) => Ok(JobKind::File(k)),
        Sniffed::Archive(a) => Ok(JobKind::Archive(a)),
        Sniffed::Other => Err(format!("{name}: not a supported image or archive")),
    }
}

#[derive(Clone, Debug)]
pub struct ScanItem {
    pub path: PathBuf,
    pub size: u64,
    pub kind: Sniffed,
}

fn skip_dir(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    l == "$recycle.bin" || l == "system volume information" || l.ends_with(".jxl-partial") || l == crate::fsops::RECYCLED_DIR
}

/// Walk a folder recursively (by name; contents are sniffed later). Returns items and directories.
pub fn walk_folder(root: &Path, settings: &Settings, cancel: &AtomicBool) -> (Vec<ScanItem>, Vec<PathBuf>) {
    let mut items = Vec::new();
    let mut dirs = Vec::new();
    let walker = walkdir::WalkDir::new(root).follow_links(false).sort_by_file_name().into_iter();
    for e in walker.filter_entry(|e| !(e.file_type().is_dir() && e.depth() > 0 && skip_dir(&e.file_name().to_string_lossy()))) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(e) = e else { continue };
        if e.file_type().is_dir() {
            dirs.push(e.path().to_path_buf());
            continue;
        }
        if !e.file_type().is_file() {
            continue;
        }
        let name = e.file_name().to_string_lossy();
        if name.ends_with(".tmp~") {
            continue;
        }
        let kind = match guess_from_name(&name) {
            // .webp can be lossless, lossy or animated: look at the header.
            Sniffed::Image(ImageKind::WebpLossless) => match read_head(e.path(), 4096) {
                Ok(h) => Sniffed::Image(crate::formats::webp_kind(&h)),
                Err(_) => continue,
            },
            k => k,
        };
        let keep = match kind {
            Sniffed::Image(k) => settings.formats.enabled(k),
            Sniffed::Archive(_) => settings.output.archives_in_folders && !is_continuation_volume(&name),
            Sniffed::Other => false,
        };
        if keep {
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            items.push(ScanItem { path: e.path().to_path_buf(), size, kind });
        }
    }
    (items, dirs)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Totals {
    pub work: Work,
    /// Image files by format label: (count, bytes).
    pub by_kind: BTreeMap<String, (u64, u64)>,
    pub archives: u64,
    pub archive_bytes: u64,
    pub other_files: u64,
    pub other_bytes: u64,
    pub errors: Vec<String>,
}

impl Totals {
    pub fn add_image(&mut self, k: ImageKind, size: u64) {
        self.work.add(k.group(), size);
        let e = self.by_kind.entry(k.label().to_string()).or_default();
        e.0 += 1;
        e.1 += size;
    }
    pub fn image_files(&self) -> u64 {
        self.work.files()
    }
    pub fn image_bytes(&self) -> u64 {
        self.work.groups.iter().map(|g| g.1).sum()
    }
}

/// Where a probe sample comes from.
#[derive(Clone, Debug)]
pub enum CandSrc {
    File(PathBuf),
    Entry { archive: PathBuf, kind: ArchiveKind, index: usize },
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub name: String,
    pub src: CandSrc,
    pub size: u64,
    pub kind: ImageKind,
}

pub struct ScanCtx<'a> {
    pub settings: &'a Settings,
    pub passwords: Arc<PasswordCtx>,
    pub bsdtar: Option<&'a Path>,
    pub cancel: &'a AtomicBool,
    /// List archive contents (otherwise archives only count by size).
    pub list_archives: bool,
}

impl ScanCtx<'_> {
    pub fn open_opts(&self) -> OpenOptions<'_> {
        OpenOptions {
            passwords: self.passwords.clone(),
            zip_encoding: &self.settings.output.zip_encoding,
            bsdtar: self.bsdtar,
            rar_tmpfs: self.settings.output.nested_rar_tmpfs,
        }
    }
}

fn add_archive(ctx: &ScanCtx<'_>, path: &Path, kind: ArchiveKind, size: u64, totals: &mut Totals, cands: &mut Vec<Candidate>) {
    totals.archives += 1;
    // Listing tar.gz/bsdtar archives means decompressing them; count those by size only.
    let cheap = matches!(kind, ArchiveKind::Zip | ArchiveKind::SevenZ | ArchiveKind::Rar | ArchiveKind::Tar);
    if !ctx.list_archives || !cheap {
        totals.archive_bytes += size;
        totals.work.unlisted_bytes += size;
        return;
    }
    match source::open(kind, ArchiveInput::Path(path.to_path_buf()), &ctx.open_opts()).and_then(|mut r| r.list()) {
        Ok(listing) => {
            for e in listing.entries.iter().filter(|e| !e.is_dir) {
                match guess_from_name(&e.name) {
                    Sniffed::Image(k) if ctx.settings.formats.enabled(k) => {
                        totals.add_image(k, e.size);
                        cands.push(Candidate {
                            name: format!("{} :: {}", file_name(path), e.name),
                            src: CandSrc::Entry { archive: path.to_path_buf(), kind, index: e.index },
                            size: e.size,
                            kind: k,
                        });
                    }
                    _ => {
                        totals.other_files += 1;
                        totals.other_bytes += e.size;
                    }
                }
            }
        }
        Err(e) => {
            totals.errors.push(format!("{}: {e}", path.display()));
            totals.archive_bytes += size;
            totals.work.unlisted_bytes += size;
        }
    }
}

/// Totals and probe candidates for a job path.
pub fn scan(ctx: &ScanCtx<'_>, path: &Path, kind: JobKind) -> (Totals, Vec<Candidate>) {
    let mut totals = Totals::default();
    let mut cands = Vec::new();
    match kind {
        JobKind::File(k) => {
            let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            totals.add_image(k, size);
            cands.push(Candidate { name: file_name(path), src: CandSrc::File(path.to_path_buf()), size, kind: k });
        }
        JobKind::Archive(a) => {
            let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            add_archive(ctx, path, a, size, &mut totals, &mut cands);
        }
        JobKind::Folder => {
            let (items, _) = walk_folder(path, ctx.settings, ctx.cancel);
            for it in items {
                if ctx.cancel.load(Ordering::Relaxed) {
                    break;
                }
                match it.kind {
                    Sniffed::Image(k) => {
                        totals.add_image(k, it.size);
                        let rel = it.path.strip_prefix(path).map(|r| r.display().to_string()).unwrap_or_else(|_| it.path.display().to_string());
                        cands.push(Candidate { name: rel, src: CandSrc::File(it.path.clone()), size: it.size, kind: k });
                    }
                    Sniffed::Archive(a) => add_archive(ctx, &it.path, a, it.size, &mut totals, &mut cands),
                    Sniffed::Other => {}
                }
            }
        }
    }
    (totals, cands)
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| p.display().to_string())
}

pub fn group_of(k: ImageKind) -> Group {
    k.group()
}
