//! Scheduling, workers, task execution, archive-unit finalization and job completion.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::{Event, Inner, Job, JobRt, JobStatus, LogLevel, State, Task, Unit};
use crate::config::{ExistingPolicy, GateAction, OriginalsPolicy, Profiles, Settings};
use crate::convert::{self, Outcome};
use crate::formats::{Group, ImageKind};
use crate::fsops;
use crate::meta;
use crate::passwords::PasswordCtx;
use crate::probe::{self, ProbeCtx};
use crate::report::{ItemOutcome, ItemResult};
use crate::scan::JobKind;

// ---------------------------------------------------------------- scheduling

pub(crate) fn is_idle(st: &State) -> bool {
    !st.jobs.iter().any(|j| j.rt.is_some() || j.status == JobStatus::Queued && st.running)
}

/// Emit QueueIdle once when the queue drains.
pub(crate) fn check_idle(inner: &Arc<Inner>) {
    let report = {
        let mut st = inner.state.lock();
        if is_idle(&st) && !st.idle_reported {
            st.idle_reported = true;
            true
        } else {
            false
        }
    };
    if report {
        inner.idle_cv.notify_all();
        inner.emit(Event::QueueIdle);
        super::persist::save_rates(&inner.rates.lock());
    }
}

fn ensure_workers(inner: &Arc<Inner>, st: &mut State) {
    while st.workers_alive < st.workers_target {
        st.workers_alive += 1;
        let inner = inner.clone();
        std::thread::Builder::new().name("jxl-worker".into()).spawn(move || worker_main(inner)).expect("spawn worker");
    }
    if st.workers_alive > st.workers_target {
        inner.cv.notify_all();
    }
}

/// Settings a job runs with: global settings plus its own profiles.
pub(crate) fn job_settings(inner: &Inner, j: &Job) -> Arc<Settings> {
    let base = inner.settings.read().clone();
    match &j.profiles {
        Some((label, p)) => {
            let mut s = (*base).clone();
            s.profiles = p.clone();
            s.preset = Some(label.clone());
            if !inner.opts.interactive && s.gate.action == GateAction::Hold {
                s.gate.action = GateAction::Skip;
            }
            Arc::new(s)
        }
        None if !inner.opts.interactive && base.gate.action == GateAction::Hold => {
            let mut s = (*base).clone();
            s.gate.action = GateAction::Skip;
            Arc::new(s)
        }
        None => base,
    }
}

fn password_ctx(inner: &Inner, j: &Job, settings: &Settings) -> Arc<PasswordCtx> {
    let saved = if settings.use_saved_passwords { inner.saved_passwords.read().clone() } else { Vec::new() };
    Arc::new(PasswordCtx::new(&j.passwords, &saved))
}

/// How long workers wait for work before a job on another disk may start alongside.
const STARVING_AFTER: Duration = Duration::from_secs(3);

/// Start the next queued job when the active jobs can't use all workers:
/// - nothing is active, or every active job has read all its input and what is left is less than
///   the workers (its tail);
/// - or every active job has read all its input and the next job is loose images (a file, or a
///   folder without archives) for the batch being read into the read-ahead memory: these fill
///   it across jobs, up to the memory budget (see [`super::MemBudget`]);
/// - or workers have waited [`STARVING_AFTER`] for the active readers (`starving`): then the
///   first queued job whose source is on a disk none of them reads may start alongside. Never a
///   second reader of one disk, and not during a gate probe.
///
/// So a job's archives, and the jobs of one disk, are read one after another.
pub(crate) fn maybe_start(inner: &Arc<Inner>, st: &mut State) {
    start_if_needed(inner, st, false);
}

fn start_if_needed(inner: &Arc<Inner>, st: &mut State, starving: bool) {
    if !st.running || st.paused || st.shutdown {
        return;
    }
    ensure_workers(inner, st);
    let starving = starving && st.last_starved_start.is_none_or(|t| t.elapsed() >= STARVING_AFTER);
    let next = {
        let active: Vec<Active> = st
            .jobs
            .iter()
            .filter(|j| j.rt.is_some() && !j.paused)
            .map(|j| Active { producer_done: j.producer_done, queued: j.tasks.len(), probing: j.status == JobStatus::Probing, disk: &j.disk })
            .collect();
        // Queued jobs, best first: priority, then position.
        let mut queued: Vec<Queued> = (0..st.jobs.len())
            .filter(|&i| st.jobs[i].status == JobStatus::Queued && st.jobs[i].rt.is_none() && !st.jobs[i].paused)
            .map(|i| Queued { idx: i, disk: &st.jobs[i].disk, ahead: false })
            .collect();
        queued.sort_by_key(|q| (st.jobs[q.idx].priority, q.idx));
        if let Some(q) = queued.first_mut() {
            q.ahead = active.iter().all(|a| a.producer_done) && reads_ahead(inner, &st.jobs[q.idx]);
        }
        next_job(&active, &queued, st.workers_target, starving)
    };
    let Some((idx, alongside)) = next else { return };
    if alongside {
        st.last_starved_start = Some(Instant::now());
    }
    start_job(inner, st, idx);
}

/// Loose images that may be read now, in the batch being read into the read-ahead memory: a
/// single file that fits, or a folder without archives (its reader then waits for memory
/// itself) that won't first be probed. Archives keep starting one after another.
fn reads_ahead(inner: &Inner, j: &Job) -> bool {
    match j.kind {
        JobKind::File(_) => inner.mem.room_for(j.size),
        JobKind::Folder => {
            let gated = job_settings(inner, j).gate.enabled && !j.bypass_gate;
            !gated && j.totals.as_ref().is_some_and(|t| t.archives == 0) && inner.mem.room_for(1)
        }
        JobKind::Archive(_) => false,
    }
}

/// A queued job, for the start decision.
#[derive(Clone, Copy, Debug)]
struct Queued<'a> {
    idx: usize,
    disk: &'a [String],
    /// Loose images that may be read now ([`reads_ahead`]).
    ahead: bool,
}

/// What the start decision needs to know about an active job.
#[derive(Clone, Copy, Debug)]
struct Active<'a> {
    /// All its input is read (the producer finished).
    producer_done: bool,
    queued: usize,
    probing: bool,
    disk: &'a [String],
}

/// The job to start (an index from `queued`, best first), and whether it starts alongside a
/// reader because workers starve.
fn next_job(active: &[Active], queued: &[Queued], workers: usize, starving: bool) -> Option<(usize, bool)> {
    let first = *queued.first()?;
    let waiting: usize = active.iter().map(|a| a.queued).sum();
    if active.is_empty() || (active.iter().all(|a| a.producer_done) && (waiting < workers || first.ahead)) {
        return Some((first.idx, false));
    }
    if !starving || active.iter().any(|a| a.probing) {
        return None;
    }
    let reading: Vec<&[String]> = active.iter().filter(|a| !a.producer_done).map(|a| a.disk).collect();
    queued.iter().find(|q| !reading.iter().any(|r| crate::diskid::overlaps(r, q.disk))).map(|q| (q.idx, true))
}

fn start_job(inner: &Arc<Inner>, st: &mut State, idx: usize) {
    let settings = job_settings(inner, &st.jobs[idx]);
    let passwords = password_ctx(inner, &st.jobs[idx], &settings);
    let tools = inner.tools.read().clone();
    let j = &mut st.jobs[idx];
    j.reset_runtime();
    // Errors are kept per run.
    inner.job_errors.lock().remove(&j.id);
    // A single file is not worth probing: the per-file minimum saving covers it.
    let gate = settings.gate.enabled && !j.bypass_gate && !matches!(j.kind, JobKind::File(_));
    let rt = Arc::new(JobRt {
        id: j.id,
        path: j.path.clone(),
        kind: j.kind,
        disk: j.disk.clone(),
        out_disk: match &settings.output.out_dir {
            Some(o) => crate::diskid::disk_key(o),
            None => j.disk.clone(),
        },
        early_abort: AtomicBool::new(settings.gate.early_abort && !j.bypass_gate),
        gate,
        settings,
        tools,
        cancel: AtomicBool::new(false),
        passwords,
        skip_groups: Default::default(),
        dir_restore: Default::default(),
        moved_to_recycled: AtomicBool::new(false),
    });
    j.rt = Some(rt.clone());
    j.status = if gate { JobStatus::Probing } else { JobStatus::Running };
    j.note.clear();
    // The job's clock starts when it starts reading (`reading_started`), after the scans.
    j.started_at = None;
    let id = j.id;
    st.idle_reported = false;
    let inner2 = inner.clone();
    std::thread::Builder::new()
        .name(format!("jxl-job-{id}"))
        .spawn(move || super::produce::producer_main(inner2, rt))
        .expect("spawn producer");
    let _ = inner.events.send(Event::JobChanged(id));
}

// ---------------------------------------------------------------- workers

fn worker_main(inner: Arc<Inner>) {
    loop {
        let (rt, task, threads) = {
            let mut st = inner.state.lock();
            // Since when this worker has had nothing to do while jobs are active.
            let mut idle_since: Option<Instant> = None;
            loop {
                if st.shutdown || st.workers_alive > st.workers_target {
                    st.workers_alive -= 1;
                    return;
                }
                if let Some((rt, task)) = pick(&mut st) {
                    inner.mem.started(task.mem);
                    sync_clocks(&mut st);
                    if st.stats.encoding == 0 {
                        st.stats.encode_since = Some(Instant::now());
                    }
                    st.stats.encoding += 1;
                    maybe_start(&inner, &mut st);
                    let threads = threads_for(&st, rt.settings.perf.threads_per_process);
                    st.threads_in_use += threads.max(0) as usize;
                    break (rt, task, threads);
                }
                let active = st.running && !st.paused && st.jobs.iter().any(|j| j.rt.is_some() && !j.paused);
                if active {
                    // Out of work: don't wait for the refill mark.
                    inner.mem.refill();
                    if idle_since.get_or_insert_with(Instant::now).elapsed() >= STARVING_AFTER {
                        start_if_needed(&inner, &mut st, true);
                        idle_since = Some(Instant::now());
                    }
                    inner.cv.wait_for(&mut st, Duration::from_millis(500));
                } else {
                    idle_since = None;
                    inner.cv.wait(&mut st);
                }
            }
        };
        let id = rt.id;
        let queued = execute(&inner, &rt, task, threads);
        encode_done(&inner, threads.max(0) as usize);
        if !queued {
            finish_task(&inner, id, None);
        }
    }
}

/// cjxl threads for a task that is starting now.
fn threads_for(st: &State, base: i32) -> i32 {
    let (left, more_coming) = files_left(st);
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    task_threads(base, st.workers_target, st.threads_in_use, left, more_coming, cpus)
}

/// Files not started yet: the queued ones plus those producers said they will still queue.
/// `true` when that is not known: a producer that hasn't said how many (a folder with archives
/// still to read, an archive without a listing), or a job waiting to start.
fn files_left(st: &State) -> (usize, bool) {
    let mut left = 0;
    let mut unknown = false;
    for j in st.jobs.iter().filter(|j| !j.paused) {
        if j.rt.is_some() {
            left += j.tasks.len();
            if !j.producer_done {
                match j.promised {
                    Some(n) => left += n,
                    None => unknown = true,
                }
            }
        } else if j.status == JobStatus::Queued {
            unknown = true;
        }
    }
    (left, unknown)
}

/// The producer will queue at most `n` more tasks and then be done.
pub(crate) fn promise(inner: &Arc<Inner>, id: u64, n: usize) {
    if let Some(j) = inner.state.lock().job_mut(id) {
        j.promised = Some(n);
    }
}

/// Threads per cjxl is normally `base` (many processes with few threads use the CPU best). When
/// fewer files are left than workers and no more are coming, the files left share the thread
/// budget the workers would use (`workers × base`, minus what running encodes have), up to one
/// thread per CPU. E.g. 5 large PNGs on 24 workers × 2: 9 threads each instead of 2. At the end
/// of a long job this changes nothing: the last files start while the others still run.
pub(crate) fn task_threads(base: i32, workers: usize, in_use: usize, queued_after: usize, more_coming: bool, cpus: usize) -> i32 {
    if base <= 0 || more_coming || queued_after + 1 >= workers {
        return base;
    }
    let b = base as usize;
    let free = (workers * b).saturating_sub(in_use);
    (free / (queued_after + 1)).clamp(b, cpus.max(b)) as i32
}

fn pick(st: &mut State) -> Option<(Arc<JobRt>, Task)> {
    if !st.running || st.paused {
        return None;
    }
    let mut best: Option<usize> = None;
    for (i, j) in st.jobs.iter().enumerate() {
        if j.paused || j.tasks.is_empty() || j.rt.is_none() {
            continue;
        }
        if best.is_none_or(|b| j.priority < st.jobs[b].priority) {
            best = Some(i);
        }
    }
    let j = &mut st.jobs[best?];
    let t = j.tasks.pop_front()?;
    j.in_flight += 1;
    Some((j.rt.clone()?, t))
}

/// Queue a task for a job. Returns false (and cleans up) when the job is gone or canceled.
pub(crate) fn push_task(inner: &Arc<Inner>, rt: &JobRt, task: Task) -> bool {
    let mut st = inner.state.lock();
    match st.job_mut(rt.id) {
        Some(j) if j.rt.is_some() && !rt.canceled() => {
            j.tasks.push_back(task);
            if let Some(n) = &mut j.promised {
                *n = n.saturating_sub(1);
            }
            inner.cv.notify_one();
            true
        }
        _ => {
            drop(st);
            inner.mem.release(task.mem);
            if let Some(u) = &task.unit {
                unit_release(inner, rt, u);
            }
            false
        }
    }
}

/// Record a finished item: job stats, remaining work, events.
pub(crate) fn record(inner: &Arc<Inner>, rt: &JobRt, r: ItemResult, group: Option<Group>, size: u64) {
    record_with(inner, rt, r, group, size, true);
}

/// `record`; without `progress` the remaining work and overall bytes/files done are left alone
/// (counted when it was encoded: [`count_encoded`]).
fn record_with(inner: &Arc<Inner>, rt: &JobRt, r: ItemResult, group: Option<Group>, size: u64, progress: bool) {
    {
        let mut st = inner.state.lock();
        if let Some(j) = st.job_mut(rt.id) {
            let s = &mut j.stats;
            match r.outcome {
                ItemOutcome::Converted => {
                    s.converted += 1;
                    s.in_bytes += r.in_bytes;
                    s.out_bytes += r.out_bytes;
                }
                ItemOutcome::Kept => {
                    s.kept += 1;
                    s.in_bytes += r.in_bytes;
                    s.out_bytes += r.in_bytes;
                }
                ItemOutcome::Skipped => s.skipped += 1,
                ItemOutcome::Copied => s.copied += 1,
                ItemOutcome::Failed => s.failed += 1,
            }
            if let Some(g) = group.filter(|_| progress) {
                if r.outcome != ItemOutcome::Copied {
                    j.processed.add(g, size);
                }
            }
        }
        if progress && matches!(r.outcome, ItemOutcome::Converted | ItemOutcome::Kept) {
            st.stats.in_done += r.in_bytes;
            st.stats.out_done += if r.outcome == ItemOutcome::Converted { r.out_bytes } else { r.in_bytes };
            st.stats.files += 1;
        }
    }
    match r.outcome {
        ItemOutcome::Failed => inner.log(LogLevel::Error, Some(rt.id), format!("{}: {}", r.name, r.note)),
        ItemOutcome::Skipped if !r.note.is_empty() => inner.log(LogLevel::Info, Some(rt.id), format!("{}: skipped ({})", r.name, r.note)),
        _ => {}
    }
    inner.results.lock().push(r.clone());
    inner.emit(Event::Item(r));
}

pub(crate) fn item(rt: &JobRt, name: &str, kind: Option<ImageKind>, outcome: ItemOutcome, in_bytes: u64, out_bytes: u64, secs: f64, verified: bool, note: impl Into<String>) -> ItemResult {
    ItemResult { job: rt.id, name: name.to_string(), kind, outcome, in_bytes, out_bytes, secs, verified, note: note.into() }
}

/// Write a loose output file honoring the existing-file policy. Returns the path written.
fn write_loose(out: &Path, data: &[u8], existing: ExistingPolicy, sync: bool) -> std::io::Result<PathBuf> {
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d)?;
    }
    let target = match existing {
        ExistingPolicy::Rename if out.exists() => fsops::unique_path(out),
        _ => out.to_path_buf(),
    };
    fsops::write_atomic(&target, data, existing == ExistingPolicy::Overwrite, sync)?;
    Ok(target)
}

pub(crate) fn write_entry(path: &Path, data: &[u8], times: &meta::Times) -> std::io::Result<()> {
    fsops::write_new(path, data)?;
    if !times.is_empty() {
        let _ = meta::apply_times(path, times);
    }
    Ok(())
}

/// Encode a task. What there is to write goes to the write queue: true then (the writer ends the
/// task); false when the task is over (nothing to write).
fn execute(inner: &Arc<Inner>, rt: &Arc<JobRt>, mut task: Task, threads: i32) -> bool {
    let aborted = |t: &Task| rt.canceled() || t.unit.as_ref().is_some_and(|u| u.is_aborted());
    let end = |inner: &Arc<Inner>, t: Task| {
        inner.mem.release_encoded(t.mem);
        if let Some(u) = &t.unit {
            unit_release(inner, rt, u);
        }
    };
    if aborted(&task) {
        end(inner, task);
        return false;
    }
    let s = &rt.settings;
    let params = convert::Params {
        settings: s,
        tools: &rt.tools,
        proc: &inner.proc,
        job: rt.id,
        cancel: &rt.cancel,
        label: &task.display,
        threads,
        verify: convert::wants_verify(s),
        min_saving_pct: Some(s.output.min_file_saving_pct),
    };
    let outcome = convert::convert(&params, &task.file_name, &task.src);
    let n = task.src.len() as u64;
    if let Outcome::Converted { kind, secs, .. } = &outcome {
        inner.rates.lock().add(kind.group(), n, *secs);
    }
    enum Next {
        End,
        Record,
        Write(u64),
    }
    // Inside an archive the original is written when it is kept or failed.
    let in_archive = task.unit.is_some() && task.orig_out.is_some();
    let next = match &outcome {
        Outcome::Canceled => Next::End,
        _ if aborted(&task) => Next::End,
        Outcome::Converted { jxl, .. } => Next::Write(jxl.len() as u64),
        Outcome::Keep { .. } | Outcome::Failed { .. } if in_archive => Next::Write(n),
        _ => Next::Record,
    };
    match next {
        Next::End => {
            end(inner, task);
            false
        }
        Next::Record => {
            write_result(inner, rt, task, outcome, false);
            false
        }
        Next::Write(bytes) => {
            // What is written takes the input's place in memory until it is written.
            inner.mem.release_encoded(std::mem::take(&mut task.mem));
            inner.mem.hold_output(bytes);
            let out = match &outcome {
                Outcome::Converted { jxl, .. } => Some(jxl.len() as u64),
                Outcome::Keep { .. } => Some(n),
                _ => None,
            };
            count_encoded(inner, rt.id, task.group, task.size, n, out);
            writes_pending(inner, rt.id, Written::Task);
            let rt2 = rt.clone();
            super::write::queue(inner, super::write::WriteItem { rt: rt.clone(), bytes, written: Written::Task, work: Box::new(move |inner| write_result(inner, &rt2, task, outcome, true)) });
            true
        }
    }
}

/// Write what a task produced and record it: in the write queue (`counted`: its progress was
/// counted when encoded), or right away when nothing is written (a loose file kept or failed).
fn write_result(inner: &Arc<Inner>, rt: &Arc<JobRt>, task: Task, outcome: Outcome, counted: bool) {
    crate::ioprio::set_thread(inner.settings.read().perf.io_priority);
    let Task { unit, src, display, file_name: _, out, orig_out, times, attrs, size, group, mem, original } = task;
    let unit_done = |inner: &Arc<Inner>| {
        inner.mem.release_encoded(mem);
        if let Some(u) = &unit {
            unit_release(inner, rt, u);
        }
    };
    let bytes = src;
    let s = &rt.settings;
    let n = bytes.len() as u64;
    // A stopped archive's partial folder is removed: nothing more goes there. A loose file
    // already encoded is still written.
    let aborted_now = || unit.as_ref().is_some_and(|u| rt.canceled() || u.is_aborted());
    match outcome {
        Outcome::Canceled => {}
        _ if aborted_now() => {}
        Outcome::Converted { jxl, kind, secs, note, warn, lost, verified } => {
            let warned = || {
                if let Some(w) = &warn {
                    inner.log(LogLevel::Warn, Some(rt.id), format!("{display}: {w}"));
                }
            };
            let note = [note, warn.clone()].into_iter().flatten().collect::<Vec<_>>().join("; ");
            match &unit {
                None => {
                    let sync = s.originals.policy != OriginalsPolicy::Keep;
                    match write_loose(&out, &jxl, s.output.existing, sync) {
                        Ok(written) => {
                            let _ = meta::apply_times(&written, &times);
                            let _ = meta::apply_attrs(&written, &attrs);
                            let mut note = note;
                            match (original.as_deref().filter(|_| s.originals.policy != OriginalsPolicy::Keep), warn.as_ref().filter(|_| lost)) {
                                // Metadata lost with the original: it stays.
                                (Some(_), Some(w)) => {
                                    inner.log(LogLevel::Warn, Some(rt.id), format!("{display}: {w}; original kept"));
                                    note = format!("{note}; original kept");
                                }
                                (Some(orig), None) => {
                                    warned();
                                    if let Err(e) = remove_original(inner, rt, orig, false) {
                                        note = format!("original not removed: {e}");
                                    }
                                }
                                (None, _) => warned(),
                            }
                            let r = item(rt, &display, Some(kind), ItemOutcome::Converted, n, jxl.len() as u64, secs, verified, note);
                            record_with(inner, rt, r, Some(group), size, !counted);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                            record_with(inner, rt, item(rt, &display, Some(kind), ItemOutcome::Skipped, n, 0, secs, false, "output exists"), Some(group), size, !counted);
                        }
                        Err(e) => {
                            record_with(inner, rt, item(rt, &display, Some(kind), ItemOutcome::Failed, n, 0, secs, false, format!("write {}: {e}", out.display())), Some(group), size, !counted);
                        }
                    }
                }
                Some(u) => {
                    let out_len = jxl.len() as u64;
                    match write_entry(&out, &jxl, &times) {
                        Ok(()) => {
                            u.converted.fetch_add(1, Ordering::Relaxed);
                            if lost {
                                u.warned.fetch_add(1, Ordering::Relaxed);
                            }
                            u.img_in.fetch_add(n, Ordering::Relaxed);
                            u.img_out.fetch_add(out_len, Ordering::Relaxed);
                            u.img_count.fetch_add(1, Ordering::Relaxed);
                            warned();
                            let r = item(rt, &display, Some(kind), ItemOutcome::Converted, n, out_len, secs, verified, note);
                            record_with(inner, rt, r, Some(group), size, !counted);
                        }
                        Err(e) => {
                            u.errors.fetch_add(1, Ordering::Relaxed);
                            record_with(inner, rt, item(rt, &display, Some(kind), ItemOutcome::Failed, n, 0, secs, false, format!("write: {e}")), Some(group), size, !counted);
                        }
                    }
                    check_early_abort(inner, rt, u);
                }
            }
        }
        Outcome::Keep { kind, reason, secs, jxl_len } => {
            let note = match jxl_len {
                Some(l) => format!("{reason}; jxl would be {}", crate::util::human_bytes(l)),
                None => reason,
            };
            match (&unit, &orig_out) {
                (Some(u), Some(orig)) => {
                    match write_entry(orig, &bytes, &times) {
                        Ok(()) => {
                            u.kept.fetch_add(1, Ordering::Relaxed);
                            if jxl_len.is_some() {
                                u.img_in.fetch_add(n, Ordering::Relaxed);
                                u.img_out.fetch_add(n, Ordering::Relaxed);
                                u.img_count.fetch_add(1, Ordering::Relaxed);
                            }
                            record_with(inner, rt, item(rt, &display, kind, ItemOutcome::Kept, n, n, secs, false, note), Some(group), size, !counted);
                        }
                        Err(e) => {
                            u.errors.fetch_add(1, Ordering::Relaxed);
                            record_with(inner, rt, item(rt, &display, kind, ItemOutcome::Failed, n, 0, secs, false, format!("write: {e}")), Some(group), size, !counted);
                        }
                    }
                    check_early_abort(inner, rt, u);
                }
                _ => {
                    let outcome = if jxl_len.is_some() { ItemOutcome::Kept } else { ItemOutcome::Skipped };
                    record_with(inner, rt, item(rt, &display, kind, outcome, n, n, secs, false, note), Some(group), size, !counted);
                }
            }
        }
        Outcome::Failed { kind, reason } => {
            if let (Some(u), Some(orig)) = (&unit, &orig_out) {
                u.errors.fetch_add(1, Ordering::Relaxed);
                let note = match write_entry(orig, &bytes, &times) {
                    Ok(()) => {
                        if let Ok(rel) = orig.strip_prefix(&u.partial) {
                            u.failed_rels.lock().push(rel.to_path_buf());
                        }
                        format!("{reason} (original written instead)")
                    }
                    Err(e) => format!("{reason}; writing original failed: {e}"),
                };
                record_with(inner, rt, item(rt, &display, kind, ItemOutcome::Failed, n, 0, 0.0, false, note), Some(group), size, !counted);
            } else {
                record_with(inner, rt, item(rt, &display, kind, ItemOutcome::Failed, n, 0, 0.0, false, reason), Some(group), size, !counted);
            }
        }
    }
    drop(bytes);
    unit_done(inner);
}

/// Early abort: after the first part of an archive's image data, stop if the saving is too low.
fn check_early_abort(inner: &Arc<Inner>, rt: &JobRt, u: &Unit) {
    if !rt.early_abort.load(Ordering::Relaxed) || u.checked.load(Ordering::Relaxed) {
        return;
    }
    let total = if u.image_total > 0 { u.image_total } else { u.unlisted_bytes };
    let done = u.img_in.load(Ordering::Relaxed);
    let frac = rt.settings.gate.early_abort_fraction.clamp(0.01, 1.0);
    if total == 0 || u.img_count.load(Ordering::Relaxed) < 3 || (done as f64) < total as f64 * frac {
        return;
    }
    if u.checked.swap(true, Ordering::Relaxed) {
        return;
    }
    let out = u.img_out.load(Ordering::Relaxed);
    let saving = 100.0 * (1.0 - out as f64 / done.max(1) as f64);
    let min = rt.settings.gate.min_saving_pct;
    if saving < min {
        let msg = format!("early abort: saving {saving:.1}% after {:.0}% of the images is below {min}%", 100.0 * done as f64 / total as f64);
        *u.abort_reason.lock() = Some(msg.clone());
        u.aborted.store(true, Ordering::Relaxed);
        inner.log(LogLevel::Warn, Some(rt.id), format!("{}: {msg}", u.display));
    } else {
        inner.log(LogLevel::Info, Some(rt.id), format!("{}: early check passed (saving {saving:.1}%)", u.display));
    }
}

// ---------------------------------------------------------------- archive units

pub(crate) fn unit_release(inner: &Arc<Inner>, rt: &JobRt, u: &Arc<Unit>) {
    if u.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
        finalize_unit(inner, rt, u);
    }
}

fn only_child_dir(dir: &Path) -> Option<std::ffi::OsString> {
    let mut it = std::fs::read_dir(dir).ok()?;
    let first = it.next()?.ok()?;
    if it.next().is_some() || !first.file_type().ok()?.is_dir() {
        return None;
    }
    Some(first.file_name())
}

fn finalize_unit(inner: &Arc<Inner>, rt: &JobRt, u: &Arc<Unit>) {
    // Claims stay for the session (later archives with the same root folder get their own
    // names); a failed or aborted extraction releases its claim.
    let unclaim = || {
        let mut c = inner.claimed.lock();
        if c.get(&u.claim).is_some_and(|a| *a == u.archive) {
            c.remove(&u.claim);
        }
    };
    if rt.canceled() || u.is_aborted() {
        let _ = std::fs::remove_dir_all(&u.partial);
        unclaim();
        if let Some(reason) = u.abort_reason.lock().clone() {
            let mut st = inner.state.lock();
            if let Some(j) = st.job_mut(rt.id) {
                if j.kind != JobKind::Folder {
                    j.verdict = Some((JobStatus::Skipped, reason));
                }
            }
        }
        return;
    }
    let wrote = walkdir::WalkDir::new(&u.partial).into_iter().filter_map(Result::ok).any(|e| e.file_type().is_file());
    if !wrote && u.errors.load(Ordering::Relaxed) > 0 {
        // Nothing new could be extracted (the errors are logged and counted): no empty output
        // folder. Checking an existing folder, the rest of the archive is there, so it counts
        // as done (with errors), not as failed outright.
        let _ = std::fs::remove_dir_all(&u.partial);
        if u.resume.is_some() {
            bump_archive(inner, rt, true);
        } else {
            unclaim();
        }
        return;
    }
    if let Some(r) = &u.resume {
        if !wrote && u.errors.load(Ordering::Relaxed) == 0 {
            let _ = std::fs::remove_dir_all(&u.partial);
            let present = r.present.load(Ordering::Relaxed);
            inner.log(LogLevel::Info, Some(rt.id), format!("{}: output folder complete, nothing was missing ({present} entries already there)", u.display));
            bump_archive(inner, rt, true);
            return;
        }
    }
    let (src, target, strip) = match u.smart_root.then(|| only_child_dir(&u.partial)).flatten() {
        Some(child) => (u.partial.join(&child), u.parent.join(&child), Some(PathBuf::from(child))),
        None => (u.partial.clone(), u.target.clone(), None),
    };
    let mut target = target;
    let merge = target.exists() && (u.merge || rt.settings.output.existing == ExistingPolicy::Overwrite);
    if target.exists() && !merge {
        target = fsops::unique_path(&target);
    }
    let moved = if merge { fsops::merge_move(&src, &target) } else { std::fs::rename(&src, &target) };
    if let Err(e) = moved {
        u.errors.fetch_add(1, Ordering::Relaxed);
        inner.log(LogLevel::Error, Some(rt.id), format!("{}: could not move {} to {}: {e}", u.display, src.display(), target.display()));
        unclaim();
        bump_archive(inner, rt, false);
        return;
    }
    if strip.is_some() {
        let _ = std::fs::remove_dir(&u.partial);
    }
    // Directory times, deepest first; the root gets the archive's times unless it has its own entry.
    let mut dirs: Vec<(PathBuf, meta::Times)> = Vec::new();
    let mut root_has_entry = false;
    for (rel, t) in u.dirs.lock().iter() {
        let rel = match &strip {
            Some(s) => match rel.strip_prefix(s) {
                Ok(r) => r.to_path_buf(),
                Err(_) => continue,
            },
            None => rel.clone(),
        };
        if rel.as_os_str().is_empty() {
            root_has_entry = true;
        }
        dirs.push((target.join(rel), *t));
    }
    if !root_has_entry {
        dirs.push((target.clone(), u.root_times));
    }
    if !merge {
        // Folders without their own archive entry get the archive's modification time.
        let known: std::collections::HashSet<PathBuf> = dirs.iter().map(|(p, _)| p.clone()).collect();
        let implied = meta::Times::modified_only(u.root_times.modified);
        for e in walkdir::WalkDir::new(&target).min_depth(1).into_iter().filter_map(Result::ok) {
            if e.file_type().is_dir() && !known.contains(e.path()) {
                dirs.push((e.path().to_path_buf(), implied));
            }
        }
    }
    dirs.sort_by_key(|(p, _)| std::cmp::Reverse(p.components().count()));
    for (p, t) in &dirs {
        if p.is_dir() {
            let _ = meta::apply_times(p, t);
        }
    }
    // Failed images whose original was written instead: remembered, so a later check of this
    // folder converts them again. Ones that worked this time replace their original.
    let failed_now: Vec<PathBuf> = u
        .failed_rels
        .lock()
        .iter()
        .map(|rel| match &strip {
            Some(s) => target.join(rel.strip_prefix(s).unwrap_or(rel)),
            None => target.join(rel),
        })
        .collect();
    let mut fixed = Vec::new();
    let mut redone = Vec::new();
    if let Some(r) = &u.resume {
        for (orig, jxl) in r.redo.lock().iter() {
            // Off the list in any case (re-added below if it failed again).
            redone.push(orig.clone());
            if jxl.exists() && orig != jxl {
                if let Err(e) = std::fs::remove_file(orig) {
                    inner.log(LogLevel::Warn, Some(rt.id), format!("{}: could not remove {}: {e}", u.display, rt.short(orig)));
                    continue;
                }
                fixed.push(orig.clone());
            }
        }
    }
    super::persist::update_failed(&failed_now, &redone);
    let errors = u.errors.load(Ordering::Relaxed);
    let conv = u.converted.load(Ordering::Relaxed);
    let copied = u.copied.load(Ordering::Relaxed);
    let kept = u.kept.load(Ordering::Relaxed);
    let mut parts = vec![format!("{conv} converted")];
    if kept > 0 {
        parts.push(format!("{kept} kept as original"));
    }
    parts.push(format!("{copied} copied"));
    if let Some(r) = &u.resume {
        parts.push(format!("{} already there", r.present.load(Ordering::Relaxed)));
        if !fixed.is_empty() {
            parts.push(format!("{} failed before, now converted", fixed.len()));
        }
    }
    if errors > 0 {
        parts.push(format!("{errors} error{}", if errors == 1 { "" } else { "s" }));
    }
    inner.log(if errors > 0 { LogLevel::Warn } else { LogLevel::Info }, Some(rt.id), format!("{} -> {} ({})", u.display, rt.short(&target), parts.join(", ")));
    let policy = rt.settings.originals.policy;
    let warned = u.warned.load(Ordering::Relaxed);
    if policy != OriginalsPolicy::Keep && !u.sources.is_empty() {
        if errors > 0 {
            inner.log(LogLevel::Warn, Some(rt.id), format!("{}: original kept because of errors", u.display));
        } else if warned > 0 {
            let files = if warned == 1 { "1 image" } else { "images" };
            let n = if warned == 1 { String::new() } else { format!("{warned} ") };
            inner.log(LogLevel::Warn, Some(rt.id), format!("{}: original kept: {n}{files} lost metadata (see the warnings above)", u.display));
        } else {
            for s in &u.sources {
                let _ = remove_original(inner, rt, s, true);
            }
        }
    }
    {
        let mut st = inner.state.lock();
        if let Some(j) = st.job_mut(rt.id) {
            j.processed.unlisted_bytes += u.unlisted_bytes;
        }
    }
    // Failed images and archive problems are counted where they happen.
    bump_archive(inner, rt, true);
}

/// The folder a job works in: the folder added, or the folder of the file or archive added.
fn job_root(rt: &JobRt) -> PathBuf {
    match rt.kind {
        JobKind::Folder => rt.path.clone(),
        _ => rt.path.parent().map(Path::to_path_buf).unwrap_or_default(),
    }
}

/// Apply the originals policy to `orig`. Logged: failures, the first move to the recycled folder,
/// and (`log_each`, for archives) every removal.
fn remove_original(inner: &Arc<Inner>, rt: &JobRt, orig: &Path, log_each: bool) -> Result<(), std::io::Error> {
    let root = job_root(rt);
    // A recycled folder may be created in the job's folder: keep that folder's date too.
    if rt.settings.output.restore_parent_mtime && rt.settings.originals.policy == OriginalsPolicy::Recycle {
        let mut d = rt.dir_restore.lock();
        if !d.iter().any(|(p, _)| *p == root) {
            d.push((root.clone(), meta::Times::of(&root)));
        }
    }
    match fsops::remove_original(orig, rt.settings.originals.policy, &root) {
        Ok(fsops::Removed::Moved(to)) => {
            if log_each {
                inner.log(LogLevel::Info, Some(rt.id), format!("{}: original moved to {}", rt.short(orig), rt.short(&to)));
            }
            if !rt.moved_to_recycled.swap(true, Ordering::Relaxed) {
                let dir = root.join(fsops::RECYCLED_DIR);
                inner.log(LogLevel::Info, Some(rt.id), format!("no Recycle Bin for {}: originals are moved to {}, under their own paths", root.display(), dir.display()));
            }
            Ok(())
        }
        Ok(_) if !log_each => Ok(()),
        Ok(r) => {
            let what = if r == fsops::Removed::Recycled { "recycled" } else { "deleted" };
            inner.log(LogLevel::Info, Some(rt.id), format!("{}: original {what}", rt.short(orig)));
            Ok(())
        }
        Err(e) => {
            inner.log(LogLevel::Warn, Some(rt.id), format!("{}: could not remove original: {e}", rt.short(orig)));
            Err(e)
        }
    }
}

fn bump_archive(inner: &Arc<Inner>, rt: &JobRt, ok: bool) {
    let mut st = inner.state.lock();
    if let Some(j) = st.job_mut(rt.id) {
        if ok {
            j.stats.archives_done += 1;
        } else {
            j.stats.archive_errors += 1;
        }
    }
}

// ---------------------------------------------------------------- completion

/// A task is over; `encoded`: it was picked by a worker (not drained by a cancel).
/// A worker finished an encode (its output may still wait to be written).
fn encode_done(inner: &Arc<Inner>, threads: usize) {
    let mut st = inner.state.lock();
    st.threads_in_use = st.threads_in_use.saturating_sub(threads);
    st.stats.encoding = st.stats.encoding.saturating_sub(1);
    if st.stats.encoding == 0 {
        if let Some(t) = st.stats.encode_since.take() {
            st.stats.encode_accum += t.elapsed();
        }
    }
    maybe_start(inner, &mut st);
}

/// What goes to the write queue.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Written {
    /// An encoded task (already counted in `in_flight`).
    Task,
    /// An archive entry copied as it is.
    Copy,
}

/// Something of job `id` goes to the write queue: its job stays open until it is written.
pub(crate) fn writes_pending(inner: &Arc<Inner>, id: u64, w: Written) {
    let mut st = inner.state.lock();
    if let Some(j) = st.job_mut(id) {
        j.writing += 1;
        match w {
            Written::Task => j.encoded += 1,
            Written::Copy => j.in_flight += 1,
        }
    }
    sync_clocks(&mut st);
    drop(st);
    // A file encoded is an event: progress, speed and time left move now.
    inner.emit(Event::JobChanged(id));
}

/// An encoded task whose output goes to the write queue counts as done for progress, speed and
/// time left now, not when its batch is written. `out`: bytes of the result, None if it failed.
fn count_encoded(inner: &Arc<Inner>, id: u64, group: Group, size: u64, n: u64, out: Option<u64>) {
    let mut st = inner.state.lock();
    if let Some(j) = st.job_mut(id) {
        j.processed.add(group, size);
    }
    if let Some(out) = out {
        st.stats.in_done += n;
        st.stats.out_done += out;
        st.stats.files += 1;
    }
}

/// A task (or write) of job `id` is over; `written`: it came through the write queue.
pub(crate) fn finish_task(inner: &Arc<Inner>, id: u64, written: Option<Written>) {
    let done = {
        let mut st = inner.state.lock();
        let Some(j) = st.job_mut(id) else { return };
        j.in_flight = j.in_flight.saturating_sub(1);
        if let Some(w) = written {
            j.writing = j.writing.saturating_sub(1);
            if w == Written::Task {
                j.encoded = j.encoded.saturating_sub(1);
            }
        }
        let r = take_if_complete(j);
        sync_clocks(&mut st);
        r
    };
    if let Some(rt) = done {
        finish_job(inner, rt);
    } else {
        let mut st = inner.state.lock();
        maybe_start(inner, &mut st);
    }
}

/// The job waits for the scans of its disk (`waiting`), or has started reading: its clock
/// starts now, so its elapsed time is the compression stage only.
pub(crate) fn reading_started(inner: &Arc<Inner>, id: u64, waiting: bool) {
    const NOTE: &str = "waiting for scans to finish";
    {
        let mut st = inner.state.lock();
        let Some(j) = st.job_mut(id) else { return };
        if waiting {
            j.note = NOTE.into();
        } else {
            if j.note == NOTE {
                j.note.clear();
            }
            j.reading = true;
        }
        sync_clocks(&mut st);
    }
    inner.emit(Event::JobChanged(id));
}

/// Run each job's clock only while it works: past its wait for scans, reading or encoding, and not
/// paused (a paused job still counts while its last encodes finish). A job whose input is all in
/// memory waiting for a free worker, or whose outputs wait in the write queue, doesn't work either. So elapsed time, and the speed and time
/// left shown with it, don't drift while paused or waiting.
pub(crate) fn sync_clocks(st: &mut State) {
    let queue_on = st.running && !st.paused;
    for j in st.jobs.iter_mut().filter(|j| j.rt.is_some()) {
        let run = j.reading && (j.in_flight > j.writing || (queue_on && !j.paused && !j.producer_done));
        match (run, j.started_at) {
            (true, None) => j.started_at = Some(Instant::now()),
            (false, Some(t)) => {
                j.elapsed += t.elapsed();
                j.started_at = None;
            }
            _ => {}
        }
    }
}

/// Called by the producer when it has queued everything.
pub(crate) fn producer_done(inner: &Arc<Inner>, id: u64, verdict: Option<(JobStatus, String)>) {
    let done = {
        let mut st = inner.state.lock();
        let Some(j) = st.job_mut(id) else { return };
        j.producer_done = true;
        if verdict.is_some() {
            j.verdict = verdict;
        }
        if j.status == JobStatus::Probing {
            j.status = JobStatus::Running;
        }
        let r = take_if_complete(j);
        sync_clocks(&mut st);
        if r.is_none() {
            maybe_start(inner, &mut st);
        }
        r
    };
    if let Some(rt) = done {
        finish_job(inner, rt);
    }
}

fn take_if_complete(j: &mut Job) -> Option<Arc<JobRt>> {
    if j.rt.is_some() && j.producer_done && j.tasks.is_empty() && j.in_flight == 0 && !j.finishing {
        j.finishing = true;
        j.rt.clone()
    } else {
        None
    }
}

/// The line logged when a job ends.
pub(crate) fn job_summary(name: &str, status: JobStatus, s: &super::JobStats, elapsed: Duration) -> String {
    format!(
        "{}: {} — {} converted, {} kept, {} skipped, {} failed{}{}; {} → {} (saved {}) in {}",
        name,
        status.label(),
        s.converted,
        s.kept,
        s.skipped,
        s.failed,
        if s.archive_errors > 0 { format!(", {}", archive_errors_text(s.archive_errors)) } else { String::new() },
        if s.copied > 0 { format!(", {} copied", s.copied) } else { String::new() },
        crate::util::human_bytes(s.in_bytes),
        crate::util::human_bytes(s.out_bytes),
        crate::util::human_bytes(s.in_bytes.saturating_sub(s.out_bytes)),
        crate::util::human_duration(elapsed),
    )
}

/// "1 archive error", "3 archive errors".
pub fn archive_errors_text(n: u64) -> String {
    format!("{n} archive error{}", if n == 1 { "" } else { "s" })
}

/// Status for a finished run.
pub fn finished_status_for(stats: &super::JobStats, needs_password: bool, fatal: bool) -> JobStatus {
    let any_ok = stats.converted + stats.kept + stats.copied + stats.archives_done > 0;
    let errors = stats.failed + stats.archive_errors;
    if fatal || (errors > 0 && !any_ok) {
        JobStatus::Failed
    } else if needs_password && !any_ok {
        JobStatus::NeedsPassword
    } else if errors > 0 || needs_password {
        JobStatus::DoneWithErrors
    } else {
        JobStatus::Done
    }
}

fn finish_job(inner: &Arc<Inner>, rt: Arc<JobRt>) {
    // Restore directory times (deepest first) after all writes, renames and removals.
    let mut dirs = std::mem::take(&mut *rt.dir_restore.lock());
    dirs.sort_by_key(|(p, _)| std::cmp::Reverse(p.components().count()));
    for (p, t) in &dirs {
        if p.is_dir() {
            let _ = meta::apply_times(p, t);
        }
    }
    let (summary, remove) = {
        let mut st = inner.state.lock();
        let Some(j) = st.job_mut(rt.id) else { return };
        if let Some(t) = j.started_at.take() {
            j.elapsed += t.elapsed();
        }
        let elapsed = j.elapsed;
        let status = if rt.canceled() {
            if j.requeue { JobStatus::Queued } else { JobStatus::Canceled }
        } else if let Some((s, note)) = j.verdict.clone() {
            j.note = note;
            s
        } else {
            let s = finished_status_for(&j.stats, j.needs_password, j.fatal.is_some());
            if let Some(f) = &j.fatal {
                j.note = f.clone();
            } else if s == JobStatus::NeedsPassword || j.needs_password {
                j.note = "an archive needs a password".into();
            }
            s
        };
        let st_ = j.stats.clone();
        if status == JobStatus::Queued {
            j.reset_runtime();
        } else {
            j.rt = None;
            j.tasks.clear();
        }
        j.status = status;
        j.finishing = false;
        let summary = job_summary(&j.name, status, &st_, elapsed);
        j.finished_at = Some(chrono::Local::now().format("%Y-%m-%d %H:%M").to_string());
        let remove = j.remove_when_done;
        if remove {
            let id = rt.id;
            st.jobs.retain(|j| j.id != id);
        }
        maybe_start(inner, &mut st);
        (summary, remove)
    };
    if !remove {
        let level = if rt.canceled() { LogLevel::Warn } else { LogLevel::Info };
        inner.log(level, Some(rt.id), summary);
    }
    inner.emit(Event::JobChanged(rt.id));
    if inner.opts.persist_queue {
        super::persist::save_queue(inner);
    }
    check_idle(inner);
}

/// Cancel a running job: kill its encoders, drop queued tasks, let the producer stop.
pub(crate) fn cancel_running(inner: &Arc<Inner>, id: u64) {
    let (rt, tasks) = {
        let mut st = inner.state.lock();
        let Some(j) = st.job_mut(id) else { return };
        let Some(rt) = j.rt.clone() else { return };
        rt.cancel.store(true, Ordering::Relaxed);
        let tasks: Vec<Task> = j.tasks.drain(..).collect();
        // Count drained tasks as in flight until they are cleaned up.
        j.in_flight += tasks.len();
        (rt, tasks)
    };
    inner.proc.kill_job(id);
    inner.cv.notify_all();
    let inner = inner.clone();
    std::thread::spawn(move || {
        for t in tasks {
            inner.mem.release(t.mem);
            if let Some(u) = &t.unit {
                unit_release(&inner, &rt, u);
            }
            finish_task(&inner, rt.id, None);
        }
        // The job may already be complete (nothing in flight, producer done).
        let done = {
            let mut st = inner.state.lock();
            st.job_mut(rt.id).and_then(take_if_complete)
        };
        if let Some(rt) = done {
            finish_job(&inner, rt);
        }
    });
}

// ---------------------------------------------------------------- probes

/// Probe samples that failed, or whose metadata the output can't carry, only show in the
/// probe window otherwise. (Metadata warnings repeat per compared setting: log them once.)
pub(crate) fn log_failed_samples(inner: &Inner, id: u64, results: &[probe::ProbeResult]) {
    let mut warned = std::collections::HashSet::new();
    for r in results {
        let with = if results.len() > 1 { format!(" ({})", r.label) } else { String::new() };
        for s in &r.samples {
            if s.failed {
                inner.log(LogLevel::Warn, Some(id), format!("probe sample {}{with}: {}", s.name, s.note));
            } else if !s.warn.is_empty() && warned.insert(s.name.clone()) {
                inner.log(LogLevel::Warn, Some(id), format!("probe sample {}: {}", s.name, s.warn));
            }
        }
    }
}

pub(crate) fn spawn_probe(inner: &Arc<Inner>, id: u64, variants: Vec<(String, Profiles)>, samples: usize) {
    let (path, kind, disk, settings, passwords) = {
        let mut st = inner.state.lock();
        let Some(j) = st.job_mut(id) else { return };
        if j.probing {
            return;
        }
        j.probing = true;
        let mut settings = job_settings(inner, j);
        if samples > 0 {
            let s = Arc::make_mut(&mut settings);
            s.gate.samples = samples;
            s.gate.max_samples = s.gate.max_samples.max(samples);
        }
        let pw = password_ctx(inner, j, &settings);
        (j.path.clone(), j.kind, j.disk.clone(), settings, pw)
    };
    inner.emit(Event::JobChanged(id));
    let inner = inner.clone();
    std::thread::spawn(move || {
        let tools = inner.tools.read().clone();
        let cancel = AtomicBool::new(false);
        let workers = settings.perf.effective_workers();
        let ctx = ProbeCtx { settings: &settings, tools: &tools, proc: &inner.proc, passwords, job: id | (1 << 62), cancel: &cancel, workers, disk: Some((&inner.disks, &*disk)), cache: Some(&inner.probe_cache) };
        let res = if variants.is_empty() {
            probe::run(&ctx, &path, kind, None).map(|r| vec![r])
        } else {
            probe::compare(&ctx, &path, kind, &variants)
        };
        if let Ok(rs) = &res {
            log_failed_samples(&inner, id, rs);
            let mut rates = inner.rates.lock();
            for s in rs.iter().take(1).flat_map(|r| r.samples.iter()).filter(|s| s.converted && !s.cached) {
                rates.add(s.group, s.in_bytes, s.secs);
            }
        }
        {
            let mut st = inner.state.lock();
            if let Some(j) = st.job_mut(id) {
                j.probing = false;
                if let Ok(rs) = &res {
                    j.probe = Some(Arc::new(rs.clone()));
                }
            }
        }
        inner.emit(Event::Probe { job: id, results: res });
        inner.emit(Event::JobChanged(id));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(producer_done: bool, queued: usize, disk: &[String]) -> Active<'_> {
        Active { producer_done, queued, probing: false, disk }
    }

    #[test]
    fn jobs_start_one_after_another() {
        let (d0, d1) = (vec!["disk:0".to_string()], vec!["disk:1".to_string()]);
        let both = d0.iter().chain(&d1).cloned().collect::<Vec<_>>();
        // Queued: job 5 on disk 0, then job 6 on disk 1.
        let q = vec![Queued { idx: 5, disk: &d0, ahead: false }, Queued { idx: 6, disk: &d1, ahead: false }];
        // Nothing running: start the best.
        assert_eq!(next_job(&[], &q, 24, false), Some((5, false)));
        assert_eq!(next_job(&[], &[], 24, false), None);
        // A job that is still being read counts as able to fill the workers.
        assert_eq!(next_job(&[a(false, 0, &d0)], &q, 24, false), None);
        assert_eq!(next_job(&[a(false, 3, &d0)], &q, 24, false), None);
        // All its input is read and less than the workers remain: the next job may start.
        assert_eq!(next_job(&[a(true, 5, &d0)], &q, 24, false), Some((5, false)));
        assert_eq!(next_job(&[a(true, 30, &d0)], &q, 24, false), None);
        assert_eq!(next_job(&[a(true, 12, &d0), a(true, 12, &d1)], &q, 24, false), None);
        // Workers wait for a slow reader of disk 0: a job on another disk may start alongside,
        // never a second reader of disk 0.
        assert_eq!(next_job(&[a(false, 0, &d0)], &q, 24, true), Some((6, true)));
        assert_eq!(next_job(&[a(false, 0, &d0)], &q[..1], 24, true), None);
        assert_eq!(next_job(&[a(false, 0, &both)], &q, 24, true), None);
        assert_eq!(next_job(&[a(true, 0, &d0), a(false, 0, &d1)], &q, 24, true), Some((5, true)));
        // Not during a gate probe.
        let probing = Active { producer_done: false, queued: 0, probing: true, disk: &d0 };
        assert_eq!(next_job(&[probing], &q, 24, true), None);
    }

    #[test]
    fn loose_images_are_read_ahead_across_jobs() {
        let d0 = vec!["disk:0".to_string()];
        // Next: loose images that fit in the free memory.
        let q = vec![Queued { idx: 5, disk: &d0, ahead: true }];
        // Every active job is read: the next one is read ahead even with plenty waiting...
        assert_eq!(next_job(&[a(true, 100, &d0)], &q, 24, false), Some((5, false)));
        assert_eq!(next_job(&[a(true, 100, &d0), a(true, 1, &d0)], &q, 24, false), Some((5, false)));
        // ...but never while one is still being read (one reader per disk, jobs in order).
        assert_eq!(next_job(&[a(false, 0, &d0)], &q, 24, false), None);
        assert_eq!(next_job(&[a(true, 100, &d0), a(false, 0, &d0)], &q, 24, false), None);
    }

    #[test]
    fn spare_threads_go_to_the_last_files() {
        // Plenty of work, or more coming: the configured threads.
        assert_eq!(task_threads(2, 24, 0, 100, false, 24), 2);
        assert_eq!(task_threads(2, 24, 0, 3, true, 24), 2);
        // 5 files on 24 workers × 2 = 48 threads: about 9 each, all started at once.
        assert_eq!(task_threads(2, 24, 0, 4, false, 24), 9);
        assert_eq!(task_threads(2, 24, 9, 3, false, 24), 9);
        assert_eq!(task_threads(2, 24, 36, 0, false, 24), 12);
        // One file alone: one thread per CPU.
        assert_eq!(task_threads(2, 24, 0, 0, false, 24), 24);
        // The end of a long job: the CPU is still busy with the other encodes.
        assert_eq!(task_threads(2, 24, 46, 0, false, 24), 2);
        // cjxl's own choice (-1 / 0) is left alone.
        assert_eq!(task_threads(-1, 24, 0, 0, false, 24), -1);
    }
}
