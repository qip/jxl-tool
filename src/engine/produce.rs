//! Producers: probe gate, walking folders, reading archives into tasks.

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use super::run::{self, item, push_task, record};
use super::{Event, Inner, JobRt, JobStatus, LogLevel, Resume, Task, Unit, jxl_name, persist};
use crate::config::{ExistingPolicy, GateAction};
use crate::disk::DiskGuard;
use crate::formats::{self, ArchiveKind, ImageKind, Sniffed, archive_stem, guess_from_name};
use crate::fsops::{self, sanitize_component, sanitize_rel_path};
use crate::meta::{Attrs, Times};
use crate::probe::{self, ProbeCtx};
use crate::report::ItemOutcome;
use crate::scan::{self, JobKind};
use crate::source::{self, ArchiveInput, ArchiveRead, EntryInfo, Flow, Listing, OpenOptions, SourceError};

pub(crate) fn producer_main(inner: Arc<Inner>, rt: Arc<JobRt>) {
    crate::ioprio::set_thread(inner.settings.read().perf.io_priority);
    let verdict = match std::panic::catch_unwind(AssertUnwindSafe(|| produce(&inner, &rt))) {
        Ok(v) => v,
        Err(p) => {
            let msg = p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "internal error".into());
            inner.log(LogLevel::Error, Some(rt.id), format!("{}: producer crashed: {msg}", rt.short(&rt.path)));
            set_fatal(&inner, rt.id, format!("internal error: {msg}"));
            None
        }
    };
    run::producer_done(&inner, rt.id, verdict);
}

fn set_fatal(inner: &Inner, id: u64, msg: String) {
    if let Some(j) = inner.state.lock().job_mut(id) {
        j.fatal = Some(msg);
    }
}

fn set_needs_password(inner: &Inner, id: u64) {
    if let Some(j) = inner.state.lock().job_mut(id) {
        j.needs_password = true;
    }
}

fn set_status(inner: &Inner, id: u64, s: JobStatus) {
    if let Some(j) = inner.state.lock().job_mut(id) {
        j.status = s;
    }
    inner.emit(Event::JobChanged(id));
}

fn produce(inner: &Arc<Inner>, rt: &Arc<JobRt>) -> Option<(JobStatus, String)> {
    if !rt.path.exists() {
        set_fatal(inner, rt.id, "path no longer exists".into());
        return None;
    }
    // Scans go first: wait for those of this job's disk before its clock starts.
    if inner.disks.scans_pending(&rt.disk) {
        run::reading_started(inner, rt.id, true);
        if !inner.disks.wait_scans(&rt.disk, &|| rt.canceled()) {
            return None;
        }
    }
    run::reading_started(inner, rt.id, false);
    inner.log(LogLevel::Info, Some(rt.id), format!("{}: reading from {}", rt.short(&rt.path), crate::diskid::describe(&rt.disk)));
    if rt.gate {
        if let Some(v) = gate(inner, rt) {
            return Some(v);
        }
        if rt.canceled() {
            return None;
        }
        set_status(inner, rt.id, JobStatus::Running);
    }
    match rt.kind {
        JobKind::File(k) => produce_file_job(inner, rt, k),
        JobKind::Archive(a) => {
            let parent = rt.path.parent().unwrap_or(Path::new(".")).to_path_buf();
            remember_dir(rt, &parent);
            produce_archive(inner, rt, &rt.path.clone(), a, out_dir_for(rt, &parent), true);
        }
        JobKind::Folder => produce_folder(inner, rt),
    }
    None
}

// ---------------------------------------------------------------- gate

fn gate(inner: &Arc<Inner>, rt: &Arc<JobRt>) -> Option<(JobStatus, String)> {
    let s = &rt.settings;
    let min = s.gate.min_saving_pct;
    inner.log(LogLevel::Info, Some(rt.id), format!("{}: probing {} samples (gate {min}%)", rt.short(&rt.path), s.gate.samples));
    let ctx = ProbeCtx {
        settings: s,
        tools: &rt.tools,
        proc: &inner.proc,
        passwords: rt.passwords.clone(),
        job: rt.id,
        cancel: &rt.cancel,
        workers: s.perf.effective_workers(),
        disk: Some((&inner.disks, &*rt.disk)),
        cache: Some(&inner.probe_cache),
    };
    let r = match probe::run(&ctx, &rt.path, rt.kind, Some(min)) {
        Ok(r) => r,
        Err(e) => {
            if !rt.canceled() {
                inner.log(LogLevel::Warn, Some(rt.id), format!("{}: probe gave no verdict ({e}); converting", rt.short(&rt.path)));
            }
            return None;
        }
    };
    run::log_failed_samples(inner, rt.id, std::slice::from_ref(&r));
    {
        let mut rates = inner.rates.lock();
        for smp in r.samples.iter().filter(|x| x.converted && !x.cached) {
            rates.add(smp.group, smp.in_bytes, smp.secs);
        }
    }
    {
        let mut st = inner.state.lock();
        if let Some(j) = st.job_mut(rt.id) {
            j.probe = Some(Arc::new(vec![r.clone()]));
        }
    }
    inner.emit(Event::Probe { job: rt.id, results: Ok(vec![r.clone()]) });
    let verdict = format!("projected saving {:.1}% ± {:.1}% ({} samples)", r.saving_pct, r.saving_err_pct, r.samples.len());
    if s.gate.per_group && rt.kind == JobKind::Folder {
        let mut skip = [false; 3];
        let mut any_pass = false;
        let mut low = Vec::new();
        for g in &r.groups {
            if g.total_files == 0 {
                continue;
            }
            let saving = 100.0 * (1.0 - g.ratio);
            if g.samples > 0 && saving < min {
                skip[g.group.index()] = true;
                low.push(format!("{} {saving:.1}%", g.group.label()));
            } else {
                any_pass = true;
            }
        }
        if any_pass {
            if !low.is_empty() {
                inner.log(LogLevel::Warn, Some(rt.id), format!("{}: skipping low-gain groups: {}", rt.short(&rt.path), low.join(", ")));
            }
            *rt.skip_groups.lock() = skip;
            return None;
        }
    } else if r.passes(&s.gate) {
        inner.log(LogLevel::Info, Some(rt.id), format!("{}: gate passed, {verdict}", rt.short(&rt.path)));
        return None;
    }
    let note = format!("low gain: {verdict}, below {min}%");
    match s.gate.action {
        GateAction::Skip => {
            inner.log(LogLevel::Warn, Some(rt.id), format!("{}: skipped, {note}", rt.short(&rt.path)));
            Some((JobStatus::Skipped, note))
        }
        GateAction::Hold => {
            inner.log(LogLevel::Warn, Some(rt.id), format!("{}: held for a decision, {note}", rt.short(&rt.path)));
            Some((JobStatus::Held, note))
        }
        GateAction::Convert => {
            rt.early_abort.store(false, Ordering::Relaxed);
            inner.log(LogLevel::Warn, Some(rt.id), format!("{}: converting anyway, {note}", rt.short(&rt.path)));
            None
        }
    }
}

// ---------------------------------------------------------------- loose files

/// Output directory for files that live in `src_dir`.
fn out_dir_for(rt: &JobRt, src_dir: &Path) -> PathBuf {
    match &rt.settings.output.out_dir {
        None => src_dir.to_path_buf(),
        Some(out) => {
            let base = rt.path.parent().unwrap_or(&rt.path);
            match src_dir.strip_prefix(base) {
                Ok(rel) => out.join(rel),
                Err(_) => out.clone(),
            }
        }
    }
}

/// Remember a directory's times so they can be restored when the job ends.
fn remember_dir(rt: &JobRt, dir: &Path) {
    let o = &rt.settings.output;
    match &o.out_dir {
        None if o.restore_parent_mtime => rt.dir_restore.lock().push((dir.to_path_buf(), Times::of(dir))),
        None => {}
        Some(_) => {
            let target = out_dir_for(rt, dir);
            rt.dir_restore.lock().push((target, Times::of(dir)));
        }
    }
}

fn produce_file_job(inner: &Arc<Inner>, rt: &Arc<JobRt>, k: ImageKind) {
    let parent = rt.path.parent().unwrap_or(Path::new(".")).to_path_buf();
    remember_dir(rt, &parent);
    if !rt.settings.formats.enabled(k) {
        let note = match k {
            ImageKind::Jxl => "already JPEG XL".to_string(),
            ImageKind::WebpLossy => "lossy WebP is not converted".into(),
            ImageKind::WebpAnimated => "animated WebP is not supported".into(),
            k => format!("{} conversion is disabled", k.label()),
        };
        let size = std::fs::metadata(&rt.path).map(|m| m.len()).unwrap_or(0);
        record(inner, rt, item(rt, &rt.short(&rt.path), Some(k), ItemOutcome::Skipped, size, 0, 0.0, false, note), Some(k.group()), size);
        return;
    }
    let out_dir = out_dir_for(rt, &parent);
    run::promise(inner, rt.id, 1);
    queue_file(inner, rt, &rt.path.clone(), k, &out_dir, false);
}

fn queue_file(inner: &Arc<Inner>, rt: &Arc<JobRt>, path: &Path, k: ImageKind, out_dir: &Path, full_name: bool) {
    let fname = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let display = rt.short(path);
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            record(inner, rt, item(rt, &display, Some(k), ItemOutcome::Failed, 0, 0, 0.0, false, e.to_string()), Some(k.group()), 0);
            return;
        }
    };
    let size = meta.len();
    let out = out_dir.join(jxl_name(&fname, full_name));
    if rt.settings.output.existing == ExistingPolicy::Skip && out.exists() {
        record(inner, rt, item(rt, &display, Some(k), ItemOutcome::Skipped, size, 0, 0.0, false, "output exists"), Some(k.group()), size);
        return;
    }
    // Read here, one file after another, not in the workers: a single read stream on the disk.
    // Files are read in batches into the read-ahead memory (see `MemBudget`).
    if !inner.mem.acquire(size, &|| rt.canceled()) {
        return;
    }
    crate::ioprio::set_thread(inner.settings.read().perf.io_priority);
    let read = match inner.disks.for_read(&rt.disk, &|| rt.canceled()) {
        Some(_disk) => crate::ioprio::read(path),
        None => {
            inner.mem.release(size);
            return;
        }
    };
    let data = match read {
        Ok(d) => d,
        Err(e) => {
            inner.mem.release(size);
            record(inner, rt, item(rt, &display, Some(k), ItemOutcome::Failed, size, 0, 0.0, false, format!("read: {e}")), Some(k.group()), size);
            return;
        }
    };
    let task = Task {
        unit: None,
        src: data,
        display,
        file_name: fname,
        out,
        orig_out: None,
        times: Times::from_metadata(&meta),
        attrs: Attrs::from_metadata(&meta),
        size,
        group: k.group(),
        mem: size,
        original: Some(path.to_path_buf()),
    };
    push_task(inner, rt, task);
}

fn stem_key(path: &Path) -> (PathBuf, String) {
    let name = path.file_name().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    let stem = match name.rfind('.') {
        Some(i) if i > 0 => name[..i].to_string(),
        _ => name,
    };
    (path.parent().map(|p| p.to_path_buf()).unwrap_or_default(), stem)
}

fn produce_folder(inner: &Arc<Inner>, rt: &Arc<JobRt>) {
    let s = &rt.settings;
    let Some(disk) = inner.disks.for_read(&rt.disk, &|| rt.canceled()) else { return };
    let (items, dirs) = scan::walk_folder(&rt.path, s, &rt.cancel);
    drop(disk);
    for d in &dirs {
        remember_dir(rt, d);
    }
    // Name clashes: a.png + a.jpg in one folder -> a.png.jxl + a.jpg.jxl.
    let mut stems: HashMap<(PathBuf, String), usize> = HashMap::new();
    for it in &items {
        if let Sniffed::Image(_) = it.kind {
            *stems.entry(stem_key(&it.path)).or_default() += 1;
        }
    }
    let archives = items.iter().filter(|it| matches!(it.kind, Sniffed::Archive(_))).count();
    if archives == 0 {
        let images = items.iter().filter(|it| matches!(it.kind, Sniffed::Image(k) if !rt.skips(k.group()))).count();
        run::promise(inner, rt.id, images);
    }
    for it in &items {
        if rt.canceled() {
            return;
        }
        if let Sniffed::Image(k) = it.kind {
            if rt.skips(k.group()) {
                let r = item(rt, &it.path.display().to_string(), Some(k), ItemOutcome::Skipped, it.size, 0, 0.0, false, "low gain for this format group");
                record(inner, rt, r, Some(k.group()), it.size);
                continue;
            }
            let full = stems.get(&stem_key(&it.path)).copied().unwrap_or(0) > 1;
            let parent = it.path.parent().unwrap_or(Path::new(".")).to_path_buf();
            queue_file(inner, rt, &it.path, k, &out_dir_for(rt, &parent), full);
        }
    }
    let mut archives_left = archives;
    for it in &items {
        if rt.canceled() {
            return;
        }
        if let Sniffed::Archive(_) = it.kind {
            archives_left -= 1;
            let classified = match inner.disks.for_read(&rt.disk, &|| rt.canceled()) {
                Some(_disk) => scan::classify_path(&it.path),
                None => return,
            };
            let kind = match classified {
                Ok(JobKind::Archive(a)) => a,
                Ok(_) => continue,
                Err(e) => {
                    inner.log(LogLevel::Warn, Some(rt.id), e);
                    continue;
                }
            };
            let parent = it.path.parent().unwrap_or(Path::new(".")).to_path_buf();
            produce_archive(inner, rt, &it.path, kind, out_dir_for(rt, &parent), archives_left == 0);
        }
    }
}

// ---------------------------------------------------------------- archives

fn open_opts(rt: &JobRt) -> OpenOptions<'_> {
    OpenOptions {
        passwords: rt.passwords.clone(),
        zip_encoding: &rt.settings.output.zip_encoding,
        bsdtar: rt.tools.bsdtar.path.as_deref(),
        rar_tmpfs: rt.settings.output.nested_rar_tmpfs,
    }
}

fn listable(k: ArchiveKind) -> bool {
    matches!(k, ArchiveKind::Zip | ArchiveKind::SevenZ | ArchiveKind::Rar)
}

fn nested_supported(k: ArchiveKind, rt: &JobRt) -> bool {
    match k {
        ArchiveKind::Rar => cfg!(all(feature = "rar", target_os = "linux")) && rt.settings.output.nested_rar_tmpfs,
        ArchiveKind::TarOther => false,
        _ => true,
    }
}

fn claim_key(p: &Path) -> PathBuf {
    PathBuf::from(p.to_string_lossy().replace('\\', "/").to_lowercase())
}

fn preclaim(unit: &Unit, listing: &Listing, base: &Path) {
    let mut c = unit.claimed.lock();
    let mut dirs = unit.dirs.lock();
    for e in &listing.entries {
        let Some(rel) = sanitize_rel_path(&e.name) else { continue };
        let rel = base.join(rel);
        if e.is_dir {
            if !e.times.is_empty() {
                dirs.push((rel, e.times));
            }
        } else {
            c.insert(claim_key(&rel));
        }
    }
}

/// Output path (relative) for an image converted from `rel`.
fn claim_jxl(unit: &Unit, rel: &Path) -> PathBuf {
    claim_jxl_in(&mut unit.claimed.lock(), rel)
}

/// `a.jxl`, or `a.png.jxl` when another entry already has (or will produce) that name.
fn claim_jxl_in(c: &mut HashSet<PathBuf>, rel: &Path) -> PathBuf {
    let fname = rel.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let cand = rel.with_file_name(jxl_name(&fname, false));
    let out = if c.contains(&claim_key(&cand)) { rel.with_file_name(jxl_name(&fname, true)) } else { cand };
    c.insert(claim_key(&out));
    out
}

fn converts(rt: &JobRt, k: ImageKind) -> bool {
    rt.settings.formats.enabled(k) && !rt.skips(k.group())
}

/// Is an image's output already in the existing folder? Its .jxl, or the original kept there on
/// purpose (not one written for a failed conversion).
fn image_present(base: &Path, rel: &Path, jxl_rel: &Path, failed: &HashSet<PathBuf>) -> bool {
    let orig = base.join(rel);
    base.join(jxl_rel).exists() || (orig.exists() && !failed.contains(&persist::path_key(&orig)))
}

/// How many entries of a listed archive have no output in the existing folder `base`.
fn missing_entries(rt: &JobRt, l: &Listing, base: &Path, failed: &HashSet<PathBuf>) -> usize {
    let files: Vec<(&source::EntryInfo, PathBuf)> = l.entries.iter().filter(|e| !e.is_dir).filter_map(|e| sanitize_rel_path(&e.name).map(|r| (e, r))).collect();
    let mut claimed: HashSet<PathBuf> = files.iter().map(|(_, r)| claim_key(r)).collect();
    let mut missing = 0;
    for (e, rel) in &files {
        let present = match guess_from_name(&e.name) {
            Sniffed::Image(k) if converts(rt, k) => image_present(base, rel, &claim_jxl_in(&mut claimed, rel), failed),
            // A nested archive is either copied as-is or extracted into a folder named after it;
            // a folder named after its own single root folder isn't known without opening it.
            Sniffed::Archive(_) => {
                let stem = sanitize_component(&archive_stem(&rel.file_name().unwrap_or_default().to_string_lossy()));
                base.join(rel).exists() || base.join(rel.with_file_name(stem)).is_dir()
            }
            _ => base.join(rel).exists(),
        };
        if !present {
            missing += 1;
        }
    }
    missing
}

/// An entry that is already in the existing output folder: counts as skipped.
fn count_present(inner: &Inner, rt: &JobRt, unit: &Unit, group: Option<formats::Group>, size: u64) {
    if let Some(r) = &unit.resume {
        r.present.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(g) = group {
        let mut st = inner.state.lock();
        if let Some(j) = st.job_mut(rt.id) {
            j.stats.skipped += 1;
            j.processed.add(g, size);
        }
    }
}

fn image_bytes(rt: &JobRt, l: &Listing) -> u64 {
    l.entries
        .iter()
        .filter(|e| !e.is_dir)
        .filter(|e| matches!(guess_from_name(&e.name), Sniffed::Image(k) if rt.settings.formats.enabled(k)))
        .map(|e| e.size)
        .sum()
}

fn archive_failed(inner: &Arc<Inner>, rt: &JobRt, display: &str, e: &SourceError) {
    match e {
        SourceError::NeedsPassword => {
            inner.log(LogLevel::Warn, Some(rt.id), format!("{display}: needs a password (none of the known passwords worked)"));
            set_needs_password(inner, rt.id);
        }
        SourceError::Canceled => {}
        e => archive_error(inner, rt, format!("{display}: {e}")),
    }
}

/// An archive problem that isn't a failed image (counted as an archive error in the job's
/// summary): an archive or nested archive that can't be read (or only partly), or a non-image
/// entry that can't be extracted.
pub(crate) fn archive_error(inner: &Arc<Inner>, rt: &JobRt, msg: String) {
    inner.log(LogLevel::Error, Some(rt.id), msg);
    let mut st = inner.state.lock();
    if let Some(j) = st.job_mut(rt.id) {
        j.stats.archive_errors += 1;
    }
}

/// An entry the reader left out because it couldn't be read: an image counts as failed (so the
/// job's file count and summary show it), anything else as an archive error. Nothing is written
/// for it, and the archive itself is kept (the unit has errors).
fn entry_unreadable(inner: &Arc<Inner>, rt: &JobRt, unit: &Unit, prefix: &Path, e: &EntryInfo, why: &str) {
    let Some(rel) = sanitize_rel_path(&e.name) else { return };
    let rel = prefix.join(rel);
    let display = entry_display(unit, &rel);
    unit.errors.fetch_add(1, Ordering::Relaxed);
    match guess_from_name(&e.name) {
        Sniffed::Image(k) if converts(rt, k) => {
            record(inner, rt, item(rt, &display, Some(k), ItemOutcome::Failed, e.size, 0, 0.0, false, format!("could not be extracted: {why}")), Some(k.group()), e.size);
        }
        _ => archive_error(inner, rt, format!("{display}: could not be extracted: {why}")),
    }
}

fn claimed_by_other(inner: &Inner, target: &Path, archive: &Path) -> bool {
    inner.claimed.lock().get(target).is_some_and(|a| a != archive)
}

/// `name (2)`, `name (3)`... that neither exists nor is claimed by another archive.
fn free_target(inner: &Inner, base: &Path) -> PathBuf {
    let parent = base.parent().unwrap_or(Path::new(""));
    let name = base.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
    let claimed = inner.claimed.lock();
    for n in 2.. {
        let cand = parent.join(format!("{name} ({n})"));
        if !cand.exists() && !claimed.contains_key(&cand) {
            return cand;
        }
    }
    unreachable!()
}

/// Extract one archive file (from disk) into a folder under `parent_out`, converting images.
/// `last`: nothing else of the job follows, so the listing tells how many tasks are still to come.
fn produce_archive(inner: &Arc<Inner>, rt: &Arc<JobRt>, path: &Path, akind: ArchiveKind, parent_out: PathBuf, last: bool) {
    let s = &rt.settings;
    // The disk is this archive's until it is read through (listing, output check, extraction).
    let Some(disk) = inner.disks.for_read(&rt.disk, &|| rt.canceled()) else { return };
    let display = rt.short(path);
    let name = path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
    let opts = open_opts(rt);
    let mut reader = match source::open(akind, ArchiveInput::Path(path.to_path_buf()), &opts) {
        Ok(r) => r,
        Err(e) => return archive_failed(inner, rt, &display, &e),
    };
    let listing = if listable(akind) {
        match reader.list() {
            Ok(l) => Some(l),
            Err(e) => return archive_failed(inner, rt, &display, &e),
        }
    } else {
        None
    };
    let stem = {
        let st = sanitize_component(&archive_stem(&name));
        if st.is_empty() { "archive".to_string() } else { st }
    };
    let root = if s.output.smart_root { listing.as_ref().and_then(source::single_root).map(|r| sanitize_component(&r)) } else { None };
    let mut smart = s.output.smart_root;
    let mut target = parent_out.join(root.as_deref().unwrap_or(&stem));
    if root.is_some() && claimed_by_other(inner, &target, path) {
        // Another archive of this session produces that folder: use the archive's own name.
        target = parent_out.join(&stem);
        smart = false;
    }
    if claimed_by_other(inner, &target, path) {
        target = free_target(inner, &target);
        smart = false;
    }
    let mut merge = false;
    let mut resume = None;
    let mut missing_now = None;
    if target.exists() {
        match s.output.existing {
            ExistingPolicy::Skip => {
                // Check the existing folder file by file: what is missing there (or was written
                // as the original because its conversion failed) is produced; a complete folder
                // is skipped without reading the archive.
                let base = if root.is_some() && smart { parent_out.clone() } else { target.clone() };
                let failed = persist::failed_under(&target);
                let missing = listing.as_ref().map(|l| missing_entries(rt, l, &base, &failed));
                missing_now = missing;
                if missing != Some(0) {
                    let what = match missing {
                        Some(n) => format!("{n} missing file(s)"),
                        None => "what is missing".to_string(),
                    };
                    inner.log(LogLevel::Info, Some(rt.id), format!("{display}: output folder {} exists; converting {what}", rt.short(&target)));
                    resume = Some(Resume { base, failed, redo: Default::default(), present: AtomicUsize::new(0) });
                    merge = true;
                }
            }
            _ => {}
        }
    }
    if target.exists() && resume.is_none() {
        match s.output.existing {
            ExistingPolicy::Skip => {
                let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                let r = item(rt, &display, None, ItemOutcome::Skipped, size, 0, 0.0, false, format!("already converted (output folder {} is complete)", rt.short(&target)));
                record(inner, rt, r, None, 0);
                let mut st = inner.state.lock();
                if let Some(j) = st.job_mut(rt.id) {
                    j.processed.unlisted_bytes += if listing.is_none() { size } else { 0 };
                    if let Some(l) = &listing {
                        let mut images = 0u64;
                        for e in l.entries.iter().filter(|e| !e.is_dir) {
                            if let Sniffed::Image(k) = guess_from_name(&e.name) {
                                if s.formats.enabled(k) {
                                    j.processed.add(k.group(), e.size);
                                    images += 1;
                                }
                            }
                        }
                        // Every image of the archive counts as skipped (the result above is one),
                        // so "done" reaches the listed total.
                        j.stats.skipped += images.saturating_sub(1);
                    }
                }
                return;
            }
            ExistingPolicy::Overwrite => merge = true,
            ExistingPolicy::Rename => {
                target = free_target(inner, &target);
                smart = false;
            }
        }
    }
    inner.claimed.lock().insert(target.clone(), path.to_path_buf());
    let target_name = target.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| stem.clone());
    let partial = parent_out.join(format!("{target_name}.jxl-partial"));
    if partial.exists() {
        let _ = std::fs::remove_dir_all(&partial);
    }
    if let Err(e) = std::fs::create_dir_all(&partial) {
        inner.claimed.lock().remove(&target);
        return archive_failed(inner, rt, &display, &SourceError::Other(format!("creating {}: {e}", partial.display())));
    }
    let root_times = Times::of(path);
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let sources = if akind == ArchiveKind::Rar { fsops::volume_set(path) } else { vec![path.to_path_buf()] };
    let unit = Arc::new(Unit {
        display: display.clone(),
        partial: partial.clone(),
        parent: parent_out.clone(),
        target: if smart { parent_out.join(&stem) } else { target.clone() },
        claim: target.clone(),
        archive: path.to_path_buf(),
        smart_root: smart,
        merge,
        pending: AtomicUsize::new(1),
        errors: AtomicUsize::new(0),
        aborted: AtomicBool::new(false),
        abort_reason: Default::default(),
        dirs: Default::default(),
        root_times,
        sources,
        image_total: listing.as_ref().map(|l| image_bytes(rt, l)).unwrap_or(0),
        unlisted_bytes: if listing.is_none() { size } else { 0 },
        img_in: AtomicU64::new(0),
        img_out: AtomicU64::new(0),
        img_count: AtomicUsize::new(0),
        checked: AtomicBool::new(false),
        claimed: Default::default(),
        converted: AtomicUsize::new(0),
        warned: AtomicUsize::new(0),
        kept: AtomicUsize::new(0),
        copied: AtomicUsize::new(0),
        resume,
        failed_rels: Default::default(),
    });
    if let Some(d) = reader.damage() {
        unit.errors.fetch_add(1, Ordering::Relaxed);
        archive_error(inner, rt, format!("{display}: damaged: {d}"));
    }
    if let Some(l) = &listing {
        preclaim(&unit, l, Path::new(""));
        // A nested archive would add an unknown number of files.
        let nested = l.entries.iter().any(|e| !e.is_dir && matches!(guess_from_name(&e.name), Sniffed::Archive(_)));
        if last && !nested {
            let images = l.entries.iter().filter(|e| !e.is_dir && matches!(guess_from_name(&e.name), Sniffed::Image(k) if converts(rt, k))).count();
            run::promise(inner, rt.id, missing_now.map_or(images, |m| m.min(images)));
        }
    }
    inner.log(LogLevel::Info, Some(rt.id), format!("{display}: extracting{}", listing.as_ref().map(|l| format!(" {} entries", l.entries.len())).unwrap_or_default()));
    let fallback = Times::modified_only(root_times.modified);
    let res = extract_into(inner, rt, &unit, &mut *reader, Path::new(""), 0, &fallback, &disk);
    drop(reader);
    drop(disk);
    match res {
        Ok(()) | Err(SourceError::Canceled) => {}
        // Waits for a password: done again from the start once one is given.
        Err(e @ SourceError::NeedsPassword) => {
            unit.aborted.store(true, Ordering::Relaxed);
            archive_failed(inner, rt, &display, &e);
        }
        // Damaged past some point: what was read before is kept (a later run with the folder
        // there redoes only what is missing), and the archive too (the unit has errors).
        Err(e) => {
            unit.errors.fetch_add(1, Ordering::Relaxed);
            archive_error(inner, rt, format!("{display}: {e} (reading stopped there; the files before it are converted)"));
        }
    }
    run::unit_release(inner, rt, &unit);
}

fn extract_into(inner: &Arc<Inner>, rt: &Arc<JobRt>, unit: &Arc<Unit>, reader: &mut dyn ArchiveRead, prefix: &Path, depth: u32, fallback: &Times, disk: &DiskGuard) -> Result<(), SourceError> {
    let res = reader.read(&|_| true, &mut |e, data| {
        if rt.canceled() || unit.is_aborted() {
            return Ok(Flow::Stop);
        }
        let Some(rel) = sanitize_rel_path(&e.name) else { return Ok(Flow::Continue) };
        let rel = prefix.join(rel);
        let times = if e.times.is_empty() { *fallback } else { e.times };
        handle_entry(inner, rt, unit, &rel, times, data, depth, disk);
        Ok(Flow::Continue)
    });
    for (e, why) in reader.take_bad_entries() {
        entry_unreadable(inner, rt, unit, prefix, &e, &why);
    }
    res
}

fn entry_display(unit: &Unit, rel: &Path) -> String {
    format!("{} :: {}", unit.display, rel.to_string_lossy().replace('\\', "/"))
}

fn handle_entry(inner: &Arc<Inner>, rt: &Arc<JobRt>, unit: &Arc<Unit>, rel: &Path, times: Times, data: Vec<u8>, depth: u32, disk: &DiskGuard) {
    let s = &rt.settings;
    let fname = rel.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
    let display = entry_display(unit, rel);
    match formats::sniff(&fname, &data) {
        Sniffed::Image(k) if s.formats.enabled(k) && !rt.skips(k.group()) => {
            let jxl_rel = claim_jxl(unit, rel);
            let size = data.len() as u64;
            if let Some(r) = &unit.resume {
                if image_present(&r.base, rel, &jxl_rel, &r.failed) {
                    count_present(inner, rt, unit, Some(k.group()), size);
                    return;
                }
                let orig = r.base.join(rel);
                if orig.exists() {
                    // Written as the original after a failed conversion: replace it if it works now.
                    r.redo.lock().push((orig, r.base.join(&jxl_rel)));
                }
            }
            // Waiting for memory (encoders behind, or the job paused): the disk is free meanwhile
            // for scans or another job's reader.
            let stop = || rt.canceled() || unit.is_aborted();
            if !inner.mem.try_acquire(size) && !disk.yield_while(|| inner.mem.acquire(size, &stop)) {
                return;
            }
            unit.pending.fetch_add(1, Ordering::AcqRel);
            let task = Task {
                unit: Some(unit.clone()),
                src: data,
                display,
                file_name: fname,
                out: unit.partial.join(jxl_rel),
                orig_out: Some(unit.partial.join(rel)),
                times,
                attrs: Attrs::default(),
                size,
                group: k.group(),
                mem: size,
                original: None,
            };
            push_task(inner, rt, task);
        }
        Sniffed::Archive(_) if unit.resume.as_ref().is_some_and(|r| r.base.join(rel).exists()) => {
            // Copied as-is by an earlier run.
            count_present(inner, rt, unit, None, 0);
        }
        Sniffed::Archive(ak) if s.output.nested_archives && depth < s.output.max_nested_depth && nested_supported(ak, rt) => {
            extract_nested(inner, rt, unit, rel, &display, &fname, ak, Arc::new(data), times, depth, disk);
        }
        Sniffed::Archive(ArchiveKind::Rar) if s.output.nested_archives => {
            inner.log(LogLevel::Info, Some(rt.id), format!("{display}: nested RAR copied as-is (RAR can't be opened from memory)"));
            copy_raw(inner, rt, unit, rel, &display, data, times, "nested RAR", disk);
        }
        Sniffed::Image(_) => copy_raw(inner, rt, unit, rel, &display, data, times, "image not converted", disk),
        _ => copy_raw(inner, rt, unit, rel, &display, data, times, "", disk),
    }
}

/// Write an archive entry as it is, through the write queue (its memory counts like a file read
/// ahead until then).
#[allow(clippy::too_many_arguments)]
fn copy_raw(inner: &Arc<Inner>, rt: &Arc<JobRt>, unit: &Arc<Unit>, rel: &Path, display: &str, data: Vec<u8>, times: Times, note: &str, disk: &DiskGuard) {
    if unit.resume.as_ref().is_some_and(|r| r.base.join(rel).exists()) {
        count_present(inner, rt, unit, None, 0);
        return;
    }
    let n = data.len() as u64;
    let stop = || rt.canceled() || unit.is_aborted();
    if !inner.mem.try_acquire(n) && !disk.yield_while(|| inner.mem.acquire(n, &stop)) {
        return;
    }
    inner.mem.to_writing(n);
    unit.pending.fetch_add(1, Ordering::AcqRel);
    run::writes_pending(inner, rt.id, run::Written::Copy);
    let (rt2, unit2, path, display, note) = (rt.clone(), unit.clone(), unit.partial.join(rel), display.to_string(), note.to_string());
    let work = move |inner: &Arc<Inner>| {
        let (rt, unit) = (&rt2, &unit2);
        if !rt.canceled() && !unit.is_aborted() {
            let path = if path.exists() { fsops::unique_path(&path) } else { path };
            match run::write_entry(&path, &data, &times) {
                Ok(()) => {
                    unit.copied.fetch_add(1, Ordering::Relaxed);
                    record(inner, rt, item(rt, &display, None, ItemOutcome::Copied, n, n, 0.0, false, note), None, n);
                }
                Err(e) => {
                    unit.errors.fetch_add(1, Ordering::Relaxed);
                    record(inner, rt, item(rt, &display, None, ItemOutcome::Failed, n, 0, 0.0, false, format!("write: {e}")), None, n);
                }
            }
        }
        run::unit_release(inner, rt, unit);
    };
    super::write::queue(inner, super::write::WriteItem { rt: rt.clone(), bytes: n, written: run::Written::Copy, work: Box::new(work) });
}

#[allow(clippy::too_many_arguments)]
fn extract_nested(inner: &Arc<Inner>, rt: &Arc<JobRt>, unit: &Arc<Unit>, rel: &Path, display: &str, fname: &str, ak: ArchiveKind, bytes: Arc<Vec<u8>>, times: Times, depth: u32, disk: &DiskGuard) {
    let opts = open_opts(rt);
    let opened = source::open(ak, ArchiveInput::Memory(bytes.clone()), &opts).and_then(|mut r| {
        let l = if listable(ak) { Some(r.list()?) } else { None };
        Ok((r, l))
    });
    let (mut reader, listing) = match opened {
        Ok(x) => x,
        Err(e) => {
            unit.errors.fetch_add(1, Ordering::Relaxed);
            if matches!(e, SourceError::NeedsPassword) {
                set_needs_password(inner, rt.id);
                inner.log(LogLevel::Warn, Some(rt.id), format!("{display}: nested archive copied as-is ({e})"));
            } else {
                archive_error(inner, rt, format!("{display}: nested archive could not be opened ({e}); copied as-is"));
            }
            copy_raw(inner, rt, unit, rel, display, (*bytes).clone(), times, "nested archive not opened", disk);
            return;
        }
    };
    if let Some(d) = reader.damage() {
        unit.errors.fetch_add(1, Ordering::Relaxed);
        archive_error(inner, rt, format!("{display}: damaged nested archive: {d}"));
    }
    let parent_rel = rel.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let stem = {
        let st = sanitize_component(&archive_stem(fname));
        if st.is_empty() { "archive".to_string() } else { st }
    };
    let root = if rt.settings.output.smart_root { listing.as_ref().and_then(source::single_root).map(|r| sanitize_component(&r)) } else { None };
    let (base, folder) = match &root {
        Some(r) => (parent_rel.clone(), parent_rel.join(r)),
        None => (parent_rel.join(&stem), parent_rel.join(&stem)),
    };
    if let Some(l) = &listing {
        preclaim(unit, l, &base);
    }
    {
        let mut dirs = unit.dirs.lock();
        if !dirs.iter().any(|(p, _)| *p == folder) {
            dirs.push((folder.clone(), times));
        }
    }
    inner.log(LogLevel::Info, Some(rt.id), format!("{display}: extracting nested archive"));
    let fallback = Times::modified_only(times.modified);
    match extract_into(inner, rt, unit, &mut *reader, &base, depth + 1, &fallback, disk) {
        Ok(()) | Err(SourceError::Canceled) => {}
        Err(e) => {
            unit.errors.fetch_add(1, Ordering::Relaxed);
            if matches!(e, SourceError::NeedsPassword) {
                set_needs_password(inner, rt.id);
                inner.log(LogLevel::Warn, Some(rt.id), format!("{display}: nested archive failed ({e}); also copied as-is"));
            } else {
                archive_error(inner, rt, format!("{display}: nested archive failed ({e}); also copied as-is"));
            }
            copy_raw(inner, rt, unit, rel, display, (*bytes).clone(), times, "nested archive failed", disk);
        }
    }
}
