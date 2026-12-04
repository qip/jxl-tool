//! `jxl-tool` command line: convert / probe / scan / enqueue / config / passwords / options.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use indicatif::{ProgressBar, ProgressStyle};

use jxl_tool::cjxlopts::{self, Level};
use jxl_tool::config::{
    CpuPriority, ExistingPolicy, Formats, GateAction, OriginalsPolicy, PngTextPolicy, Settings, config_path,
};
use jxl_tool::engine::{AddOptions, Engine, EngineOptions, Event, JobStatus, LogLevel, Priority};
use jxl_tool::formats::Group;
use jxl_tool::passwords::{self, PasswordCtx};
use jxl_tool::probe::{self, ProbeCtx, ProbeResult};
use jxl_tool::process::ProcRegistry;
use jxl_tool::scan::{self, ScanCtx};
use jxl_tool::tools::Tools;
use jxl_tool::util::{human_bytes, human_secs};
use jxl_tool::{ipc, report};

#[derive(Parser)]
#[command(name = "jxl-tool", version, about = "Batch JPEG XL conversion of images, folders and archives (zip/cbz, 7z/cb7, rar/cbr, tar) with cjxl")]
struct Cli {
    /// Use this config file instead of the default one.
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Convert files, folders (recursively) and archives (extracted in memory into folders).
    Convert {
        #[command(flatten)]
        enc: EncodeArgs,
        #[command(flatten)]
        run: RunArgs,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Encode a random sample in memory and project the ratio, size and time. Writes nothing.
    Probe {
        #[command(flatten)]
        enc: EncodeArgs,
        /// Number of samples.
        #[arg(long, short = 'n')]
        samples: Option<usize>,
        /// Compare option values on the same samples, e.g. "effort=5,7,9" or "lossless:distance=0,0.5,1".
        /// Applied to each of --compare-presets (default: the current settings).
        #[arg(long)]
        compare: Option<String>,
        /// Compare presets on the same samples (comma separated names; "current" = the current
        /// settings). Identical option sets run once.
        #[arg(long, value_name = "A,B,...")]
        compare_presets: Option<String>,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Dry run: count images per format, sizes and an estimate. Writes nothing.
    Scan {
        #[command(flatten)]
        enc: EncodeArgs,
        #[arg(long)]
        json: bool,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Send paths to the running GUI (starts it when none is running).
    Enqueue {
        /// Queue priority for these paths.
        #[arg(long, value_parser = ["high", "normal", "low"])]
        priority: Option<String>,
        /// Encode these paths with a named preset instead of the current settings.
        #[arg(long)]
        preset: Option<String>,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Show the config file location or contents.
    Config {
        #[arg(value_parser = ["show", "path", "init"], default_value = "show")]
        action: String,
    },
    /// Manage the saved archive password list (encrypted with DPAPI on Windows).
    Passwords {
        #[command(subcommand)]
        action: PwCmd,
    },
    /// List every cjxl option the tool knows and whether the installed cjxl supports it.
    Options {
        /// Include advanced and expert options.
        #[arg(long)]
        all: bool,
    },
    /// List presets, or rename one.
    Presets {
        #[command(subcommand)]
        cmd: Option<PresetCmd>,
    },
}

#[derive(Subcommand)]
enum PresetCmd {
    /// Rename a preset (close the GUI first: it keeps its own copy of the settings).
    Rename { old: String, new: String },
}

#[derive(Subcommand)]
enum PwCmd {
    /// Show the list (masked unless --reveal).
    List {
        #[arg(long)]
        reveal: bool,
    },
    /// Append a password.
    Add { password: String },
    /// Remove by 1-based position or exact value.
    Remove { which: String },
    /// Remove all.
    Clear,
}

#[derive(Args, Clone, Default)]
struct EncodeArgs {
    /// Effort 1..10 for every group.
    #[arg(short = 'e', long)]
    effort: Option<u8>,
    /// JPEG handling: lossless transcode (default) or lossy re-encode.
    #[arg(long, value_parser = ["transcode", "lossy"])]
    jpeg: Option<String>,
    /// Distance for lossy JPEG re-encode (implies --jpeg lossy).
    #[arg(long)]
    jpeg_distance: Option<f32>,
    /// Distance for non-JPEG images (0 = lossless).
    #[arg(long, value_name = "D")]
    lossy_distance: Option<f32>,
    /// Start from a named preset (see `jxl-tool presets`).
    #[arg(long)]
    preset: Option<String>,
    /// Any cjxl option: [group:]key=value (groups: jpeg, lossless, animated). Repeatable.
    #[arg(long = "opt", value_name = "[GROUP:]KEY=VALUE")]
    opts: Vec<String>,
    /// Extra raw cjxl arguments for every group.
    #[arg(long, allow_hyphen_values = true)]
    extra_args: Option<String>,
    /// Formats to convert (comma list: jpeg,png,gif,bmp,tiff,webp,tga,pnm,qoi or all).
    #[arg(long)]
    formats: Option<String>,
    /// PNG text chunks: carry into XMP, drop, or skip such files.
    #[arg(long, value_parser = ["xmp", "drop", "skip"])]
    png_text: Option<String>,
    /// Lossy encodes get the generic color space cjxl picks, not the source's ICC profile
    /// (by default the exact profile is kept; sRGB always stays as cjxl codes it).
    #[arg(long)]
    no_keep_icc: bool,
    /// Carry IPTC that isn't already in the Exif/XMP into the XMP (one block, base64).
    #[arg(long)]
    iptc_to_xmp: bool,
    /// Probe each folder/archive first and skip it when the projected saving is too low.
    #[arg(long)]
    probe_gate: bool,
    /// Gate threshold in percent (default 10).
    #[arg(long, value_name = "PCT")]
    min_saving: Option<f64>,
    /// Images encoded by the gate probe (default 8).
    #[arg(long, value_name = "N")]
    gate_samples: Option<usize>,
    /// When the result is too close to the threshold, sample up to N images (default 32).
    #[arg(long, value_name = "N")]
    gate_max_samples: Option<usize>,
    /// What to do below the threshold.
    #[arg(long, value_parser = ["skip", "convert"])]
    gate_action: Option<String>,
    /// Folders: apply the gate per format group.
    #[arg(long)]
    gate_per_group: bool,
    /// Archives: stop after the first part if the real saving is below the threshold.
    #[arg(long)]
    early_abort: bool,
    /// Keep the original when a file saves less than PCT percent.
    #[arg(long, value_name = "PCT")]
    min_file_saving: Option<f64>,
    /// Archive passwords to try (repeatable; tried before the saved list).
    #[arg(long = "password", value_name = "PW")]
    passwords: Vec<String>,
    /// File with one password per line.
    #[arg(long, value_name = "FILE")]
    password_file: Option<PathBuf>,
    /// Don't use the saved password list.
    #[arg(long)]
    no_saved_passwords: bool,
    /// Parallel cjxl processes (0 = one per physical CPU core).
    #[arg(short = 'j', long)]
    workers: Option<usize>,
    /// Threads per cjxl process.
    #[arg(long)]
    threads: Option<i32>,
    /// CPU priority of the cjxl processes (default below normal).
    #[arg(long, value_parser = ["idle", "below", "normal"])]
    priority: Option<String>,
    /// Read-ahead memory: image files and archive entries are read into it in batches (MB).
    #[arg(long, value_name = "MB")]
    memory: Option<u64>,
    /// Read the next batch when the files waiting in the read-ahead memory are down to PCT of it.
    #[arg(long, value_name = "PCT", value_parser = clap::value_parser!(u8).range(0..=90))]
    refill: Option<u8>,
    /// Outputs are written in one go once they reach MB (0: each as soon as it is encoded).
    #[arg(long, value_name = "MB")]
    write_batch: Option<u64>,
    /// Disk I/O priority of the tool's reads and writes.
    #[arg(long, value_parser = ["normal", "low", "very-low"])]
    io_priority: Option<String>,
    /// Zip name encoding when not UTF-8: auto, utf8, cp932, gbk, big5, euc-kr, cp437...
    #[arg(long)]
    zip_encoding: Option<String>,
    /// Don't extract archives nested in archives.
    #[arg(long)]
    no_nested: bool,
    /// Linux: process RAR archives nested in other archives through a file in /dev/shm (tmpfs);
    /// otherwise they are copied as they are.
    #[arg(long)]
    nested_rar_tmpfs: bool,
    /// Don't convert archives found inside folders.
    #[arg(long)]
    no_archives_in_folders: bool,
    /// Always name archive folders after the archive (no single-top-folder detection).
    #[arg(long)]
    no_smart_root: bool,
    /// cjxl executable (default: next to jxl-tool, then PATH).
    #[arg(long, value_name = "PATH")]
    cjxl: Option<PathBuf>,
    /// djxl executable, used for verification (default: next to jxl-tool, then PATH).
    #[arg(long, value_name = "PATH")]
    djxl: Option<PathBuf>,
    /// bsdtar executable for formats without a built-in reader (Windows: System32	ar.exe).
    #[arg(long, value_name = "PATH")]
    bsdtar: Option<PathBuf>,
}

#[derive(Args, Clone, Default)]
struct RunArgs {
    /// What happens to originals after a successful conversion.
    #[arg(long, value_parser = ["keep", "recycle", "delete"])]
    originals: Option<String>,
    /// Verify lossless results before removing originals (default on).
    #[arg(long, overrides_with = "no_verify")]
    verify: bool,
    /// Remove originals without verifying.
    #[arg(long)]
    no_verify: bool,
    /// When the output exists.
    #[arg(long, value_parser = ["skip", "overwrite", "rename"])]
    existing: Option<String>,
    /// Write outputs under DIR (mirroring the input tree) instead of next to the inputs.
    #[arg(long, value_name = "DIR")]
    out: Option<PathBuf>,
    /// Don't restore the modification time of folders that received outputs.
    #[arg(long)]
    no_restore_dir_times: bool,
    /// Queue priority for these paths.
    #[arg(long = "queue-priority", value_parser = ["high", "normal", "low"])]
    queue_priority: Option<String>,
    /// Print events as JSON lines.
    #[arg(long)]
    json: bool,
    /// Append the log to FILE.
    #[arg(long, value_name = "FILE")]
    log: Option<PathBuf>,
    /// Write a per-file report (CSV, or JSON with a .json extension).
    #[arg(long, value_name = "FILE")]
    report: Option<PathBuf>,
    /// Only print warnings, errors and the summary.
    #[arg(short, long)]
    quiet: bool,
    /// Print every file.
    #[arg(short, long)]
    verbose: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match real_main(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn load_settings(path: &Option<PathBuf>) -> Result<Settings> {
    match path {
        Some(p) => Settings::load_from(p),
        None => {
            let p = config_path();
            if p.exists() { Settings::load_from(&p) } else { Ok(Settings::default()) }
        }
    }
}

fn real_main(cli: Cli) -> Result<ExitCode> {
    let mut settings = load_settings(&cli.config)?;
    match cli.cmd {
        Cmd::Convert { enc, run, paths } => {
            let pw = apply_encode(&mut settings, &enc)?;
            apply_run(&mut settings, &run)?;
            convert(settings, pw, &run, &paths)
        }
        Cmd::Probe { enc, samples, compare, compare_presets, json, paths } => {
            let pw = apply_encode(&mut settings, &enc)?;
            if let Some(n) = samples {
                settings.gate.samples = n.max(1);
                settings.gate.max_samples = settings.gate.max_samples.max(n);
            }
            probe_cmd(settings, pw, compare, compare_presets, json, &paths)
        }
        Cmd::Scan { enc, json, paths } => {
            let pw = apply_encode(&mut settings, &enc)?;
            scan_cmd(settings, pw, json, &paths)
        }
        Cmd::Enqueue { priority, preset, paths } => enqueue(priority, preset, paths),
        Cmd::Config { action } => {
            let p = cli.config.clone().unwrap_or_else(config_path);
            match action.as_str() {
                "path" => println!("{}", p.display()),
                "init" => {
                    if p.exists() {
                        bail!("{} already exists", p.display());
                    }
                    Settings::default().save_to(&p)?;
                    println!("wrote {}", p.display());
                }
                _ => print!("{}", toml::to_string_pretty(&settings)?),
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Passwords { action } => passwords_cmd(action),
        Cmd::Options { all } => {
            let tools = Tools::discover(&settings.tools);
            println!("{:<34} {:<26} {:<9} {}", "KEY", "FLAG", "LEVEL", "DESCRIPTION");
            for d in cjxlopts::OPTIONS {
                if !all && d.level != Level::Basic {
                    continue;
                }
                let sup = if tools.caps.known && !tools.caps.supports(d) { " (not supported by installed cjxl)" } else { "" };
                println!("{:<34} {:<26} {:<9} {}{sup}", d.key, d.flag, format!("{:?}", d.level), d.help);
            }
            if !all {
                println!("\n(--all shows advanced and expert options)");
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Presets { cmd: Some(PresetCmd::Rename { old, new }) } => {
            let new = settings.rename_preset(&old, &new).map_err(|e| anyhow!(e))?;
            settings.save_to(&cli.config.clone().unwrap_or_else(config_path))?;
            println!("renamed '{old}' to '{new}'");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Presets { cmd: None } => {
            let tools = Tools::discover(&settings.tools);
            for (name, p) in &settings.presets {
                println!("{name}");
                for g in Group::ALL {
                    println!("    {:<9} {}", g.label(), cjxlopts::preview(p.get(g), &tools.caps, settings.perf.threads_per_process));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn parse_priority(s: &str) -> Priority {
    Priority::parse(s).unwrap_or_default()
}

/// Apply encoding flags; returns job passwords.
fn apply_encode(s: &mut Settings, a: &EncodeArgs) -> Result<Vec<String>> {
    if let Some(p) = &a.preset {
        if !s.apply_preset(p) {
            let names: Vec<_> = s.presets.keys().cloned().collect();
            bail!("unknown preset '{p}' (have: {})", names.join(", "));
        }
    }
    if let Some(e) = a.effort {
        if !(1..=10).contains(&e) {
            bail!("effort must be 1..10");
        }
        for g in Group::ALL {
            s.profiles.get_mut(g).values.insert("effort".into(), e.to_string());
        }
    }
    if a.jpeg.as_deref() == Some("lossy") || a.jpeg_distance.is_some() {
        let j = &mut s.profiles.jpeg.values;
        j.insert("lossless_jpeg".into(), "0".into());
        j.remove("quality");
        j.insert("distance".into(), a.jpeg_distance.unwrap_or(1.0).to_string());
    } else if a.jpeg.as_deref() == Some("transcode") {
        let j = &mut s.profiles.jpeg.values;
        j.insert("lossless_jpeg".into(), "1".into());
        j.remove("distance");
        j.remove("quality");
    }
    if let Some(d) = a.lossy_distance {
        for g in [Group::Lossless, Group::Animated] {
            let v = &mut s.profiles.get_mut(g).values;
            v.remove("quality");
            v.insert("distance".into(), d.to_string());
        }
    }
    for o in &a.opts {
        let (groups, def, val) = cjxlopts::parse_assignment(o).map_err(|e| anyhow!("--opt {o}: {e}"))?;
        for g in groups {
            let v = &mut s.profiles.get_mut(g).values;
            if def.key == "distance" {
                v.remove("quality");
            }
            if def.key == "quality" {
                v.remove("distance");
            }
            v.insert(def.key.to_string(), val.clone());
        }
    }
    if let Some(x) = &a.extra_args {
        for g in Group::ALL {
            s.profiles.get_mut(g).extra_args = x.clone();
        }
    }
    if a.preset.is_none() && (a.effort.is_some() || a.jpeg.is_some() || a.jpeg_distance.is_some() || a.lossy_distance.is_some() || !a.opts.is_empty() || a.extra_args.is_some()) {
        s.preset = None;
    }
    if let Some(f) = &a.formats {
        s.formats = Formats::from_list(f);
    }
    if let Some(p) = &a.png_text {
        s.output.png_text = match p.as_str() {
            "drop" => PngTextPolicy::Drop,
            "skip" => PngTextPolicy::Skip,
            _ => PngTextPolicy::Xmp,
        };
    }
    if a.no_keep_icc {
        s.output.keep_icc = false;
    }
    if a.iptc_to_xmp {
        s.output.iptc_to_xmp = true;
    }
    if a.probe_gate {
        s.gate.enabled = true;
    }
    if let Some(m) = a.min_saving {
        s.gate.min_saving_pct = m;
    }
    if let Some(n) = a.gate_samples {
        s.gate.samples = n.max(1);
    }
    if let Some(n) = a.gate_max_samples {
        s.gate.max_samples = n.max(1);
    }
    if let Some(g) = &a.gate_action {
        s.gate.action = if g == "convert" { GateAction::Convert } else { GateAction::Skip };
    }
    if a.gate_per_group {
        s.gate.per_group = true;
    }
    if a.early_abort {
        s.gate.early_abort = true;
    }
    if let Some(m) = a.min_file_saving {
        s.output.min_file_saving_pct = m;
    }
    if a.no_saved_passwords {
        s.use_saved_passwords = false;
    }
    if let Some(w) = a.workers {
        s.perf.workers = w;
    }
    if let Some(t) = a.threads {
        s.perf.threads_per_process = t;
    }
    if let Some(p) = &a.priority {
        s.perf.priority = match p.as_str() {
            "idle" => CpuPriority::Idle,
            "normal" => CpuPriority::Normal,
            _ => CpuPriority::Below,
        };
    }
    if let Some(m) = a.memory {
        s.perf.memory_budget_mb = m;
    }
    if let Some(r) = a.refill {
        s.perf.refill_pct = r;
    }
    if let Some(w) = a.write_batch {
        s.perf.write_batch_mb = w;
    }
    if let Some(p) = &a.io_priority {
        s.perf.io_priority = match p.as_str() {
            "low" => jxl_tool::config::IoPriority::Low,
            "very-low" => jxl_tool::config::IoPriority::VeryLow,
            _ => jxl_tool::config::IoPriority::Normal,
        };
    }
    if let Some(z) = &a.zip_encoding {
        s.output.zip_encoding = z.clone();
    }
    if a.no_nested {
        s.output.nested_archives = false;
    }
    if a.nested_rar_tmpfs {
        s.output.nested_rar_tmpfs = true;
    }
    if a.no_archives_in_folders {
        s.output.archives_in_folders = false;
    }
    if a.no_smart_root {
        s.output.smart_root = false;
    }
    if let Some(p) = &a.cjxl {
        s.tools.cjxl = Some(p.clone());
    }
    if let Some(p) = &a.djxl {
        s.tools.djxl = Some(p.clone());
    }
    if let Some(p) = &a.bsdtar {
        s.tools.bsdtar = Some(p.clone());
    }
    let mut pws = a.passwords.clone();
    if let Some(f) = &a.password_file {
        let text = std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
        pws.extend(text.lines().map(|l| l.trim_end_matches('\r').to_string()).filter(|l| !l.is_empty()));
    }
    Ok(pws)
}

fn apply_run(s: &mut Settings, r: &RunArgs) -> Result<()> {
    if let Some(o) = &r.originals {
        s.originals.policy = match o.as_str() {
            "recycle" => OriginalsPolicy::Recycle,
            "delete" => OriginalsPolicy::Delete,
            _ => OriginalsPolicy::Keep,
        };
    }
    if r.verify {
        s.originals.verify = true;
    }
    if r.no_verify {
        s.originals.verify = false;
    }
    if let Some(e) = &r.existing {
        s.output.existing = match e.as_str() {
            "overwrite" => ExistingPolicy::Overwrite,
            "rename" => ExistingPolicy::Rename,
            _ => ExistingPolicy::Skip,
        };
    }
    if let Some(o) = &r.out {
        std::fs::create_dir_all(o).with_context(|| format!("creating {}", o.display()))?;
        s.output.out_dir = Some(std::path::absolute(o)?);
    }
    if r.no_restore_dir_times {
        s.output.restore_parent_mtime = false;
    }
    Ok(())
}

/// Check options against the installed cjxl before starting.
fn preflight(tools: &Tools, s: &Settings) -> Result<()> {
    if !tools.cjxl.available() {
        bail!("cjxl not found (put it on PATH, next to jxl-tool, or pass --cjxl)");
    }
    let mut failed = false;
    for g in Group::ALL {
        let (warnings, errors) = cjxlopts::check(s.profiles.get(g), g, &tools.caps);
        for w in warnings {
            eprintln!("warning: {}: {w}", g.label());
        }
        for e in errors {
            eprintln!("error: {}: {e}", g.label());
            failed = true;
        }
    }
    if failed {
        bail!("invalid cjxl options");
    }
    if s.originals.policy != OriginalsPolicy::Keep && s.originals.verify && !tools.djxl.available() {
        bail!("verification needs djxl (or pass --no-verify)");
    }
    Ok(())
}

struct LogSink {
    file: Option<std::fs::File>,
    json: bool,
    quiet: bool,
    verbose: bool,
}

impl LogSink {
    fn line(&mut self, pb: &ProgressBar, level: LogLevel, msg: &str) {
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{} [{level:?}] {msg}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
        }
        if self.json || (self.quiet && level == LogLevel::Info) {
            return;
        }
        let prefix = match level {
            LogLevel::Info => "",
            LogLevel::Warn => "warning: ",
            LogLevel::Error => "error: ",
        };
        say(pb, format!("{prefix}{msg}"));
    }
}

/// Print above the progress bar (or plainly when stderr isn't a terminal).
fn say(pb: &ProgressBar, msg: String) {
    if pb.is_hidden() {
        eprintln!("{msg}");
    } else {
        pb.println(msg);
    }
}

fn convert(settings: Settings, pws: Vec<String>, run: &RunArgs, paths: &[PathBuf]) -> Result<ExitCode> {
    let tools = Tools::discover(&settings.tools);
    preflight(&tools, &settings)?;
    let interactive = false;
    let (engine, rx) = Engine::new(settings.clone(), EngineOptions { interactive, persist_queue: false, restore_queue: false });
    let mut sink = LogSink {
        file: match &run.log {
            Some(p) => Some(std::fs::OpenOptions::new().create(true).append(true).open(p).with_context(|| format!("opening {}", p.display()))?),
            None => None,
        },
        json: run.json,
        quiet: run.quiet,
        verbose: run.verbose,
    };
    let pb = if run.json { ProgressBar::hidden() } else { ProgressBar::new(0) };
    pb.set_style(
        ProgressStyle::with_template("{spinner} [{elapsed_precise}] {bar:30} {pos}/{len} {msg}")
            .unwrap()
            .progress_chars("=> "),
    );
    pb.enable_steady_tick(Duration::from_millis(200));
    let prio = run.queue_priority.as_deref().map(parse_priority).unwrap_or_default();
    let mut added = 0;
    let hold = engine.hold_reads();
    for p in paths {
        let o = AddOptions { priority: prio, passwords: pws.clone(), ..Default::default() };
        match engine.add_path(p, o) {
            Ok(_) => added += 1,
            Err(e) => sink.line(&pb, LogLevel::Error, &e),
        }
    }
    drop(hold);
    if added == 0 {
        pb.finish_and_clear();
        bail!("nothing to do");
    }
    let started = Instant::now();
    engine.start();
    let stdout = std::io::stdout();
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(ev) => {
                if run.json {
                    let mut out = stdout.lock();
                    let _ = serde_json::to_writer(&mut out, &ev);
                    let _ = writeln!(out);
                }
                match &ev {
                    Event::Log { level, msg, .. } => sink.line(&pb, *level, msg),
                    Event::Item(r) => {
                        if sink.verbose && !run.json {
                            let ratio = if r.in_bytes > 0 && r.out_bytes > 0 { format!(" {:.1}%", 100.0 * r.out_bytes as f64 / r.in_bytes as f64) } else { String::new() };
                            say(&pb, format!("{}: {}{ratio}{}", r.name, r.outcome.label(), if r.note.is_empty() { String::new() } else { format!(" ({})", r.note) }));
                        }
                    }
                    Event::QueueIdle => break,
                    _ => {}
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if engine.is_idle() {
                    break;
                }
            }
            Err(_) => break,
        }
        let snap = engine.snapshot();
        let total: u64 = snap.jobs.iter().map(|j| j.progress_total()).sum();
        let done: u64 = snap.jobs.iter().map(|j| j.stats.images()).sum();
        pb.set_length(total.max(done));
        pb.set_position(done);
        let saved = snap.in_done.saturating_sub(snap.out_done);
        // Scanning and compression are estimated separately (scans go first, per disk).
        let scan = match (snap.scans_pending, snap.scan_eta_secs) {
            (0, _) => String::new(),
            (n, Some(e)) => format!(" scanning {n} at {:.0} files/s (≈{})", snap.scan_files_per_sec, human_secs(e)),
            (n, None) => format!(" scanning {n}"),
        };
        let speed = if snap.bytes_per_sec > 0.0 { format!(" {}/s", human_bytes(snap.bytes_per_sec as u64)) } else { String::new() };
        let eta = match snap.eta_secs {
            Some(e) if snap.eta_partial => format!("{speed} compression ≈{} for scanned", human_secs(e)),
            Some(e) => format!("{speed} ETA {}", human_secs(e)),
            None => speed,
        };
        let active = snap.jobs.iter().find(|j| j.status.is_active()).map(|j| format!(" | {}", j.name)).unwrap_or_default();
        pb.set_message(format!("{} → {} (saved {}){scan}{eta}{active}", human_bytes(snap.in_done), human_bytes(snap.out_done), human_bytes(saved)));
    }
    pb.finish_and_clear();
    let snap = engine.snapshot();
    let mut bad = false;
    if !run.json {
        println!();
        for j in &snap.jobs {
            let s = &j.stats;
            println!(
                "{:<16} {}  [{} converted, {} kept, {} skipped, {} failed{}{}]  {} → {}{}",
                j.status.label(),
                j.name,
                s.converted,
                s.kept,
                s.skipped,
                s.failed,
                if s.archive_errors > 0 { format!(", {}", jxl_tool::engine::archive_errors_text(s.archive_errors)) } else { String::new() },
                if s.copied > 0 { format!(", {} copied", s.copied) } else { String::new() },
                human_bytes(s.in_bytes),
                human_bytes(s.out_bytes),
                if j.note.is_empty() { String::new() } else { format!("  ({})", j.note) }
            );
        }
        let saved = snap.in_done.saturating_sub(snap.out_done);
        println!(
            "\nTotal: {} files, {} → {} ({}), saved {} in {}",
            snap.files_done,
            human_bytes(snap.in_done),
            human_bytes(snap.out_done),
            jxl_tool::util::ratio_pct(snap.out_done, snap.in_done),
            human_bytes(saved),
            jxl_tool::util::human_duration(started.elapsed())
        );
        // The two stages apart: scanning (listing what to do) and compression (time encoding).
        println!(
            "Scanning: {} ({:.0} files/s) · compression: {} encoding ({}/s)",
            jxl_tool::util::human_duration(Duration::from_secs_f64(snap.scan_secs)),
            snap.scan_files_per_sec,
            jxl_tool::util::human_duration(Duration::from_secs_f64(snap.encode_secs)),
            human_bytes(snap.bytes_per_sec as u64)
        );
    }
    for j in &snap.jobs {
        if matches!(j.status, JobStatus::Failed | JobStatus::DoneWithErrors | JobStatus::NeedsPassword | JobStatus::Canceled) {
            bad = true;
        }
    }
    if let Some(r) = &run.report {
        report::write(r, &engine.results()).with_context(|| format!("writing {}", r.display()))?;
        if !run.json {
            println!("report: {}", r.display());
        }
    }
    engine.shutdown();
    Ok(if bad { ExitCode::from(1) } else { ExitCode::SUCCESS })
}

fn probe_ctx<'a>(settings: &'a Settings, tools: &'a Tools, proc: &'a ProcRegistry, pws: &[String], cancel: &'a AtomicBool, cache: &'a probe::SampleCache) -> ProbeCtx<'a> {
    let saved = if settings.use_saved_passwords { passwords::load() } else { Vec::new() };
    ProbeCtx {
        settings,
        tools,
        proc,
        passwords: Arc::new(PasswordCtx::new(pws, &saved)),
        job: 1,
        cancel,
        workers: settings.perf.effective_workers(),
        disk: None,
        cache: Some(cache),
    }
}

fn print_probe(r: &ProbeResult, samples: bool) {
    println!("  [{}]", r.label);
    if samples {
        for s in &r.samples {
            let ratio = if s.failed {
                "failed".to_string()
            } else {
                format!("{:.1}%", if s.in_bytes > 0 { 100.0 * s.out_bytes as f64 / s.in_bytes as f64 } else { 0.0 })
            };
            let speed = if s.secs > 0.0 { format!("{:.2} MB/s", s.in_bytes as f64 / 1_048_576.0 / s.secs) } else { "-".into() };
            println!(
                "    {:>9} → {:>9} {:>7} {:>7} {:>11}  {}{}{}",
                human_bytes(s.in_bytes),
                human_bytes(s.out_bytes),
                ratio,
                format!("{:.2}s", s.secs),
                speed,
                s.name,
                if s.note.is_empty() { String::new() } else { format!(" ({})", s.note) },
                if s.cached { " [same result as above]" } else { "" }
            );
        }
    } else {
        for s in r.samples.iter().filter(|s| !s.warn.is_empty()) {
            println!("    warning: {}: {}", s.name, s.warn);
        }
    }
    for g in &r.groups {
        println!(
            "    {:<9} {:>4} files {:>10} → ~{:>10}  ratio {:.1}% ({} samples)",
            g.group.label(),
            g.total_files,
            human_bytes(g.total_bytes),
            human_bytes(g.projected_out),
            100.0 * g.ratio,
            g.samples
        );
    }
    println!(
        "    projected: {} → {}  saving {:.1}% ± {:.1}%  time ~{} with {} workers",
        human_bytes(r.image_bytes),
        human_bytes(r.projected_out),
        r.saving_pct,
        r.saving_err_pct,
        human_secs(r.projected_secs),
        r.workers
    );
}

fn probe_cmd(settings: Settings, pws: Vec<String>, compare: Option<String>, compare_presets: Option<String>, json: bool, paths: &[PathBuf]) -> Result<ExitCode> {
    let tools = Tools::discover(&settings.tools);
    preflight(&tools, &settings)?;
    let proc = ProcRegistry::new(settings.perf.priority);
    let cancel = AtomicBool::new(false);
    // Compared settings that share a format group's options encode its samples once.
    let cache = probe::SampleCache::default();
    let ctx = probe_ctx(&settings, &tools, &proc, &pws, &cancel, &cache);
    let mut variants = Vec::new();
    if compare.is_some() || compare_presets.is_some() {
        let mut bases = Vec::new();
        for name in compare_presets.iter().flat_map(|l| l.split(',')).map(str::trim).filter(|n| !n.is_empty()) {
            if name == "current" || name == probe::CURRENT {
                bases.push((probe::CURRENT.to_string(), settings.profiles.clone()));
            } else {
                let p = settings.presets.get(name).ok_or_else(|| anyhow!("unknown preset '{name}'"))?;
                bases.push((name.to_string(), p.clone()));
            }
        }
        if bases.is_empty() {
            bases.push((probe::CURRENT.to_string(), settings.profiles.clone()));
        }
        variants = probe::compare_variants(&bases, compare.as_deref()).map_err(|e| anyhow!("--compare: {e}"))?;
    }
    let mut all = Vec::new();
    let mut failed = false;
    for p in paths {
        let path = std::path::absolute(p)?;
        let kind = match scan::classify_path(&path) {
            Ok(k) => k,
            Err(e) => {
                eprintln!("error: {e}");
                failed = true;
                continue;
            }
        };
        if !json {
            println!("{}", path.display());
        }
        let res = if variants.is_empty() {
            let thr = settings.gate.enabled.then_some(settings.gate.min_saving_pct);
            probe::run(&ctx, &path, kind, thr).map(|r| vec![r])
        } else {
            probe::compare(&ctx, &path, kind, &variants)
        };
        match res {
            Ok(rs) => {
                if !json {
                    for (i, r) in rs.iter().enumerate() {
                        print_probe(r, i == 0 || variants.is_empty());
                    }
                    if settings.gate.enabled && variants.is_empty() {
                        let pass = rs[0].passes(&settings.gate);
                        println!("    gate ({}%): {}", settings.gate.min_saving_pct, if pass { "pass" } else { "FAIL (would be skipped)" });
                    }
                }
                all.push(serde_json::json!({ "path": path, "results": rs }));
            }
            Err(e) => {
                eprintln!("error: {}: {e}", path.display());
                failed = true;
            }
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&all)?);
    }
    Ok(if failed { ExitCode::from(1) } else { ExitCode::SUCCESS })
}

fn scan_cmd(settings: Settings, pws: Vec<String>, json: bool, paths: &[PathBuf]) -> Result<ExitCode> {
    let tools = Tools::discover(&settings.tools);
    let saved = if settings.use_saved_passwords { passwords::load() } else { Vec::new() };
    let cancel = AtomicBool::new(false);
    let ctx = ScanCtx {
        settings: &settings,
        passwords: Arc::new(PasswordCtx::new(&pws, &saved)),
        bsdtar: tools.bsdtar.path.as_deref(),
        cancel: &cancel,
        list_archives: true,
    };
    let rates = jxl_tool::engine::load_rates();
    let workers = settings.perf.effective_workers();
    let mut out = Vec::new();
    let mut failed = false;
    for p in paths {
        let path = std::path::absolute(p)?;
        let kind = match scan::classify_path(&path) {
            Ok(k) => k,
            Err(e) => {
                eprintln!("error: {e}");
                failed = true;
                continue;
            }
        };
        let (t, _) = scan::scan(&ctx, &path, kind);
        let secs = rates.predict_work(&t.work);
        let wall = jxl_tool::estimate::wall_time(secs, workers, t.work.files().max(1));
        if !json {
            println!("{} ({})", path.display(), kind.label());
            for (k, (n, b)) in &t.by_kind {
                println!("    {k:<14} {n:>7} files {:>10}", human_bytes(*b));
            }
            if t.archives > 0 {
                println!("    archives       {:>7}", t.archives);
            }
            if t.other_files > 0 {
                println!("    other files    {:>7} files {:>10} (copied as-is from archives)", t.other_files, human_bytes(t.other_bytes));
            }
            if t.work.unlisted_bytes > 0 {
                println!("    not listed     {:>10} (compressed tar, or encrypted without a known password)", human_bytes(t.work.unlisted_bytes));
            }
            for e in &t.errors {
                println!("    warning: {e}");
            }
            println!("    estimate: ~{} with {workers} workers (rates from earlier runs or defaults; `probe` measures)", human_secs(wall));
        }
        out.push(serde_json::json!({ "path": path, "kind": kind, "totals": t, "estimate_secs": wall }));
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    }
    Ok(if failed { ExitCode::from(1) } else { ExitCode::SUCCESS })
}

fn gui_exe() -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    let name = if cfg!(windows) { "jxl-tool-gui.exe" } else { "jxl-tool-gui" };
    let p = me.with_file_name(name);
    p.exists().then_some(p)
}

fn enqueue(priority: Option<String>, preset: Option<String>, paths: Vec<PathBuf>) -> Result<ExitCode> {
    let paths: Vec<PathBuf> = paths.iter().map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone())).collect();
    let req = ipc::Request { paths: paths.clone(), priority: priority.clone(), preset: preset.clone(), start: true };
    if ipc::send(&req).is_ok() {
        println!("queued {} path(s) in the running GUI", paths.len());
        return Ok(ExitCode::SUCCESS);
    }
    let exe = gui_exe().ok_or_else(|| anyhow!("no running GUI and jxl-tool-gui was not found next to jxl-tool"))?;
    let mut cmd = std::process::Command::new(exe);
    if let Some(p) = &priority {
        cmd.arg("--priority").arg(p);
    }
    if let Some(p) = &preset {
        cmd.arg("--preset").arg(p);
    }
    cmd.args(&paths);
    jxl_tool::process::spawn_detached(&mut cmd).context("starting the GUI")?;
    println!("started the GUI with {} path(s)", paths.len());
    Ok(ExitCode::SUCCESS)
}

fn passwords_cmd(action: PwCmd) -> Result<ExitCode> {
    let mut list = passwords::load();
    match action {
        PwCmd::List { reveal } => {
            if list.is_empty() {
                println!("(no saved passwords) — {}", passwords::store_path().display());
            }
            for (i, p) in list.iter().enumerate() {
                println!("{:>3}. {}", i + 1, if reveal { p.clone() } else { passwords::mask(p) });
            }
            return Ok(ExitCode::SUCCESS);
        }
        PwCmd::Add { password } => {
            if !list.contains(&password) {
                list.push(password);
            }
        }
        PwCmd::Remove { which } => {
            let before = list.len();
            match which.parse::<usize>() {
                Ok(n) if n >= 1 && n <= list.len() => {
                    list.remove(n - 1);
                }
                _ => list.retain(|p| *p != which),
            }
            if list.len() == before {
                bail!("no such password");
            }
        }
        PwCmd::Clear => list.clear(),
    }
    passwords::save(&list)?;
    println!("{} saved password(s)", list.len());
    Ok(ExitCode::SUCCESS)
}

