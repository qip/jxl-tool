//! Saved queue (unfinished jobs, no passwords) and measured encode rates.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{Inner, JobStatus, Priority};
use crate::config::{Profiles, config_dir};
use crate::estimate::RateModel;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedJob {
    pub path: PathBuf,
    pub priority: Priority,
    #[serde(default)]
    pub profiles: Option<(String, Profiles)>,
    #[serde(default)]
    pub bypass_gate: bool,
    #[serde(default)]
    pub paused: bool,
    /// Set for a job kept because it finished with errors (or failed): how it ended. It comes
    /// back finished, not queued.
    #[serde(default)]
    pub result: Option<SavedResult>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedResult {
    pub status: JobStatus,
    pub kind: crate::scan::JobKind,
    #[serde(default)]
    pub stats: super::JobStats,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub elapsed_secs: f64,
    /// Local time it ended, for the log.
    #[serde(default)]
    pub finished: Option<String>,
    /// Its error lines (the log's), at most [`super::KEPT_ERRORS`]; `more_errors` beyond those.
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub more_errors: usize,
}

/// Kept on restart: jobs still to do, and jobs that ended with errors (so they can be looked at
/// and retried). Done, skipped and canceled jobs are dropped, as by "Clear finished".
fn kept_on_restart(j: &super::Job) -> bool {
    j.rt.is_some() || matches!(j.status, JobStatus::Queued | JobStatus::Held | JobStatus::NeedsPassword | JobStatus::DoneWithErrors | JobStatus::Failed)
}

#[derive(Default, Serialize, Deserialize)]
struct QueueFile {
    jobs: Vec<SavedJob>,
}

fn queue_path() -> PathBuf {
    config_dir().join("queue.json")
}

fn rates_path() -> PathBuf {
    config_dir().join("rates.json")
}

fn write_json<T: Serialize>(path: &PathBuf, v: &T) {
    let Ok(text) = serde_json::to_string_pretty(v) else { return };
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = path.with_extension("json.tmp~");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

pub(crate) fn save_queue(inner: &Inner) {
    let jobs: Vec<SavedJob> = {
        let st = inner.state.lock();
        let errors = inner.job_errors.lock();
        st.jobs
            .iter()
            .filter(|j| kept_on_restart(j))
            .map(|j| SavedJob {
                path: j.path.clone(),
                priority: j.priority,
                profiles: j.profiles.clone(),
                bypass_gate: j.bypass_gate,
                paused: j.paused,
                result: (j.rt.is_none() && matches!(j.status, JobStatus::DoneWithErrors | JobStatus::Failed)).then(|| {
                    let e = errors.get(&j.id).cloned().unwrap_or_default();
                    SavedResult {
                        status: j.status,
                        kind: j.kind,
                        stats: j.stats.clone(),
                        note: j.note.clone(),
                        elapsed_secs: j.elapsed.as_secs_f64(),
                        finished: j.finished_at.clone(),
                        errors: e.lines,
                        more_errors: e.more,
                    }
                }),
            })
            .collect()
    };
    write_json(&queue_path(), &QueueFile { jobs });
}

pub(crate) fn load_queue() -> Vec<SavedJob> {
    std::fs::read_to_string(queue_path())
        .ok()
        .and_then(|t| serde_json::from_str::<QueueFile>(&t).ok())
        .map(|q| q.jobs)
        .unwrap_or_default()
}

// ---------------------------------------------------------------- failed outputs

/// Originals written into archive output folders in place of images that failed to convert.
/// When an existing output folder is checked again, these are converted again (other originals
/// there were kept on purpose, e.g. because the JXL was not smaller).
#[derive(Default, Serialize, Deserialize)]
struct FailedFile {
    paths: Vec<PathBuf>,
}

static FAILED_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

fn failed_path() -> PathBuf {
    config_dir().join("failed_outputs.json")
}

/// Comparable form of a path (case-insensitive on Windows).
pub(crate) fn path_key(p: &Path) -> PathBuf {
    let s = p.to_string_lossy().replace('\\', "/");
    PathBuf::from(if cfg!(windows) { s.to_lowercase() } else { s })
}

fn load_failed_file() -> FailedFile {
    std::fs::read_to_string(failed_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Recorded failed originals inside `folder` (as `path_key`s).
pub(crate) fn failed_under(folder: &Path) -> HashSet<PathBuf> {
    let _g = FAILED_LOCK.lock();
    let prefix = path_key(folder);
    load_failed_file().paths.iter().map(|p| path_key(p)).filter(|k| k.starts_with(&prefix)).collect()
}

/// Add and remove entries; entries whose file no longer exists are dropped.
pub(crate) fn update_failed(add: &[PathBuf], remove: &[PathBuf]) {
    if add.is_empty() && remove.is_empty() {
        return;
    }
    let _g = FAILED_LOCK.lock();
    let mut f = load_failed_file();
    let gone: HashSet<PathBuf> = remove.iter().map(|p| path_key(p)).collect();
    f.paths.retain(|p| !gone.contains(&path_key(p)) && p.exists());
    for p in add {
        if !f.paths.iter().any(|q| path_key(q) == path_key(p)) {
            f.paths.push(p.clone());
        }
    }
    write_json(&failed_path(), &f);
}

pub(crate) fn load_rates() -> RateModel {
    std::fs::read_to_string(rates_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub(crate) fn save_rates(r: &RateModel) {
    write_json(&rates_path(), r);
}
