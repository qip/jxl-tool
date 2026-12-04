//! Probe: encode a random sample of a job in memory and project ratio, size and time. The
//! sample is pseudo-random but fixed: see `sample_rank`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::config::{GateSettings, Profiles, Settings};
use crate::convert::{self, Outcome};
use crate::estimate::{RateModel, wall_time};
use crate::formats::{ArchiveKind, Group, ImageKind};
use crate::passwords::PasswordCtx;
use crate::process::ProcRegistry;
use crate::scan::{self, CandSrc, Candidate, JobKind, ScanCtx, Totals};
use crate::source::{self, ArchiveInput, Flow};
use crate::tools::Tools;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sample {
    pub name: String,
    pub kind: Option<ImageKind>,
    pub group: Group,
    pub in_bytes: u64,
    /// Encoded size; for kept/failed samples this equals `in_bytes` (no saving).
    pub out_bytes: u64,
    pub secs: f64,
    pub converted: bool,
    /// Could not be read or encoded: says nothing about compressibility, so it is left out of
    /// the projection.
    #[serde(default)]
    pub failed: bool,
    pub note: String,
    /// Metadata the output can't carry (also part of `note`).
    #[serde(default)]
    pub warn: String,
    /// Taken from an earlier probe (same file, same settings) instead of encoded again.
    #[serde(default)]
    pub cached: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GroupStat {
    pub group: Group,
    pub samples: usize,
    pub sample_in: u64,
    pub sample_out: u64,
    pub ratio: f64,
    pub total_files: u64,
    pub total_bytes: u64,
    pub projected_out: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProbeResult {
    pub label: String,
    pub samples: Vec<Sample>,
    pub groups: Vec<GroupStat>,
    pub totals: Totals,
    pub image_bytes: u64,
    pub projected_out: u64,
    pub saving_pct: f64,
    pub saving_err_pct: f64,
    pub projected_secs: f64,
    pub workers: usize,
    pub candidates: usize,
}

impl ProbeResult {
    /// Gate verdict: Some(true) pass, Some(false) fail.
    pub fn passes(&self, gate: &GateSettings) -> bool {
        self.saving_pct >= gate.min_saving_pct
    }
    pub fn group(&self, g: Group) -> Option<&GroupStat> {
        self.groups.iter().find(|s| s.group == g)
    }
}

pub struct ProbeCtx<'a> {
    pub settings: &'a Settings,
    pub tools: &'a Tools,
    pub proc: &'a ProcRegistry,
    pub passwords: Arc<PasswordCtx>,
    pub job: u64,
    pub cancel: &'a AtomicBool,
    pub workers: usize,
    /// Take turns with other readers of the source disk (the engine's gate); None: read freely.
    pub disk: Option<(&'a crate::disk::Disks, &'a [String])>,
    /// Results of earlier probes to reuse (and to add to).
    pub cache: Option<&'a SampleCache>,
}

impl<'a> ProbeCtx<'a> {
    /// The disk for reading (`Some(None)` without a gate; None when canceled while waiting).
    fn disk_turn(&self) -> Option<Option<crate::disk::DiskGuard>> {
        match self.disk {
            None => Some(None),
            Some((disks, key)) => disks.for_read(key, &|| self.cancel.load(Ordering::Relaxed)).map(Some),
        }
    }
}

/// Results of samples already encoded, so overlapping probes (the same files again, a larger
/// sample, other settings that share a format group's options) only encode what's new. Keyed by
/// the file as it is now and everything in the settings that can change its result.
#[derive(Default)]
pub struct SampleCache {
    map: Mutex<HashMap<(String, u64), Sample>>,
}

/// Entries kept at most (a few hundred bytes each); past that the cache starts over.
const CACHE_MAX: usize = 50_000;

impl SampleCache {
    pub fn clear(&self) {
        self.map.lock().clear();
    }
    pub fn len(&self) -> usize {
        self.map.lock().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn get(&self, k: &(String, u64)) -> Option<Sample> {
        self.map.lock().get(k).cloned()
    }
    fn put(&self, k: (String, u64), s: Sample) {
        let mut m = self.map.lock();
        if m.len() >= CACHE_MAX {
            m.clear();
        }
        m.insert(k, s);
    }
}

/// A candidate's source as it is now: path, size and modification time (for an archive entry:
/// the archive's, plus the entry). None when that can't be read.
fn file_key(c: &Candidate) -> Option<String> {
    let stamp = |p: &Path| -> Option<String> {
        let m = std::fs::metadata(p).ok()?;
        let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
        Some(format!("{}\0{}\0{t}", p.display(), m.len()))
    };
    match &c.src {
        CandSrc::File(p) => stamp(p),
        CandSrc::Entry { archive, index, .. } => Some(format!("{}\0{index}\0{}\0{}", stamp(archive)?, c.name, c.size)),
    }
}

/// What in `settings` can change a sample of group `g`: that group's options, the input formats
/// and metadata handling, the threads per encode (timing) and the encoder.
fn settings_key(settings: &Settings, tools: &Tools, g: Group) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(&(settings.profiles.get(g), &settings.formats, &settings.output, settings.perf.threads_per_process))
        .unwrap_or_default()
        .hash(&mut h);
    tools.cjxl.path.hash(&mut h);
    h.finish()
}

/// Samples of `chosen` with each of `variants`, in `chosen` order. Cached results are reused;
/// only files some variant still needs are read, each once.
fn sample_all(ctx: &ProbeCtx<'_>, variants: &[&Settings], chosen: &[Candidate]) -> Vec<Vec<Sample>> {
    let files: Vec<Option<String>> = chosen.iter().map(file_key).collect();
    let keys: Vec<Vec<Option<(String, u64)>>> = variants
        .iter()
        .map(|s| {
            let mut by_group: HashMap<Group, u64> = HashMap::new();
            chosen
                .iter()
                .zip(&files)
                .map(|(c, f)| {
                    let g = c.kind.group();
                    let sk = *by_group.entry(g).or_insert_with(|| settings_key(s, ctx.tools, g));
                    Some((f.clone()?, sk))
                })
                .collect()
        })
        .collect();
    let mut found: Vec<Vec<Option<Sample>>> = keys
        .iter()
        .map(|ks| {
            ks.iter()
                .map(|k| {
                    let mut s = ctx.cache?.get(k.as_ref()?)?;
                    s.cached = true;
                    Some(s)
                })
                .collect()
        })
        .collect();
    let need: Vec<usize> = (0..chosen.len()).filter(|&i| found.iter().any(|f| f[i].is_none())).collect();
    if !need.is_empty() {
        let wanted: Vec<Candidate> = need.iter().map(|&i| chosen[i].clone()).collect();
        let data = fetch(ctx, &wanted);
        for (v, s) in variants.iter().enumerate() {
            if ctx.cancel.load(Ordering::Relaxed) {
                break;
            }
            let todo: Vec<(usize, &Candidate, &Result<Vec<u8>, String>)> =
                need.iter().zip(&data).filter(|(i, _)| found[v][**i].is_none()).map(|(&i, d)| (i, &chosen[i], d)).collect();
            for (i, smp) in encode_samples(ctx, s, &todo) {
                // Not kept: failures (a password may come later) and files that turned out to be
                // of another group than their name said (the key holds the guessed group).
                if let (Some(cache), Some(k)) = (ctx.cache, &keys[v][i]) {
                    if !smp.failed && smp.group == chosen[i].kind.group() {
                        cache.put(k.clone(), smp.clone());
                    }
                }
                found[v][i] = Some(smp);
            }
        }
    }
    found.into_iter().map(|f| f.into_iter().flatten().collect()).collect()
}

/// Read the bytes of the chosen candidates (archives opened once each), in `chosen` order.
fn fetch(ctx: &ProbeCtx<'_>, chosen: &[Candidate]) -> Vec<Result<Vec<u8>, String>> {
    let Some(_disk) = ctx.disk_turn() else { return Vec::new() };
    let mut out: Vec<Option<Result<Vec<u8>, String>>> = vec![None; chosen.len()];
    let mut by_archive: BTreeMap<PathBuf, (ArchiveKind, HashMap<usize, usize>)> = BTreeMap::new();
    for (pos, c) in chosen.iter().enumerate() {
        match &c.src {
            CandSrc::File(p) => out[pos] = Some(crate::ioprio::read(p).map_err(|e| e.to_string())),
            CandSrc::Entry { archive, kind, index } => {
                by_archive.entry(archive.clone()).or_insert((*kind, HashMap::new())).1.insert(*index, pos);
            }
        }
    }
    let opts = source::OpenOptions {
        passwords: ctx.passwords.clone(),
        zip_encoding: &ctx.settings.output.zip_encoding,
        bsdtar: ctx.tools.bsdtar.path.as_deref(),
        rar_tmpfs: ctx.settings.output.nested_rar_tmpfs,
    };
    for (path, (kind, idx)) in by_archive {
        let mut got: HashMap<usize, Vec<u8>> = HashMap::new();
        let res = source::open(kind, ArchiveInput::Path(path.clone()), &opts).and_then(|mut r| {
            r.read(&|i| idx.contains_key(&i), &mut |e, data| {
                got.insert(e.index, data);
                if ctx.cancel.load(Ordering::Relaxed) || got.len() == idx.len() {
                    return Ok(Flow::Stop);
                }
                Ok(Flow::Continue)
            })
        });
        for (i, pos) in idx {
            out[pos] = Some(match got.remove(&i) {
                Some(d) => Ok(d),
                None => Err(match &res {
                    Err(e) => e.to_string(),
                    Ok(_) => "entry not read".into(),
                }),
            });
        }
    }
    out.into_iter().map(|r| r.unwrap_or_else(|| Err("not read".into()))).collect()
}

/// Encode `items` (index, candidate, bytes) with `settings`; returns (index, sample), sorted.
fn encode_samples(ctx: &ProbeCtx<'_>, settings: &Settings, items: &[(usize, &Candidate, &Result<Vec<u8>, String>)]) -> Vec<(usize, Sample)> {
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, Sample)>> = Mutex::new(Vec::new());
    let threads = ctx.workers.clamp(1, items.len().max(1));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let n = next.fetch_add(1, Ordering::Relaxed);
                    if n >= items.len() || ctx.cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let (i, c, data) = items[n];
                    let sample = match data {
                        Err(e) => Sample {
                            name: c.name.clone(),
                            kind: Some(c.kind),
                            group: c.kind.group(),
                            in_bytes: c.size,
                            out_bytes: c.size,
                            secs: 0.0,
                            converted: false,
                            failed: true,
                            note: format!("read failed: {e}"),
                            warn: String::new(),
                            cached: false,
                        },
                        Ok(bytes) => {
                            let label = format!("probe sample {}", c.name);
                            let p = convert::Params {
                                settings,
                                tools: ctx.tools,
                                proc: ctx.proc,
                                job: ctx.job,
                                cancel: ctx.cancel,
                                label: &label,
                                threads: settings.perf.threads_per_process,
                                verify: false,
                                min_saving_pct: None,
                            };
                            let o = convert::convert(&p, &c.name, bytes);
                            let kind = o.kind().unwrap_or(c.kind);
                            let n = bytes.len() as u64;
                            match o {
                                Outcome::Converted { jxl, secs, note, warn, .. } => Sample {
                                    name: c.name.clone(),
                                    kind: Some(kind),
                                    group: kind.group(),
                                    in_bytes: n,
                                    out_bytes: jxl.len() as u64,
                                    secs,
                                    converted: true,
                                    failed: false,
                                    note: [note, warn.clone()].into_iter().flatten().collect::<Vec<_>>().join("; "),
                                    warn: warn.unwrap_or_default(),
                                    cached: false,
                                },
                                Outcome::Keep { reason, secs, .. } => Sample {
                                    name: c.name.clone(),
                                    kind: Some(kind),
                                    group: kind.group(),
                                    in_bytes: n,
                                    out_bytes: n,
                                    secs,
                                    converted: false,
                                    failed: false,
                                    note: reason,
                                    warn: String::new(),
                                    cached: false,
                                },
                                Outcome::Failed { reason, .. } => Sample {
                                    name: c.name.clone(),
                                    kind: Some(kind),
                                    group: kind.group(),
                                    in_bytes: n,
                                    out_bytes: n,
                                    secs: 0.0,
                                    converted: false,
                                    failed: true,
                                    note: reason,
                                    warn: String::new(),
                                    cached: false,
                                },
                                Outcome::Canceled => continue,
                            }
                        }
                    };
                    results.lock().push((i, sample));
                }
            });
        }
    });
    let mut v = results.into_inner();
    v.sort_by_key(|(i, _)| *i);
    v
}

/// Output size a sample really ends up as: the original is kept when the JXL doesn't save at
/// least `min_pct` percent.
fn effective_out(s: &Sample, min_pct: f64) -> u64 {
    let limit = s.in_bytes as f64 * (1.0 - min_pct.max(0.0) / 100.0);
    if s.converted && s.out_bytes < s.in_bytes && (s.out_bytes as f64) <= limit { s.out_bytes } else { s.in_bytes }
}

fn summarize(label: &str, samples: Vec<Sample>, totals: &Totals, workers: usize, candidates: usize, min_pct: f64) -> ProbeResult {
    let mut groups = Vec::new();
    let mut model = RateModel::default();
    for s in &samples {
        if s.converted {
            model.add(s.group, s.in_bytes, s.secs);
        }
    }
    let measured: Vec<&Sample> = samples.iter().filter(|s| !s.failed).collect();
    let all_in: u64 = measured.iter().map(|s| s.in_bytes).sum();
    let all_out: u64 = measured.iter().map(|s| effective_out(s, min_pct)).sum();
    let avg_ratio = if all_in > 0 { all_out as f64 / all_in as f64 } else { 1.0 };
    let mut projected_out = 0f64;
    for g in Group::ALL {
        let (files, bytes) = totals.work.groups[g.index()];
        let gs: Vec<&Sample> = measured.iter().copied().filter(|s| s.group == g).collect();
        let sin: u64 = gs.iter().map(|s| s.in_bytes).sum();
        let sout: u64 = gs.iter().map(|s| effective_out(s, min_pct)).sum();
        let ratio = if sin > 0 { sout as f64 / sin as f64 } else { avg_ratio };
        let proj = bytes as f64 * ratio;
        projected_out += proj;
        if files > 0 || !gs.is_empty() {
            groups.push(GroupStat {
                group: g,
                samples: gs.len(),
                sample_in: sin,
                sample_out: sout,
                ratio,
                total_files: files,
                total_bytes: bytes,
                projected_out: proj as u64,
            });
        }
    }
    projected_out += totals.work.unlisted_bytes as f64 * avg_ratio;
    let image_bytes = totals.image_bytes() + totals.work.unlisted_bytes;
    let saving_pct = if image_bytes > 0 { 100.0 * (1.0 - projected_out / image_bytes as f64) } else { 0.0 };
    // Weighted standard error of the ratio, with the finite-population correction: no
    // uncertainty is left once every image of the job was measured (e.g. a one-image archive).
    let (n, pop) = (measured.len(), candidates.max(measured.len()));
    let everything = n > 0 && n == pop && totals.work.unlisted_bytes == 0;
    let err = if everything {
        0.0
    } else if all_in > 0 && n > 1 {
        let r = avg_ratio;
        let num: f64 = measured.iter().map(|s| {
            let ri = if s.in_bytes > 0 { effective_out(s, min_pct) as f64 / s.in_bytes as f64 } else { 1.0 };
            (s.in_bytes as f64).powi(2) * (ri - r).powi(2)
        }).sum();
        let fpc = if totals.work.unlisted_bytes == 0 { ((pop - n) as f64 / (pop - 1) as f64).sqrt() } else { 1.0 };
        100.0 * num.sqrt() / all_in as f64 * fpc
    } else {
        100.0
    };
    let secs = model.predict_work(&totals.work);
    ProbeResult {
        label: label.to_string(),
        samples,
        groups,
        totals: totals.clone(),
        image_bytes,
        projected_out: projected_out as u64,
        saving_pct,
        saving_err_pct: err,
        projected_secs: wall_time(secs, workers, totals.work.files()),
        workers,
        candidates,
    }
}

fn gather(ctx: &ProbeCtx<'_>, path: &Path, kind: JobKind) -> (Totals, Vec<Candidate>) {
    let sctx = ScanCtx {
        settings: ctx.settings,
        passwords: ctx.passwords.clone(),
        bsdtar: ctx.tools.bsdtar.path.as_deref(),
        cancel: ctx.cancel,
        list_archives: true,
    };
    let Some(disk) = ctx.disk_turn() else { return (Totals::default(), Vec::new()) };
    let (totals, mut cands) = scan::scan(&sctx, path, kind);
    drop(disk);
    cands.sort_by_cached_key(|c| (sample_rank(path, c), c.name.clone()));
    (totals, cands)
}

/// A candidate's place in the sampling order: a hash of its path inside the job, so every probe
/// of a job picks the same files, a larger sample count keeps the earlier picks and adds more,
/// and moving or renaming the job's folder changes nothing.
fn sample_rank(job: &Path, c: &Candidate) -> u64 {
    fn fnv(mut h: u64, b: &[u8]) -> u64 {
        for &x in b {
            h ^= x as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        h
    }
    let rel = |p: &Path| p.strip_prefix(job).unwrap_or(p).to_string_lossy().replace('\\', "/");
    let mut h = 0xcbf2_9ce4_8422_2325;
    match &c.src {
        CandSrc::File(p) => h = fnv(h, rel(p).as_bytes()),
        CandSrc::Entry { archive, .. } => {
            h = fnv(h, rel(archive).as_bytes());
            h = fnv(h, &[0]);
            h = fnv(h, c.name.as_bytes());
        }
    }
    // SplitMix64 finalizer: similar names end up far apart.
    let mut z = h.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Probe with the context's settings. With a gate threshold, sampling grows adaptively while the
/// result is too close to the threshold to call.
pub fn run(ctx: &ProbeCtx<'_>, path: &Path, kind: JobKind, threshold: Option<f64>) -> Result<ProbeResult, String> {
    let (totals, cands) = gather(ctx, path, kind);
    if cands.is_empty() {
        return Err(if totals.errors.is_empty() { "no convertible images found".into() } else { totals.errors.join("; ") });
    }
    let k = ctx.settings.gate.samples.max(1);
    let max = ctx.settings.gate.max_samples.max(k);
    let mut taken = 0usize;
    let mut samples: Vec<Sample> = Vec::new();
    let mut batch = k;
    loop {
        let end = (taken + batch).min(cands.len());
        samples.extend(sample_all(ctx, &[ctx.settings], &cands[taken..end]).pop().unwrap_or_default());
        taken = end;
        let r = summarize(CURRENT, samples.clone(), &totals, ctx.workers, cands.len(), ctx.settings.output.min_file_saving_pct);
        if ctx.cancel.load(Ordering::Relaxed) {
            return Err("canceled".into());
        }
        if samples.iter().all(|s| s.failed) {
            // Nothing measurable (e.g. encrypted entries without a password): no verdict.
            let mut notes: Vec<&str> = samples.iter().map(|s| s.note.as_str()).collect();
            notes.dedup();
            return Err(notes.first().copied().unwrap_or("no samples could be read").to_string());
        }
        let close = threshold.is_some_and(|t| (r.saving_pct - t).abs() < 2.0 * r.saving_err_pct);
        if !close || taken >= max || taken >= cands.len() {
            return Ok(r);
        }
        batch = taken.min(max - taken);
    }
}

/// Encode the same random samples with several option sets.
pub fn compare(ctx: &ProbeCtx<'_>, path: &Path, kind: JobKind, variants: &[(String, Profiles)]) -> Result<Vec<ProbeResult>, String> {
    let (totals, cands) = gather(ctx, path, kind);
    if cands.is_empty() {
        return Err("no convertible images found".into());
    }
    let k = ctx.settings.gate.samples.max(1).min(cands.len());
    let settings: Vec<Settings> = variants
        .iter()
        .map(|(_, profiles)| {
            let mut s = ctx.settings.clone();
            s.profiles = profiles.clone();
            s
        })
        .collect();
    let refs: Vec<&Settings> = settings.iter().collect();
    let all = sample_all(ctx, &refs, &cands[..k]);
    if ctx.cancel.load(Ordering::Relaxed) {
        return Err("canceled".into());
    }
    Ok(variants
        .iter()
        .zip(settings.iter().zip(all))
        .map(|((label, _), (s, samples))| summarize(label, samples, &totals, ctx.workers, cands.len(), s.output.min_file_saving_pct))
        .collect())
}

/// Label of a probe with the job's own settings (also the base name in comparisons).
pub const CURRENT: &str = "current settings";

/// Comparison variants. Each base (the current settings or a preset) runs as it is, or with a
/// `key=v1,v2,...` spec once per value applied on top of it ("lossy d1 · effort=9"). Identical
/// option sets run once, under the joined labels ("current settings = lossy d1").
pub fn compare_variants(bases: &[(String, Profiles)], spec: Option<&str>) -> Result<Vec<(String, Profiles)>, String> {
    let spec = spec.map(str::trim).filter(|s| !s.is_empty());
    let mut out: Vec<(String, Profiles)> = Vec::new();
    for (name, base) in bases {
        let vs = match spec {
            Some(spec) => variants_for(base, spec)?.into_iter().map(|(kv, p)| (format!("{name} · {kv}"), p)).collect(),
            None => vec![(name.clone(), base.clone())],
        };
        for (label, p) in vs {
            match out.iter_mut().find(|(_, q)| *q == p) {
                Some((l, _)) => {
                    l.push_str(" = ");
                    l.push_str(&label);
                }
                None => out.push((label, p)),
            }
        }
    }
    Ok(out)
}

/// Variants for a `--compare "effort=5,7,9"` style request, based on the current profiles.
pub fn variants_for(base: &Profiles, spec: &str) -> Result<Vec<(String, Profiles)>, String> {
    let (key, values) = spec.split_once('=').ok_or("expected key=v1,v2,...")?;
    let mut out = Vec::new();
    for v in values.split(',').map(str::trim).filter(|v| !v.is_empty()) {
        let (groups, def, val) = crate::cjxlopts::parse_assignment(&format!("{key}={v}"))?;
        let mut p = base.clone();
        for g in groups {
            // A distance/quality variant on the JPEG group only makes sense when re-encoding.
            if g == Group::Jpeg && matches!(def.key, "distance" | "quality") && p.jpeg.get("lossless_jpeg") != Some("0") {
                continue;
            }
            let set = p.get_mut(g);
            if def.key == "distance" {
                set.values.remove("quality");
            }
            if def.key == "quality" {
                set.values.remove("distance");
            }
            set.values.insert(def.key.to_string(), val.clone());
        }
        out.push((format!("{}={}", def.key, val), p));
    }
    if out.is_empty() {
        return Err("no values given".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_order_is_fixed_and_independent_of_the_job_location() {
        let cand = |p: &str| Candidate { name: p.rsplit('/').next().unwrap().into(), src: CandSrc::File(PathBuf::from(p)), size: 1, kind: ImageKind::Png };
        let rank = |job: &str, p: &str| sample_rank(Path::new(job), &cand(p));
        assert_eq!(rank("/a/job", "/a/job/sub/x.png"), rank("/a/job", "/a/job/sub/x.png"));
        assert_eq!(rank("/a/job", "/a/job/sub/x.png"), rank("/elsewhere/renamed", "/elsewhere/renamed/sub/x.png"));
        assert_ne!(rank("/a/job", "/a/job/sub/x.png"), rank("/a/job", "/a/job/sub/y.png"));
        let entry = |name: &str| Candidate { name: name.into(), src: CandSrc::Entry { archive: PathBuf::from("/a/p.zip"), kind: ArchiveKind::Zip, index: 0 }, size: 1, kind: ImageKind::Png };
        assert_eq!(sample_rank(Path::new("/a"), &entry("d/1.png")), sample_rank(Path::new("/a"), &entry("d/1.png")));
        // Not just name order.
        let mut names: Vec<String> = (0..50).map(|i| format!("/j/f{i:02}.png")).collect();
        names.sort_by_key(|n| rank("/j", n));
        assert!(names.windows(2).any(|w| w[0] > w[1]));
    }

    fn sample(in_bytes: u64, out_bytes: u64, converted: bool, failed: bool) -> Sample {
        Sample {
            name: "x".into(),
            kind: None,
            group: Group::Lossless,
            in_bytes,
            out_bytes,
            secs: 0.1,
            converted,
            failed,
            note: String::new(),
            warn: String::new(),
            cached: false,
        }
    }

    #[test]
    fn failed_samples_are_not_counted_as_incompressible() {
        let mut totals = Totals::default();
        totals.work.groups[Group::Lossless.index()] = (3, 3000);
        let samples = vec![sample(1000, 500, true, false), sample(1000, 500, true, false), sample(1000, 1000, false, true)];
        let r = summarize("t", samples, &totals, 1, 3, 0.0);
        assert!((r.saving_pct - 50.0).abs() < 1e-6, "saving {}", r.saving_pct);
        assert_eq!(r.groups[0].samples, 2);
    }

    #[test]
    fn kept_samples_still_count() {
        let mut totals = Totals::default();
        totals.work.groups[Group::Lossless.index()] = (2, 2000);
        // A sample whose JXL is larger is kept as the original: no saving, but it is a measurement.
        let samples = vec![sample(1000, 500, true, false), sample(1000, 1200, true, false)];
        let r = summarize("t", samples, &totals, 1, 2, 0.0);
        assert!((r.saving_pct - 25.0).abs() < 1e-6, "saving {}", r.saving_pct);
    }

    #[test]
    fn compare_sweeps_every_base_and_runs_duplicates_once() {
        let a = Profiles::lossless(7);
        let mut b = Profiles::lossless(7);
        b.lossless.values.insert("distance".into(), "1".into());
        let bases = vec![("A".to_string(), a.clone()), ("B".to_string(), b.clone())];

        // No spec: the bases themselves.
        let v = compare_variants(&bases, None).unwrap();
        assert_eq!(v.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(), ["A", "B"]);

        // The sweep applies to every base, not only the first.
        let v = compare_variants(&bases, Some("effort=5,9")).unwrap();
        let labels: Vec<&str> = v.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, ["A · effort=5", "A · effort=9", "B · effort=5", "B · effort=9"]);
        assert_eq!(v[3].1.lossless.get("distance"), Some("1"));
        assert_eq!(v[3].1.lossless.get("effort"), Some("9"));

        // Current settings equal to a preset run once.
        let v = compare_variants(&[(CURRENT.to_string(), a.clone()), ("A".to_string(), a)], None).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, "current settings = A");
    }

    #[test]
    fn spread_shrinks_with_coverage() {
        let mut totals = Totals::default();
        totals.work.groups[Group::Lossless.index()] = (1, 1000);
        // A one-image archive: the single sample is the whole job, nothing left to estimate.
        let r = summarize("t", vec![sample(1000, 800, true, false)], &totals, 1, 1, 0.0);
        assert_eq!(r.saving_err_pct, 0.0);
        // One sample out of four: unknown.
        totals.work.groups[Group::Lossless.index()] = (4, 4000);
        let r = summarize("t", vec![sample(1000, 800, true, false)], &totals, 1, 4, 0.0);
        assert_eq!(r.saving_err_pct, 100.0);
        // Two of four: corrected by sqrt((4-2)/(4-1)) against the same pair from a large job.
        let two = || vec![sample(1000, 500, true, false), sample(1000, 900, true, false)];
        let small = summarize("t", two(), &totals, 1, 4, 0.0).saving_err_pct;
        let large = summarize("t", two(), &totals, 1, 1_000_000, 0.0).saving_err_pct;
        assert!(small > 0.0 && (small / large - (2.0f64 / 3.0).sqrt()).abs() < 1e-3, "{small} vs {large}");
    }
}
