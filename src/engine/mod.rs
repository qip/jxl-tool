//! The queue engine shared by the CLI and the GUI.
//!
//! * One **job** per added path (file, folder or archive), with a priority and a status.
//! * A **producer** thread per started job walks folders / reads archives (in memory) and turns
//!   images into **tasks**; non-image archive entries are written straight into the job's
//!   private `.jxl-partial` folder.
//! * **Workers** (N threads) always take the next task of the best job (priority, then queue
//!   order), run cjxl, verify, write the result, and apply timestamps.
//! * Everything the UI needs arrives as [`Event`]s plus [`Engine::snapshot`].

mod persist;
mod produce;
mod run;
mod write;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Condvar, Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::config::{Profiles, Settings};
use crate::estimate::{RateModel, Work, wall_time};
use crate::formats::Group;
use crate::meta::{Attrs, Times};
use crate::passwords::{self, PasswordCtx};
use crate::probe::ProbeResult;
use crate::process::ProcRegistry;
use crate::report::ItemResult;
use crate::scan::{self, JobKind, Totals};
use crate::tools::Tools;

pub use run::{archive_errors_text, finished_status_for};

/// Encode rates measured in earlier runs (for estimates outside the engine, e.g. `scan`).
pub fn load_rates() -> RateModel {
    persist::load_rates()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
pub enum Priority {
    High,
    #[default]
    Normal,
    Low,
}

impl Priority {
    pub const ALL: [Priority; 3] = [Priority::High, Priority::Normal, Priority::Low];
    pub fn label(self) -> &'static str {
        match self {
            Priority::High => "High",
            Priority::Normal => "Normal",
            Priority::Low => "Low",
        }
    }
    pub fn parse(s: &str) -> Option<Priority> {
        match s.to_ascii_lowercase().as_str() {
            "high" | "h" => Some(Priority::High),
            "normal" | "n" => Some(Priority::Normal),
            "low" | "l" => Some(Priority::Low),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobStatus {
    Queued,
    Probing,
    Running,
    /// Waiting for a gate decision (GUI).
    Held,
    NeedsPassword,
    Done,
    DoneWithErrors,
    Failed,
    /// Spelled "Cancelled" in queues saved by earlier versions.
    #[serde(alias = "Cancelled")]
    Canceled,
    Skipped,
}

impl JobStatus {
    pub fn label(self) -> &'static str {
        match self {
            JobStatus::Queued => "Queued",
            JobStatus::Probing => "Probing",
            JobStatus::Running => "Running",
            JobStatus::Held => "Held",
            JobStatus::NeedsPassword => "Needs password",
            JobStatus::Done => "Done",
            JobStatus::DoneWithErrors => "Done with errors",
            JobStatus::Failed => "Failed",
            JobStatus::Canceled => "Canceled",
            JobStatus::Skipped => "Skipped",
        }
    }
    /// Will not run again unless retried.
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            JobStatus::Done
                | JobStatus::DoneWithErrors
                | JobStatus::Failed
                | JobStatus::Canceled
                | JobStatus::Skipped
                | JobStatus::NeedsPassword
                | JobStatus::Held
        )
    }
    pub fn is_active(self) -> bool {
        matches!(self, JobStatus::Probing | JobStatus::Running)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

#[derive(Clone, Debug, Serialize)]
pub enum Event {
    Log { level: LogLevel, job: Option<u64>, msg: String },
    Item(ItemResult),
    JobChanged(u64),
    Probe { job: u64, results: Result<Vec<ProbeResult>, String> },
    /// Nothing queued or running any more.
    QueueIdle,
}

#[derive(Clone, Debug, Default)]
pub struct AddOptions {
    pub priority: Priority,
    /// Per-job encoding profiles (label, profiles), overriding the global ones.
    pub profiles: Option<(String, Profiles)>,
    pub passwords: Vec<String>,
    /// Insert at this queue index (None = end).
    pub position: Option<usize>,
    pub bypass_gate: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum MoveTo {
    Top,
    Up,
    Down,
    Bottom,
    /// Before the job at this queue index (len = end).
    Index(usize),
}

#[derive(Clone, Debug)]
pub struct EngineOptions {
    /// GUI: gate "hold" waits for a decision; CLI: it falls back to skip.
    pub interactive: bool,
    pub persist_queue: bool,
    pub restore_queue: bool,
}

impl Default for EngineOptions {
    fn default() -> Self {
        EngineOptions { interactive: false, persist_queue: false, restore_queue: false }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct JobStats {
    pub converted: u64,
    pub kept: u64,
    pub skipped: u64,
    pub failed: u64,
    pub copied: u64,
    pub in_bytes: u64,
    pub out_bytes: u64,
    pub archives_done: u64,
    pub archive_errors: u64,
}

impl JobStats {
    pub fn images(&self) -> u64 {
        self.converted + self.kept + self.skipped + self.failed
    }
}

/// UI view of one job.
#[derive(Clone, Debug)]
pub struct JobView {
    pub id: u64,
    pub path: PathBuf,
    pub name: String,
    pub kind: String,
    pub priority: Priority,
    pub status: JobStatus,
    pub paused: bool,
    pub note: String,
    pub preset: Option<String>,
    pub has_passwords: bool,
    pub files_total: Option<u64>,
    pub stats: JobStats,
    pub queued_tasks: usize,
    pub in_flight: usize,
    /// The part of `in_flight` waiting in the write queue.
    pub writing: usize,
    /// Encoded images waiting in the write queue (counted as done).
    pub encoded: usize,
    pub elapsed: f64,
    pub eta_secs: Option<f64>,
    pub finish_at: Option<SystemTime>,
    pub scanning: bool,
    pub probing: bool,
    pub totals: Option<Arc<Totals>>,
    pub probe: Option<Arc<Vec<ProbeResult>>>,
    pub size: u64,
}

impl JobView {
    /// Read ahead: its files are in memory, waiting for a free encoder.
    pub fn in_memory(&self) -> bool {
        self.status == JobStatus::Running && self.in_flight == self.writing && self.queued_tasks > 0
    }
    /// Images done: recorded, or encoded and waiting to be written.
    pub fn files_done(&self) -> u64 {
        self.stats.images() + self.encoded as u64
    }
    /// Everything is encoded; its outputs wait in the write queue.
    pub fn to_write(&self) -> bool {
        self.status == JobStatus::Running && self.writing > 0 && self.in_flight == self.writing && self.queued_tasks == 0
    }
    /// Files this job contributes to an overall "done/total" counter. Finished jobs count only
    /// what they processed (canceled or failed ones stopped early; a done job may have skipped
    /// a whole archive as one item), so the bar is full once everything has finished.
    pub fn progress_total(&self) -> u64 {
        let done = self.stats.images();
        match self.status {
            JobStatus::Done | JobStatus::Canceled | JobStatus::Failed | JobStatus::Skipped => done,
            _ => self.files_total.unwrap_or(done + self.queued_tasks as u64 + self.in_flight as u64).max(done),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub jobs: Vec<JobView>,
    pub running: bool,
    pub paused: bool,
    pub workers: usize,
    pub active_procs: usize,
    /// Compression time left for the jobs already scanned (`eta_partial`: some jobs are still
    /// being scanned and not in it yet).
    pub eta_secs: Option<f64>,
    pub eta_partial: bool,
    /// Jobs whose scan is queued or running, and the time the scanning stage still needs.
    pub scans_pending: usize,
    pub scan_eta_secs: Option<f64>,
    /// Scanning stage so far: time spent scanning, and files found per second of it.
    pub scan_secs: f64,
    pub scan_files_per_sec: f64,
    /// Compression stage so far: time with encodes running (`bytes_per_sec` is input per second
    /// of it, so scanning and waiting for a reader don't lower it).
    pub encode_secs: f64,
    pub in_done: u64,
    pub out_done: u64,
    pub files_done: u64,
    pub bytes_per_sec: f64,
    pub mem_used: u64,
}

// ---------------------------------------------------------------- internals

pub(crate) struct Task {
    pub unit: Option<Arc<Unit>>,
    /// The file's bytes, read by the producer (workers never read sources).
    pub src: Vec<u8>,
    /// Name used for sniffing/logging (`file.png` or `archive.zip :: dir/file.png`).
    pub display: String,
    pub file_name: String,
    /// Where the JXL goes.
    pub out: PathBuf,
    /// Archive tasks: where the original bytes go if they are not converted.
    pub orig_out: Option<PathBuf>,
    pub times: Times,
    pub attrs: Attrs,
    pub size: u64,
    pub group: Group,
    /// Bytes held in the memory budget.
    pub mem: u64,
    /// Loose file: the original to remove per the originals policy.
    pub original: Option<PathBuf>,
}

/// One archive being extracted into `<name>.jxl-partial`.
pub(crate) struct Unit {
    pub display: String,
    pub partial: PathBuf,
    pub parent: PathBuf,
    /// Final folder when no smart root applies.
    pub target: PathBuf,
    /// Folder reserved in `Inner::claimed` for this archive.
    pub claim: PathBuf,
    /// The archive on disk (top level) this unit comes from.
    pub archive: PathBuf,
    pub smart_root: bool,
    pub merge: bool,
    pub pending: AtomicUsize,
    pub errors: AtomicUsize,
    pub aborted: AtomicBool,
    pub abort_reason: Mutex<Option<String>>,
    /// Directory times, relative to `partial`.
    pub dirs: Mutex<Vec<(PathBuf, Times)>>,
    pub root_times: Times,
    /// Files the originals policy applies to (archive volumes); empty for nested archives.
    pub sources: Vec<PathBuf>,
    pub image_total: u64,
    pub unlisted_bytes: u64,
    pub img_in: AtomicU64,
    pub img_out: AtomicU64,
    pub img_count: AtomicUsize,
    pub checked: AtomicBool,
    /// Output paths taken (relative to `partial`).
    pub claimed: Mutex<HashSet<PathBuf>>,
    pub converted: AtomicUsize,
    /// Converted images whose metadata is lost in their output: the archive is kept.
    pub warned: AtomicUsize,
    /// Images written as the original (JXL not smaller, or unsupported variant).
    pub kept: AtomicUsize,
    pub copied: AtomicUsize,
    /// Set when the output folder already exists: only what is missing there is produced.
    pub resume: Option<Resume>,
    /// Originals written in place of images that failed (relative to `partial`).
    pub failed_rels: Mutex<Vec<PathBuf>>,
}

/// Re-check of an archive whose output folder exists.
pub(crate) struct Resume {
    /// Where entry paths (as in the archive) are in the existing folder.
    pub base: PathBuf,
    /// Originals there that earlier runs wrote for failed images (`persist::path_key`s).
    pub failed: HashSet<PathBuf>,
    /// Failed images converted again: (the original's copy, its new .jxl), both in the folder.
    pub redo: Mutex<Vec<(PathBuf, PathBuf)>>,
    /// Entries already there.
    pub present: AtomicUsize,
}

impl Unit {
    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Relaxed)
    }
}

/// Per-run data of a started job, shared by its producer and the workers.
pub(crate) struct JobRt {
    pub id: u64,
    pub path: PathBuf,
    pub kind: JobKind,
    pub disk: crate::diskid::DiskKey,
    /// Where its outputs are written.
    pub out_disk: crate::diskid::DiskKey,
    pub settings: Arc<Settings>,
    pub tools: Arc<Tools>,
    pub cancel: AtomicBool,
    pub passwords: Arc<PasswordCtx>,
    pub skip_groups: Mutex<[bool; 3]>,
    /// Abort archives whose real saving is below the gate threshold (turned off by "convert anyway").
    pub early_abort: AtomicBool,
    pub gate: bool,
    /// Directories whose times are restored when the job ends: (path, times).
    pub dir_restore: Mutex<Vec<(PathBuf, Times)>>,
    /// Originals went to the job's `jxl-recycled` folder (logged once).
    pub moved_to_recycled: AtomicBool,
}

impl JobRt {
    pub fn canceled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    pub fn skips(&self, g: Group) -> bool {
        self.skip_groups.lock()[g.index()]
    }
    /// Path for logs and reports: relative to the folder holding the job's root
    /// ("photos/a.png", "comic.cbz"), or the full path when it lies elsewhere (e.g. --out).
    pub fn short(&self, p: &Path) -> String {
        let base = self.path.parent().filter(|b| !b.as_os_str().is_empty());
        match base.and_then(|b| p.strip_prefix(b).ok()) {
            Some(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().replace('\\', "/"),
            _ => p.display().to_string(),
        }
    }
}

pub(crate) struct Job {
    pub id: u64,
    pub path: PathBuf,
    pub name: String,
    pub kind: JobKind,
    pub size: u64,
    /// Disks the source is on (one reader per disk at a time).
    pub disk: crate::diskid::DiskKey,
    pub priority: Priority,
    pub status: JobStatus,
    pub note: String,
    pub paused: bool,
    pub profiles: Option<(String, Profiles)>,
    pub passwords: Vec<String>,
    pub bypass_gate: bool,
    pub totals: Option<Arc<Totals>>,
    pub scanning: bool,
    /// When this job's scan began (it may first wait for its disk).
    pub scan_started: Option<Instant>,
    pub probe: Option<Arc<Vec<ProbeResult>>>,
    pub probing: bool,
    // runtime
    pub rt: Option<Arc<JobRt>>,
    pub tasks: VecDeque<Task>,
    /// Tasks being encoded or written, and archive entries waiting to be written.
    pub in_flight: usize,
    /// The part of `in_flight` waiting in the write queue.
    pub writing: usize,
    /// The part of `writing` that are encoded tasks (the rest: archive entries copied as-is).
    /// They count as done for progress, speed and time left.
    pub encoded: usize,
    pub producer_done: bool,
    /// At most this many more tasks will be queued before the producer is done (None: unknown).
    /// Lets the first of the last few files get spare threads before the producer has finished.
    pub promised: Option<usize>,
    pub finishing: bool,
    pub stats: JobStats,
    pub processed: Work,
    pub started_at: Option<Instant>,
    pub elapsed: Duration,
    pub needs_password: bool,
    /// Past its wait for scans: its clock (`started_at`/`elapsed`) runs while it works.
    pub reading: bool,
    pub fatal: Option<String>,
    /// Final status chosen by the producer (gate skip/hold, early abort...).
    pub verdict: Option<(JobStatus, String)>,
    /// Stop: return to Queued instead of Canceled.
    pub requeue: bool,
    pub remove_when_done: bool,
    /// Local time the last run ended (shown again for a job kept across a restart).
    pub finished_at: Option<String>,
}

impl Job {
    fn reset_runtime(&mut self) {
        self.rt = None;
        self.tasks.clear();
        self.in_flight = 0;
        self.writing = 0;
        self.encoded = 0;
        self.producer_done = false;
        self.promised = None;
        self.finishing = false;
        self.stats = JobStats::default();
        self.processed = Work::default();
        self.started_at = None;
        self.elapsed = Duration::ZERO;
        self.needs_password = false;
        self.reading = false;
        self.fatal = None;
        self.verdict = None;
        self.requeue = false;
        self.finished_at = None;
    }

    fn remaining(&self) -> Option<Work> {
        let mut w = match &self.totals {
            Some(t) => t.work,
            None => match self.kind {
                JobKind::Folder => return None,
                _ => Work { unlisted_bytes: self.size, ..Default::default() },
            },
        };
        for g in Group::ALL {
            let i = g.index();
            w.groups[i].0 = w.groups[i].0.saturating_sub(self.processed.groups[i].0);
            w.groups[i].1 = w.groups[i].1.saturating_sub(self.processed.groups[i].1);
        }
        w.unlisted_bytes = w.unlisted_bytes.saturating_sub(self.processed.unlisted_bytes);
        Some(w)
    }

    fn files_total(&self) -> Option<u64> {
        // In flight: encoding or written later; archive entries copied as-is aren't images.
        let copies = self.writing - self.encoded.min(self.writing);
        let seen = self.stats.images() + self.tasks.len() as u64 + self.in_flight.saturating_sub(copies) as u64;
        if self.producer_done && self.rt.is_some() {
            return Some(seen);
        }
        match &self.totals {
            Some(t) if t.work.unlisted_bytes == 0 => Some(t.image_files().max(seen)),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct RunStats {
    pub in_done: u64,
    pub out_done: u64,
    pub files: u64,
    /// Tasks being encoded now, and the time with at least one (throughput counts only that,
    /// not time spent scanning or waiting for a reader).
    pub encoding: usize,
    pub encode_accum: Duration,
    pub encode_since: Option<Instant>,
}

pub(crate) struct State {
    pub jobs: Vec<Job>,
    pub next_id: u64,
    pub running: bool,
    pub paused: bool,
    pub workers_target: usize,
    pub workers_alive: usize,
    pub shutdown: bool,
    pub stats: RunStats,
    pub idle_reported: bool,
    /// When a job was last started alongside a reader because workers ran out of work.
    pub last_starved_start: Option<Instant>,
    /// Finished scans per disk: (jobs, seconds, files found), for the scanning stage's estimate
    /// and speed.
    pub scan_times: HashMap<crate::diskid::DiskKey, (u32, f64, u64)>,
    /// cjxl threads handed out to tasks now running (see `run::task_threads`).
    pub threads_in_use: usize,
}

impl State {
    pub fn job_mut(&mut self, id: u64) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.id == id)
    }
    pub fn job(&self, id: u64) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }
}

/// Read-ahead memory: files read ahead of the encoders (loose files and archive entries), filled
/// in batches. Readers fill it until the next file doesn't fit; then they leave the disks alone
/// until the files waiting in it (read, not being encoded yet) are down to the refill mark, or a
/// worker runs out of work, and read the next batch. So a disk reads in bursts with quiet time
/// between them, not one file each time an encode finishes.
pub(crate) struct MemBudget {
    s: Mutex<MemState>,
    cv: Condvar,
    limit: AtomicU64,
    /// Refill mark, percent of the limit.
    refill_pct: AtomicU64,
}

struct MemState {
    /// Bytes held: waiting for an encoder, being encoded, or encoded and waiting to be written.
    used: u64,
    /// The part of `used` being encoded.
    encoding: u64,
    /// The part of `used` waiting in the write queue.
    writing: u64,
    /// A batch is being read: readers get memory while it fits.
    filling: bool,
}

impl MemBudget {
    fn new(limit: u64, refill_pct: u8) -> Self {
        MemBudget {
            s: Mutex::new(MemState { used: 0, encoding: 0, writing: 0, filling: true }),
            cv: Condvar::new(),
            limit: AtomicU64::new(limit),
            refill_pct: AtomicU64::new(refill_pct.min(100) as u64),
        }
    }
    pub fn set_limits(&self, limit: u64, refill_pct: u8) {
        self.limit.store(limit, Ordering::Relaxed);
        self.refill_pct.store(refill_pct.min(100) as u64, Ordering::Relaxed);
        self.cv.notify_all();
    }
    /// May `n` more bytes be read now? A batch starts when the bytes waiting are down to the
    /// refill mark and ends when `n` doesn't fit (the memory is full). Something bigger than the
    /// whole limit is let through when nothing else is held.
    fn admit(&self, s: &mut MemState, n: u64) -> bool {
        let limit = self.limit.load(Ordering::Relaxed);
        let mark = limit / 100 * self.refill_pct.load(Ordering::Relaxed);
        if s.used == 0 {
            s.filling = true;
            return true;
        }
        if !s.filling && s.used.saturating_sub(s.encoding + s.writing) <= mark {
            s.filling = true;
        }
        if s.filling && s.used + n <= limit {
            return true;
        }
        s.filling = false;
        false
    }
    /// Wait until `n` bytes may be read (see [`Self::admit`]) and take them.
    /// Returns false if `stop()` became true while waiting.
    pub fn acquire(&self, n: u64, stop: &dyn Fn() -> bool) -> bool {
        let mut s = self.s.lock();
        loop {
            if self.admit(&mut s, n) {
                s.used += n;
                return true;
            }
            if stop() {
                return false;
            }
            self.cv.wait_for(&mut s, Duration::from_millis(200));
        }
    }
    /// `acquire` without waiting.
    pub fn try_acquire(&self, n: u64) -> bool {
        let mut s = self.s.lock();
        let ok = self.admit(&mut s, n);
        if ok {
            s.used += n;
        }
        ok
    }
    /// Could `n` bytes be read now (without taking them)? A "no" ends the batch, as for a reader.
    pub fn room_for(&self, n: u64) -> bool {
        self.admit(&mut self.s.lock(), n)
    }
    /// `n` bytes waiting in memory went to an encoder.
    pub fn started(&self, n: u64) {
        self.s.lock().encoding += n;
        self.cv.notify_all();
    }
    /// A worker has nothing to do: read the next batch now, whatever is still waiting (e.g. the
    /// files of a paused job).
    pub fn refill(&self) {
        let mut s = self.s.lock();
        if !s.filling {
            s.filling = true;
            self.cv.notify_all();
        }
    }
    /// Free bytes that never went to an encoder (dropped, or written as they were).
    pub fn release(&self, n: u64) {
        if n == 0 {
            return;
        }
        let mut s = self.s.lock();
        s.used = s.used.saturating_sub(n);
        s.encoding = s.encoding.min(s.used);
        s.writing = s.writing.min(s.used - s.encoding);
        self.cv.notify_all();
    }
    /// An encoded output to write: held until written ([`Self::release_written`]). Not refused:
    /// it takes the place of its input, freed just before.
    pub fn hold_output(&self, n: u64) {
        let mut s = self.s.lock();
        s.used += n;
        s.writing += n;
    }
    /// Bytes taken with `acquire` go to the write queue as they are (an archive entry copied).
    pub fn to_writing(&self, n: u64) {
        let mut s = self.s.lock();
        s.writing = (s.writing + n).min(s.used);
        self.cv.notify_all();
    }
    /// Free bytes after writing them.
    pub fn release_written(&self, n: u64) {
        if n == 0 {
            return;
        }
        let mut s = self.s.lock();
        s.used = s.used.saturating_sub(n);
        s.writing = s.writing.saturating_sub(n);
        self.cv.notify_all();
    }
    /// A batch is being read.
    pub fn is_filling(&self) -> bool {
        self.s.lock().filling
    }
    pub fn limit(&self) -> u64 {
        self.limit.load(Ordering::Relaxed)
    }
    /// Free bytes that went to an encoder ([`Self::started`]).
    pub fn release_encoded(&self, n: u64) {
        if n == 0 {
            return;
        }
        let mut s = self.s.lock();
        s.used = s.used.saturating_sub(n);
        s.encoding = s.encoding.saturating_sub(n);
        self.cv.notify_all();
    }
    pub fn used(&self) -> u64 {
        self.s.lock().used
    }
}

type Notifier = Arc<dyn Fn() + Send + Sync>;

pub(crate) struct Inner {
    pub state: Mutex<State>,
    pub cv: Condvar,
    pub idle_cv: Condvar,
    pub events: Sender<Event>,
    pub notify: RwLock<Option<Notifier>>,
    pub proc: ProcRegistry,
    pub tools: RwLock<Arc<Tools>>,
    pub settings: RwLock<Arc<Settings>>,
    pub rates: Mutex<RateModel>,
    /// Probe samples already encoded (this session).
    pub probe_cache: crate::probe::SampleCache,
    pub saved_passwords: RwLock<Vec<String>>,
    pub mem: MemBudget,
    /// The write queue: one writer, outputs written in batches.
    pub writes: write::Writes,
    /// One reader per source disk at a time; scans first.
    pub disks: crate::disk::Disks,
    /// Archive output folders claimed in this session: folder -> archive that produces it.
    pub claimed: Mutex<HashMap<PathBuf, PathBuf>>,
    pub results: Mutex<Vec<ItemResult>>,
    pub opts: EngineOptions,
    /// A scanner thread per source disk.
    pub scanners: Mutex<HashMap<crate::diskid::DiskKey, Sender<(u64, crate::disk::Hold)>>>,
    pub shutdown: AtomicBool,
    /// Error lines logged for each job's last run, so a job that finished with errors keeps
    /// them across a restart (saved queue).
    pub job_errors: Mutex<HashMap<u64, JobErrors>>,
    /// Speeds and ETAs as of the last event that can change them (see [`Estimates`]).
    est: Mutex<Option<Estimates>>,
    /// Set by such an event: the next snapshot computes them again.
    est_stale: AtomicBool,
}

/// Speeds, ETAs and finish times, computed when something happens (a file finished, a scan
/// started or ended, a job started, ended or changed, the user changed something) and held in
/// between. Computed from the clock at every look instead, a speed sinks between two finished
/// files (the time grows, the bytes don't) and jumps when one finishes.
#[derive(Clone, Default)]
struct Estimates {
    /// Per job id: (seconds of work left, finish time).
    jobs: HashMap<u64, (Option<f64>, Option<SystemTime>)>,
    eta_secs: Option<f64>,
    eta_partial: bool,
    scan_eta_secs: Option<f64>,
    scan_secs: f64,
    scan_files_per_sec: f64,
    encode_secs: f64,
    bytes_per_sec: f64,
}

/// At most this many error lines are kept per job; the rest are only counted.
const KEPT_ERRORS: usize = 1000;

#[derive(Clone, Debug, Default)]
pub struct JobErrors {
    pub lines: Vec<String>,
    /// Lines beyond [`KEPT_ERRORS`].
    pub more: usize,
}

impl Inner {
    pub fn emit(&self, ev: Event) {
        if !matches!(ev, Event::Log { .. }) {
            self.est_stale.store(true, Ordering::Release);
        }
        let _ = self.events.send(ev);
        if let Some(n) = self.notify.read().as_ref() {
            n();
        }
    }
    pub fn log(&self, level: LogLevel, job: Option<u64>, msg: impl Into<String>) {
        let msg = msg.into();
        if let (LogLevel::Error, Some(id)) = (level, job) {
            let mut m = self.job_errors.lock();
            let e = m.entry(id).or_default();
            if e.lines.len() < KEPT_ERRORS {
                e.lines.push(msg.clone());
            } else {
                e.more += 1;
            }
        }
        self.emit(Event::Log { level, job, msg });
    }
}

/// Handle to the engine (cheap to clone).
#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

impl Engine {
    pub fn new(settings: Settings, opts: EngineOptions) -> (Engine, Receiver<Event>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        let tools = Tools::discover(&settings.tools);
        let saved = if settings.use_saved_passwords { passwords::load() } else { Vec::new() };
        let workers = settings.perf.effective_workers();
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                jobs: Vec::new(),
                next_id: 1,
                running: false,
                paused: false,
                workers_target: workers,
                workers_alive: 0,
                shutdown: false,
                stats: RunStats::default(),
                idle_reported: true,
                last_starved_start: None,
                scan_times: HashMap::new(),
                threads_in_use: 0,
            }),
            cv: Condvar::new(),
            idle_cv: Condvar::new(),
            events: tx,
            notify: RwLock::new(None),
            proc: ProcRegistry::new(settings.perf.priority),
            tools: RwLock::new(Arc::new(tools)),
            mem: MemBudget::new(settings.perf.memory_budget_mb.max(16) * 1_048_576, settings.perf.refill_pct),
            writes: Default::default(),
            disks: crate::disk::Disks::new(),
            settings: RwLock::new(Arc::new(settings)),
            rates: Mutex::new(persist::load_rates()),
            probe_cache: Default::default(),
            saved_passwords: RwLock::new(saved),
            claimed: Mutex::new(HashMap::new()),
            results: Mutex::new(Vec::new()),
            opts,
            scanners: Mutex::new(HashMap::new()),
            shutdown: AtomicBool::new(false),
            job_errors: Mutex::new(HashMap::new()),
            est: Mutex::new(None),
            est_stale: AtomicBool::new(true),
        });
        {
            // Crashed cjxl/djxl runs go to the log (manual probes run under job | 1 << 62).
            let weak = Arc::downgrade(&inner);
            inner.proc.set_crash_hook(Box::new(move |job, msg| {
                if let Some(i) = weak.upgrade() {
                    i.log(LogLevel::Warn, Some(job & !(1 << 62)), msg);
                }
            }));
        }
        let engine = Engine { inner };
        if engine.inner.opts.restore_queue {
            for sj in persist::load_queue() {
                if let Some(r) = sj.result {
                    engine.restore_finished(sj.path, sj.priority, sj.profiles, r);
                    continue;
                }
                let o = AddOptions {
                    priority: sj.priority,
                    profiles: sj.profiles,
                    passwords: Vec::new(),
                    position: None,
                    bypass_gate: sj.bypass_gate,
                };
                if let Ok(id) = engine.add_path(&sj.path, o) {
                    if sj.paused {
                        engine.pause_job(id, true);
                    }
                }
            }
        }
        (engine, rx)
    }

    /// Called after every event (GUI: request a repaint).
    pub fn set_notifier(&self, f: Notifier) {
        *self.inner.notify.write() = Some(f);
    }

    pub fn settings(&self) -> Arc<Settings> {
        self.inner.settings.read().clone()
    }

    /// Replace the settings. Worker count, CPU priority and memory budget apply immediately;
    /// encoding settings apply to jobs started afterwards.
    pub fn set_settings(&self, s: Settings) {
        self.inner.est_stale.store(true, Ordering::Release);
        let old = self.settings();
        if old.tools != s.tools {
            *self.inner.tools.write() = Arc::new(Tools::discover(&s.tools));
        }
        if old.use_saved_passwords != s.use_saved_passwords && s.use_saved_passwords {
            *self.inner.saved_passwords.write() = passwords::load();
        }
        self.inner.proc.set_priority(s.perf.priority);
        self.inner.mem.set_limits(s.perf.memory_budget_mb.max(16) * 1_048_576, s.perf.refill_pct);
        let workers = s.perf.effective_workers();
        *self.inner.settings.write() = Arc::new(s);
        let mut st = self.inner.state.lock();
        st.workers_target = workers;
        run::maybe_start(&self.inner, &mut st);
        self.inner.cv.notify_all();
    }

    /// Emit a log line through the event stream.
    pub fn log(&self, level: LogLevel, msg: impl Into<String>) {
        self.inner.log(level, None, msg);
    }

    pub fn tools(&self) -> Arc<Tools> {
        self.inner.tools.read().clone()
    }

    pub fn rediscover_tools(&self) {
        let s = self.settings();
        *self.inner.tools.write() = Arc::new(Tools::discover(&s.tools));
    }

    /// Add one path as a job. Returns the job id.
    pub fn add_path(&self, path: &Path, o: AddOptions) -> Result<u64, String> {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let kind = scan::classify_path(&path)?;
        let size = if kind == JobKind::Folder { 0 } else { std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) };
        let name = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| path.display().to_string());
        let disk = crate::diskid::disk_key(&path);
        let (id, hold) = {
            let mut st = self.inner.state.lock();
            if st.jobs.iter().any(|j| j.path == path && !j.status.is_finished()) {
                return Err(format!("{} is already queued", path.display()));
            }
            let id = st.next_id;
            st.next_id += 1;
            let job = Job {
                id,
                path: path.clone(),
                name,
                kind,
                size,
                disk: disk.clone(),
                priority: o.priority,
                status: JobStatus::Queued,
                note: String::new(),
                paused: false,
                profiles: o.profiles,
                passwords: o.passwords,
                bypass_gate: o.bypass_gate,
                totals: None,
                scanning: true,
                scan_started: None,
                probe: None,
                probing: false,
                rt: None,
                tasks: VecDeque::new(),
                in_flight: 0,
                writing: 0,
                encoded: 0,
                producer_done: false,
                promised: None,
                finishing: false,
                stats: JobStats::default(),
                processed: Work::default(),
                started_at: None,
                elapsed: Duration::ZERO,
                needs_password: false,
                reading: false,
                fatal: None,
                verdict: None,
                requeue: false,
                remove_when_done: false,
                finished_at: None,
            };
            match o.position {
                Some(i) if i < st.jobs.len() => st.jobs.insert(i, job),
                _ => st.jobs.push(job),
            }
            st.idle_reported = false;
            // Taken before the job can start: its reading waits until the scan is done.
            let hold = self.inner.disks.hold(&disk);
            run::maybe_start(&self.inner, &mut st);
            (id, hold)
        };
        queue_scan(&self.inner, id, disk, hold);
        self.after_change(Some(id));
        Ok(id)
    }

    /// Add several paths; errors are logged and returned.
    pub fn add_paths(&self, paths: &[PathBuf], o: &AddOptions) -> Vec<Result<u64, String>> {
        let mut out = Vec::new();
        let _hold = self.hold_reads();
        let mut pos = o.position;
        for p in paths {
            let mut oo = o.clone();
            oo.position = pos;
            let r = self.add_path(p, oo);
            if let Err(e) = &r {
                self.inner.log(LogLevel::Warn, None, e.clone());
            } else if let Some(p) = pos.as_mut() {
                *p += 1;
            }
            out.push(r);
        }
        out
    }

    /// While the returned hold exists no job reads its sources: take it around adding a batch
    /// of paths so they are all scanned before compression starts reading.
    pub fn hold_reads(&self) -> crate::disk::Hold {
        self.inner.disks.hold_all()
    }

    pub fn start(&self) {
        let mut st = self.inner.state.lock();
        st.running = true;
        st.paused = false;
        run::sync_clocks(&mut st);
        run::maybe_start(&self.inner, &mut st);
        self.inner.cv.notify_all();
        drop(st);
        self.after_change(None);
    }

    /// Pause: running encodes finish, no new ones start.
    pub fn pause(&self) {
        let mut st = self.inner.state.lock();
        st.paused = true;
        run::sync_clocks(&mut st);
        drop(st);
        self.after_change(None);
    }

    pub fn resume(&self) {
        self.start();
    }

    /// Start because something was added (GUI auto-start). A queue the user paused stays paused.
    pub fn auto_start(&self) {
        if !self.inner.state.lock().paused {
            self.start();
        }
    }

    pub fn is_running(&self) -> bool {
        let st = self.inner.state.lock();
        st.running && !st.paused
    }

    /// Stop everything: active jobs are canceled and return to the queue (outputs already written
    /// are skipped on the next run).
    pub fn stop(&self) {
        let ids: Vec<u64> = {
            let mut st = self.inner.state.lock();
            st.running = false;
            st.jobs.iter_mut().filter(|j| j.rt.is_some()).map(|j| {
                j.requeue = true;
                j.id
            }).collect()
        };
        for id in ids {
            run::cancel_running(&self.inner, id);
        }
        self.after_change(None);
    }

    pub fn snapshot(&self) -> Snapshot {
        let st = self.inner.state.lock();
        let est = {
            let mut cache = self.inner.est.lock();
            // Taken while the state is locked: an event after this marks them stale again.
            if self.inner.est_stale.swap(false, Ordering::AcqRel) || cache.is_none() {
                *cache = Some(self.estimates(&st));
            }
            cache.clone().unwrap_or_default()
        };
        let scans_pending = st.jobs.iter().filter(|j| j.scanning && !j.status.is_finished()).count();
        let jobs = st
            .jobs
            .iter()
            .map(|j| {
                let (eta_secs, finish_at) = est.jobs.get(&j.id).copied().unwrap_or((None, None));
                JobView {
                    id: j.id,
                    path: j.path.clone(),
                    name: j.name.clone(),
                    kind: j.kind.label(),
                    priority: j.priority,
                    status: j.status,
                    paused: j.paused,
                    note: j.note.clone(),
                    preset: j.profiles.as_ref().map(|p| p.0.clone()),
                    has_passwords: !j.passwords.is_empty(),
                    files_total: j.files_total(),
                    stats: j.stats.clone(),
                    queued_tasks: j.tasks.len(),
                    in_flight: j.in_flight,
                    writing: j.writing,
                    encoded: j.encoded,
                    // A clock, not an estimate: it runs on.
                    elapsed: (j.elapsed + j.started_at.filter(|_| j.rt.is_some()).map(|t| t.elapsed()).unwrap_or_default()).as_secs_f64(),
                    eta_secs,
                    finish_at,
                    scanning: j.scanning,
                    probing: j.probing,
                    totals: j.totals.clone(),
                    probe: j.probe.clone(),
                    size: j.size,
                }
            })
            .collect();
        Snapshot {
            jobs,
            running: st.running,
            paused: st.paused,
            workers: st.workers_target,
            active_procs: self.inner.proc.running_count(),
            eta_secs: est.eta_secs,
            eta_partial: est.eta_partial,
            scans_pending,
            scan_eta_secs: est.scan_eta_secs,
            scan_secs: est.scan_secs,
            scan_files_per_sec: est.scan_files_per_sec,
            encode_secs: est.encode_secs,
            in_done: st.stats.in_done,
            out_done: st.stats.out_done,
            files_done: st.stats.files,
            bytes_per_sec: est.bytes_per_sec,
            mem_used: self.inner.mem.used(),
        }
    }

    /// Speeds and ETAs as of now (called only when an event made the held ones stale).
    fn estimates(&self, st: &State) -> Estimates {
        let rates = self.inner.rates.lock().clone();
        let workers = st.workers_target.max(1);
        let mut order: Vec<usize> = (0..st.jobs.len()).collect();
        order.sort_by_key(|&i| (st.jobs[i].priority, i));
        // Scanning stage, apart from compression.
        let to_scan: Vec<(&[String], Option<f64>)> = st
            .jobs
            .iter()
            .filter(|j| j.scanning && !j.status.is_finished())
            .map(|j| (&*j.disk, j.scan_started.map(|t| t.elapsed().as_secs_f64())))
            .collect();
        let scan_left = scan_stage_left(&to_scan, &st.scan_times);
        let scan_eta = scan_left.as_ref().filter(|_| !to_scan.is_empty()).map(|m| m.values().copied().fold(0.0, f64::max));
        let scan_left = scan_left.unwrap_or_default();
        // Compression stage: the scanned jobs in priority order. A job still being scanned has
        // no estimate yet; its finish time also waits for its disk's scans.
        let mut jobs = HashMap::new();
        let mut cum = 0.0f64;
        let mut known = true;
        let mut partial = false;
        let now = SystemTime::now();
        for &i in &order {
            let j = &st.jobs[i];
            let pending = matches!(j.status, JobStatus::Queued | JobStatus::Probing | JobStatus::Running);
            if !pending {
                continue;
            }
            if j.scanning {
                partial = true;
                continue;
            }
            match j.remaining() {
                Some(w) => {
                    let secs = rates.predict_work(&w);
                    let wall = wall_time(secs, workers, w.files().max(if w.unlisted_bytes > 0 { workers as u64 } else { 0 }));
                    cum += wall;
                    let wait = scan_left.get(&*j.disk).copied().unwrap_or(0.0);
                    jobs.insert(j.id, (Some(wall), if known { Some(now + Duration::from_secs_f64(wait + cum)) } else { None }));
                }
                None => known = false,
            }
        }
        let busy = (st.stats.encode_accum + st.stats.encode_since.map(|t| t.elapsed()).unwrap_or_default()).as_secs_f64();
        let (scan_secs, scan_items) = st.scan_times.values().fold((0.0f64, 0u64), |a, v| (a.0 + v.1, a.1 + v.2));
        Estimates {
            jobs,
            eta_secs: if known && cum > 0.0 { Some(cum) } else { None },
            eta_partial: partial,
            scan_eta_secs: scan_eta,
            scan_secs,
            scan_files_per_sec: if scan_secs > 0.05 { scan_items as f64 / scan_secs } else { 0.0 },
            encode_secs: busy,
            bytes_per_sec: if busy > 1.0 { st.stats.in_done as f64 / busy } else { 0.0 },
        }
    }

    pub fn set_priority(&self, ids: &[u64], p: Priority) {
        let mut st = self.inner.state.lock();
        for j in st.jobs.iter_mut().filter(|j| ids.contains(&j.id)) {
            j.priority = p;
        }
        run::maybe_start(&self.inner, &mut st);
        drop(st);
        self.after_change(None);
    }

    /// Reorder jobs (multi-select keeps its relative order).
    pub fn move_jobs(&self, ids: &[u64], to: MoveTo) {
        let mut st = self.inner.state.lock();
        let n = st.jobs.len();
        let sel: Vec<usize> = (0..n).filter(|&i| ids.contains(&st.jobs[i].id)).collect();
        if sel.is_empty() {
            return;
        }
        let dest = match to {
            MoveTo::Top => 0,
            MoveTo::Bottom => n,
            MoveTo::Up => sel[0].saturating_sub(1),
            MoveTo::Down => (sel[sel.len() - 1] + 2).min(n),
            MoveTo::Index(i) => i.min(n),
        };
        // Index in the list without the selected jobs.
        let dest_adj = dest - sel.iter().filter(|&&i| i < dest).count();
        let mut moved = Vec::new();
        for &i in sel.iter().rev() {
            moved.push(st.jobs.remove(i));
        }
        moved.reverse();
        let at = dest_adj.min(st.jobs.len());
        for (k, j) in moved.into_iter().enumerate() {
            st.jobs.insert(at + k, j);
        }
        drop(st);
        self.after_change(None);
    }

    pub fn cancel_job(&self, id: u64) {
        let running = {
            let mut st = self.inner.state.lock();
            let Some(j) = st.job_mut(id) else { return };
            if j.rt.is_some() {
                true
            } else {
                if !j.status.is_finished() || j.status == JobStatus::Held || j.status == JobStatus::NeedsPassword {
                    j.status = JobStatus::Canceled;
                }
                false
            }
        };
        if running {
            run::cancel_running(&self.inner, id);
        }
        self.after_change(Some(id));
    }

    pub fn remove_jobs(&self, ids: &[u64]) {
        let mut cancel = Vec::new();
        {
            let mut st = self.inner.state.lock();
            for j in st.jobs.iter_mut().filter(|j| ids.contains(&j.id) && j.rt.is_some()) {
                j.remove_when_done = true;
                cancel.push(j.id);
            }
            st.jobs.retain(|j| !(ids.contains(&j.id) && j.rt.is_none()));
        }
        for id in cancel {
            run::cancel_running(&self.inner, id);
        }
        self.after_change(None);
        run::check_idle(&self.inner);
    }

    /// Remove finished jobs from the list.
    pub fn clear_finished(&self) {
        self.inner.state.lock().jobs.retain(|j| j.rt.is_some() || !matches!(j.status, JobStatus::Done | JobStatus::Skipped | JobStatus::Canceled));
        self.after_change(None);
    }

    pub fn retry_job(&self, id: u64) {
        let mut st = self.inner.state.lock();
        let mut scan = None;
        if let Some(j) = st.job_mut(id) {
            if j.rt.is_none() && j.status != JobStatus::Queued {
                j.reset_runtime();
                j.status = JobStatus::Queued;
                j.note.clear();
                // Kept from an earlier session: scanned again first (its reading waits for it).
                if j.totals.is_none() && !j.scanning {
                    j.scanning = true;
                    scan = Some((j.disk.clone(), self.inner.disks.hold(&j.disk)));
                }
            }
        }
        st.idle_reported = false;
        run::maybe_start(&self.inner, &mut st);
        drop(st);
        if let Some((disk, hold)) = scan {
            queue_scan(&self.inner, id, disk, hold);
        }
        self.after_change(Some(id));
    }

    /// Put back a job that finished with errors in an earlier session, as it ended: its counts,
    /// note and time, and its error lines in the log again.
    fn restore_finished(&self, path: PathBuf, priority: Priority, profiles: Option<(String, Profiles)>, r: persist::SavedResult) {
        let name = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| path.display().to_string());
        let disk = crate::diskid::disk_key(&path);
        let elapsed = Duration::from_secs_f64(r.elapsed_secs.max(0.0));
        let id = {
            let mut st = self.inner.state.lock();
            let id = st.next_id;
            st.next_id += 1;
            st.jobs.push(Job {
                id,
                path: path.clone(),
                name: name.clone(),
                kind: r.kind,
                size: 0,
                disk,
                priority,
                status: r.status,
                note: r.note.clone(),
                paused: false,
                profiles,
                passwords: Vec::new(),
                bypass_gate: false,
                totals: None,
                scanning: false,
                scan_started: None,
                probe: None,
                probing: false,
                rt: None,
                tasks: VecDeque::new(),
                in_flight: 0,
                writing: 0,
                encoded: 0,
                producer_done: false,
                promised: None,
                finishing: false,
                stats: r.stats.clone(),
                processed: Work::default(),
                started_at: None,
                elapsed,
                needs_password: false,
                reading: false,
                fatal: None,
                verdict: None,
                requeue: false,
                remove_when_done: false,
                finished_at: r.finished.clone(),
            });
            id
        };
        let when = r.finished.as_deref().map(|t| format!(", finished {t}")).unwrap_or_default();
        self.inner.log(LogLevel::Info, Some(id), format!("{} (kept from the last session{when})", run::job_summary(&name, r.status, &r.stats, elapsed)));
        for line in &r.errors {
            self.inner.log(LogLevel::Error, Some(id), line.clone());
        }
        if r.more_errors > 0 {
            self.inner.log(LogLevel::Error, Some(id), format!("… and {} more error(s) not kept", r.more_errors));
            if let Some(e) = self.inner.job_errors.lock().get_mut(&id) {
                // The note above is one of the kept lines; the count stays what it was.
                e.lines.pop();
                e.more = r.more_errors;
            }
        }
        self.inner.emit(Event::JobChanged(id));
    }

    pub fn pause_job(&self, id: u64, paused: bool) {
        let mut st = self.inner.state.lock();
        if let Some(j) = st.job_mut(id) {
            j.paused = paused;
        }
        run::sync_clocks(&mut st);
        run::maybe_start(&self.inner, &mut st);
        self.inner.cv.notify_all();
        drop(st);
        self.after_change(Some(id));
    }

    /// Answer a gate verdict: convert anyway, or skip.
    pub fn gate_decision(&self, id: u64, convert: bool) {
        {
            let mut st = self.inner.state.lock();
            let Some(j) = st.job_mut(id) else { return };
            if j.rt.is_some() {
                return;
            }
            if convert {
                j.reset_runtime();
                j.bypass_gate = true;
                j.status = JobStatus::Queued;
                j.note.clear();
                st.idle_reported = false;
                run::maybe_start(&self.inner, &mut st);
            } else {
                j.status = JobStatus::Skipped;
                if j.note.is_empty() {
                    j.note = "skipped by user".into();
                }
            }
        }
        self.after_change(Some(id));
        run::check_idle(&self.inner);
    }

    /// Set a job's own passwords (tried before the saved list); optionally remember them.
    /// A job waiting for a password is retried.
    pub fn set_job_passwords(&self, id: u64, list: Vec<String>, remember: bool) {
        let mut added = false;
        if remember {
            let mut saved = self.inner.saved_passwords.write();
            for p in &list {
                if !p.is_empty() && !saved.contains(p) {
                    saved.push(p.clone());
                    added = true;
                }
            }
            if let Err(e) = passwords::save(&saved) {
                self.inner.log(LogLevel::Warn, None, format!("could not save passwords: {e}"));
            }
        }
        if added {
            self.retry_password_jobs(Some(id));
        }
        let retry = {
            let mut st = self.inner.state.lock();
            let Some(j) = st.job_mut(id) else { return };
            j.passwords = list;
            j.status == JobStatus::NeedsPassword && j.rt.is_none()
        };
        if retry {
            self.retry_job(id);
        } else {
            self.after_change(Some(id));
        }
    }

    /// The job's own encoding options (label, profiles), if it doesn't use the global ones.
    pub fn job_profiles(&self, id: u64) -> Option<(String, Profiles)> {
        self.inner.state.lock().jobs.iter().find(|j| j.id == id).and_then(|j| j.profiles.clone())
    }

    pub fn set_job_profiles(&self, ids: &[u64], profiles: Option<(String, Profiles)>) {
        let mut st = self.inner.state.lock();
        for j in st.jobs.iter_mut().filter(|j| ids.contains(&j.id)) {
            j.profiles = profiles.clone();
        }
        drop(st);
        self.after_change(None);
    }

    /// Show queued jobs that use preset `old` under its new name.
    pub fn rename_job_preset(&self, old: &str, new: &str) {
        let mut st = self.inner.state.lock();
        let mut changed = false;
        for j in st.jobs.iter_mut() {
            if let Some((n, _)) = &mut j.profiles {
                if n == old {
                    *n = new.to_string();
                    changed = true;
                }
            }
        }
        drop(st);
        if changed {
            self.after_change(None);
        }
    }

    pub fn saved_passwords(&self) -> Vec<String> {
        self.inner.saved_passwords.read().clone()
    }

    pub fn set_saved_passwords(&self, list: Vec<String>) -> anyhow::Result<()> {
        passwords::save(&list)?;
        let added = {
            let mut saved = self.inner.saved_passwords.write();
            let added = list.iter().any(|p| !saved.contains(p));
            *saved = list;
            added
        };
        if added {
            self.retry_password_jobs(None);
        }
        Ok(())
    }

    /// A new password was saved: give every job stuck on "Needs password" another try.
    fn retry_password_jobs(&self, except: Option<u64>) {
        if !self.inner.settings.read().use_saved_passwords {
            return;
        }
        let ids: Vec<u64> = {
            let st = self.inner.state.lock();
            st.jobs
                .iter()
                .filter(|j| Some(j.id) != except && j.status == JobStatus::NeedsPassword && j.rt.is_none())
                .map(|j| j.id)
                .collect()
        };
        for id in ids {
            self.retry_job(id);
        }
    }

    /// Probe a job in the background (variants empty = current settings) with `samples` images
    /// (0 = the gate's sample count); results arrive as [`Event::Probe`] and in the job view.
    pub fn probe_job(&self, id: u64, variants: Vec<(String, Profiles)>, samples: usize) {
        run::spawn_probe(&self.inner, id, variants, samples);
    }

    /// Probe samples kept for reuse.
    pub fn probe_cache_len(&self) -> usize {
        self.inner.probe_cache.len()
    }

    /// Forget probe samples, so the next probes encode (and time) everything again.
    pub fn clear_probe_cache(&self) {
        self.inner.probe_cache.clear();
    }

    pub fn results(&self) -> Vec<ItemResult> {
        self.inner.results.lock().clone()
    }

    pub fn clear_results(&self) {
        self.inner.results.lock().clear();
    }

    /// True when nothing is queued or running.
    pub fn is_idle(&self) -> bool {
        run::is_idle(&self.inner.state.lock())
    }

    /// Block until nothing is queued or running (or the timeout passes). Returns idleness.
    pub fn wait_idle(&self, timeout: Option<Duration>) -> bool {
        let start = Instant::now();
        let mut st = self.inner.state.lock();
        loop {
            if run::is_idle(&st) {
                return true;
            }
            if timeout.is_some_and(|t| start.elapsed() >= t) {
                return false;
            }
            self.inner.idle_cv.wait_for(&mut st, Duration::from_millis(250));
        }
    }

    pub fn job_ids(&self) -> Vec<u64> {
        self.inner.state.lock().jobs.iter().map(|j| j.id).collect()
    }

    /// Stop all work (active jobs return to the queue) and persist state.
    pub fn shutdown(&self) {
        self.stop();
        self.inner.shutdown.store(true, Ordering::Relaxed);
        {
            let mut st = self.inner.state.lock();
            st.shutdown = true;
            self.inner.cv.notify_all();
        }
        self.inner.proc.kill_all();
        // Encoded outputs still queued are written (those of stopped archives dropped).
        write::shutdown(&self.inner, Duration::from_secs(120));
        persist::save_rates(&self.inner.rates.lock());
        if self.inner.opts.persist_queue {
            persist::save_queue(&self.inner);
        }
    }

    fn after_change(&self, id: Option<u64>) {
        self.inner.est_stale.store(true, Ordering::Release);
        if let Some(id) = id {
            self.inner.emit(Event::JobChanged(id));
        } else if let Some(n) = self.inner.notify.read().as_ref() {
            n();
        }
        if self.inner.opts.persist_queue {
            persist::save_queue(&self.inner);
        }
    }
}

/// Queue a job's scan on its disk's scanner (started on first use): disks are scanned side by
/// side, the jobs of one disk one after another.
fn queue_scan(inner: &Arc<Inner>, id: u64, disk: crate::diskid::DiskKey, hold: crate::disk::Hold) {
    let mut m = inner.scanners.lock();
    let tx = m.entry(disk.clone()).or_insert_with(|| {
        let (tx, rx) = crossbeam_channel::unbounded();
        let i = inner.clone();
        std::thread::Builder::new().name("jxl-scan".into()).spawn(move || scanner(i, disk, rx)).expect("spawn scanner");
        tx
    });
    let _ = tx.send((id, hold));
}

/// Scanning-stage time left per disk: for each job still to scan (its disk, and how long its scan
/// has run if it started), that disk's average scan time so far (any disk's before one finished
/// there), less what the current scan has run. None while no scan has finished anywhere. Disks
/// scan side by side, so the stage takes as long as the slowest disk.
fn scan_stage_left<'a>(to_scan: &[(&'a [String], Option<f64>)], times: &HashMap<crate::diskid::DiskKey, (u32, f64, u64)>) -> Option<HashMap<&'a [String], f64>> {
    let (all_n, all_s) = times.values().fold((0u32, 0.0f64), |a, v| (a.0 + v.0, a.1 + v.1));
    let mut left: HashMap<&[String], f64> = HashMap::new();
    for &(disk, ran) in to_scan {
        let avg = match times.get(disk) {
            Some(&(n, s, _)) if n > 0 => s / n as f64,
            _ if all_n > 0 => all_s / all_n as f64,
            _ => return None,
        };
        *left.entry(disk).or_default() += (avg - ran.unwrap_or(0.0)).max(0.0);
    }
    Some(left)
}

/// Background totals for new jobs on one disk (sizes, counts per format, archive listings).
fn scanner(inner: Arc<Inner>, disk: crate::diskid::DiskKey, rx: Receiver<(u64, crate::disk::Hold)>) {
    // Each scan's hold keeps that disk's readers waiting until the scan is done (end of the
    // iteration).
    while let Ok((id, _hold)) = rx.recv() {
        if inner.shutdown.load(Ordering::Relaxed) {
            return;
        }
        let Some((path, kind, pws)) = ({
            let st = inner.state.lock();
            st.job(id).map(|j| (j.path.clone(), j.kind, j.passwords.clone()))
        }) else {
            continue;
        };
        let settings = inner.settings.read().clone();
        let tools = inner.tools.read().clone();
        let saved = if settings.use_saved_passwords { inner.saved_passwords.read().clone() } else { Vec::new() };
        let ctx = scan::ScanCtx {
            settings: &settings,
            passwords: Arc::new(PasswordCtx::new(&pws, &saved)),
            bsdtar: tools.bsdtar.path.as_deref(),
            cancel: &inner.shutdown,
            list_archives: true,
        };
        let _disk = inner.disks.for_scan(&disk);
        let t0 = Instant::now();
        if let Some(j) = inner.state.lock().job_mut(id) {
            j.scan_started = Some(t0);
        }
        inner.emit(Event::JobChanged(id));
        let (totals, _) = scan::scan(&ctx, &path, kind);
        drop(_disk);
        {
            let mut st = inner.state.lock();
            let e = st.scan_times.entry(disk.clone()).or_default();
            e.0 += 1;
            e.1 += t0.elapsed().as_secs_f64();
            e.2 += totals.image_files() + totals.other_files + totals.archives;
            if let Some(j) = st.job_mut(id) {
                j.totals = Some(Arc::new(totals));
                j.scanning = false;
            }
        }
        inner.emit(Event::JobChanged(id));
    }
}

/// `a.png` -> `a.jxl`; with `full`, `a.png.jxl`.
pub(crate) fn jxl_name(file_name: &str, full: bool) -> String {
    if full {
        return format!("{file_name}.jxl");
    }
    match file_name.rfind('.') {
        Some(i) if i > 0 => format!("{}.jxl", &file_name[..i]),
        _ => format!("{file_name}.jxl"),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(jxl_name("a.png", false), "a.jxl");
        assert_eq!(jxl_name("a.png", true), "a.png.jxl");
        assert_eq!(jxl_name(".hidden", false), ".hidden.jxl");
        assert_eq!(jxl_name("noext", false), "noext.jxl");
        assert_eq!(jxl_name("a.b.c.jpg", false), "a.b.c.jxl");
    }

    fn view(status: JobStatus, done: u64, files_total: Option<u64>, queued: usize) -> JobView {
        JobView {
            id: 1,
            path: PathBuf::from("x"),
            name: "x".into(),
            kind: "Folder".into(),
            priority: Priority::Normal,
            status,
            paused: false,
            note: String::new(),
            preset: None,
            has_passwords: false,
            files_total,
            stats: JobStats { converted: done, ..Default::default() },
            queued_tasks: queued,
            in_flight: 0,
            writing: 0,
            encoded: 0,
            elapsed: 0.0,
            eta_secs: None,
            finish_at: None,
            scanning: false,
            probing: false,
            totals: None,
            probe: None,
            size: 0,
        }
    }

    #[test]
    fn read_ahead_memory_fills_in_batches() {
        let m = MemBudget::new(100, 25);
        // A batch: read until the next file doesn't fit.
        assert!(m.try_acquire(30) && m.try_acquire(30) && m.try_acquire(30));
        assert!(!m.try_acquire(30));
        // Then nothing is read while more than the refill mark (25) waits, though 5 would fit.
        m.started(30);
        assert!(!m.try_acquire(5) && !m.room_for(5));
        m.release_encoded(30);
        assert!(!m.try_acquire(5));
        // Encoded outputs waiting to be written don't count as waiting for an encoder.
        m.started(30);
        m.release_encoded(30);
        m.hold_output(10);
        assert!(!m.try_acquire(5));
        m.started(30);
        // 0 waiting: the next batch.
        assert!(m.room_for(5) && m.try_acquire(5));
        assert!(m.try_acquire(40) && !m.try_acquire(20));
        // A worker out of work reads at once, whatever still waits (e.g. a paused job's files).
        m.started(5);
        assert!(!m.try_acquire(1));
        m.refill();
        assert!(m.try_acquire(1));
        m.release_written(10);
        assert_eq!(m.used(), 30 + 5 + 40 + 1);
    }

    #[test]
    fn progress_totals_never_below_done() {
        assert_eq!(view(JobStatus::Running, 3, Some(10), 0).progress_total(), 10);
        // Stopped early: only what was processed counts, so done/total stays consistent.
        assert_eq!(view(JobStatus::Canceled, 29, Some(60), 0).progress_total(), 29);
        assert_eq!(view(JobStatus::Skipped, 0, Some(6), 0).progress_total(), 0);
        // Unlisted archive (encrypted headers): done + queued until finished.
        assert_eq!(view(JobStatus::Running, 4, None, 2).progress_total(), 6);
        assert_eq!(view(JobStatus::Done, 6, None, 0).progress_total(), 6);
        assert_eq!(view(JobStatus::Done, 1, Some(6), 0).progress_total(), 1);
        // Held jobs still count fully (they may yet be converted).
        assert_eq!(view(JobStatus::Held, 0, Some(6), 0).progress_total(), 6);
    }

    #[test]
    fn scan_stage_is_estimated_per_disk() {
        let (d0, d1) = (vec!["disk:0".to_string()], vec!["disk:1".to_string()]);
        let mut times: HashMap<crate::diskid::DiskKey, (u32, f64, u64)> = HashMap::new();
        // Nothing scanned yet: no estimate.
        assert!(scan_stage_left(&[(&d0, None)], &times).is_none());
        times.insert(d0.clone().into(), (2, 20.0, 400));
        // Disk 0 averages 10 s a job: one running for 4 s and two waiting = 6 + 20.
        let left = scan_stage_left(&[(&d0, Some(4.0)), (&d0, None), (&d0, None)], &times).unwrap();
        assert_eq!(left[&d0[..]], 26.0);
        // Disk 1 hasn't finished a scan: it borrows the overall average; it runs in parallel.
        let left = scan_stage_left(&[(&d0, None), (&d1, None), (&d1, None)], &times).unwrap();
        assert_eq!((left[&d0[..]], left[&d1[..]]), (10.0, 20.0));
        // A scan running longer than the average doesn't go negative.
        assert_eq!(scan_stage_left(&[(&d0, Some(15.0))], &times).unwrap()[&d0[..]], 0.0);
    }

    /// Speeds and ETAs change when something happens, not with the clock: while a file is
    /// being encoded and none finishes, the average speed holds (it used to sink, then jump).
    #[test]
    fn estimates_change_only_on_events() {
        let mut s = Settings::default();
        s.use_saved_passwords = false;
        // No shutdown (it would save rates into the real config dir).
        let (e, _rx) = Engine::new(s, EngineOptions::default());
        {
            let mut st = e.inner.state.lock();
            st.stats.in_done = 10_000_000;
            st.stats.encode_accum = Duration::from_secs(2);
            st.stats.encoding = 1;
            st.stats.encode_since = Some(Instant::now());
        }
        e.inner.emit(Event::JobChanged(0));
        let a = e.snapshot();
        assert!(a.bytes_per_sec > 0.0);
        std::thread::sleep(Duration::from_millis(300));
        e.inner.log(LogLevel::Info, None, "a log line is not such an event");
        let b = e.snapshot();
        assert_eq!((b.bytes_per_sec, b.encode_secs), (a.bytes_per_sec, a.encode_secs), "held between events");
        // A file finished (or anything else that changes the picture): computed again.
        e.inner.emit(Event::JobChanged(0));
        let c = e.snapshot();
        assert!(c.encode_secs >= a.encode_secs + 0.3 && c.bytes_per_sec < a.bytes_per_sec);
    }

    #[test]
    fn auto_start_leaves_a_paused_queue_paused() {
        let (e, _rx) = Engine::new(Settings::default(), EngineOptions::default());
        assert!(!e.is_running(), "a new engine waits for Start");
        e.auto_start();
        assert!(e.is_running());
        e.pause();
        e.auto_start();
        assert!(!e.is_running(), "adding while paused must not resume");
        e.start();
        assert!(e.is_running());
        e.stop();
        e.auto_start();
        assert!(e.is_running(), "after Stop, auto-start starts again");
        e.shutdown();
    }
}
