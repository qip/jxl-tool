//! Persistent settings (TOML in the user's config directory).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::formats::{Group, ImageKind};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum OriginalsPolicy {
    #[default]
    Keep,
    Recycle,
    Delete,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExistingPolicy {
    #[default]
    Skip,
    Overwrite,
    Rename,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PngTextPolicy {
    /// Move PNG text chunks (that cjxl would drop) into the XMP packet.
    #[default]
    Xmp,
    /// Let cjxl drop them, log a warning.
    Drop,
    /// Do not convert files that carry such chunks.
    Skip,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum GateAction {
    #[default]
    Skip,
    Hold,
    Convert,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CpuPriority {
    Idle,
    #[default]
    Below,
    Normal,
}

impl CpuPriority {
    pub fn label(self) -> &'static str {
        match self {
            CpuPriority::Idle => "Idle",
            CpuPriority::Below => "Below normal",
            CpuPriority::Normal => "Normal",
        }
    }
}

/// Disk I/O priority of the tool's own reads (sources) and writes (outputs).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum IoPriority {
    #[default]
    Normal,
    Low,
    /// Windows: background I/O; Linux: the idle class (only when the disk is otherwise idle).
    VeryLow,
}

impl IoPriority {
    pub fn label(self) -> &'static str {
        match self {
            IoPriority::Normal => "Normal",
            IoPriority::Low => "Low",
            IoPriority::VeryLow => "Very low",
        }
    }
}

/// One set of cjxl options: `key -> value` (keys from [`crate::cjxlopts::OPTIONS`]) plus free-form args.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct OptionSet {
    pub values: BTreeMap<String, String>,
    pub extra_args: String,
}

impl OptionSet {
    pub fn with(mut self, k: &str, v: &str) -> Self {
        self.values.insert(k.to_string(), v.to_string());
        self
    }
    pub fn get(&self, k: &str) -> Option<&str> {
        self.values.get(k).map(|s| s.as_str())
    }
}

/// Option sets per format group.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Profiles {
    pub jpeg: OptionSet,
    pub lossless: OptionSet,
    pub animated: OptionSet,
}

impl Default for Profiles {
    fn default() -> Self {
        Profiles::lossless(7)
    }
}

impl Profiles {
    pub fn lossless(effort: u8) -> Self {
        let e = effort.to_string();
        Profiles {
            jpeg: OptionSet::default().with("effort", &e).with("lossless_jpeg", "1"),
            lossless: OptionSet::default().with("distance", "0").with("effort", &e),
            animated: OptionSet::default().with("distance", "0").with("effort", &e),
        }
    }
    pub fn get(&self, g: Group) -> &OptionSet {
        match g {
            Group::Jpeg => &self.jpeg,
            Group::Lossless => &self.lossless,
            Group::Animated => &self.animated,
        }
    }
    pub fn get_mut(&mut self, g: Group) -> &mut OptionSet {
        match g {
            Group::Jpeg => &mut self.jpeg,
            Group::Lossless => &mut self.lossless,
            Group::Animated => &mut self.animated,
        }
    }
}

pub fn builtin_presets() -> BTreeMap<String, Profiles> {
    let mut m = BTreeMap::new();
    m.insert("Lossless e7 (default)".to_string(), Profiles::lossless(7));
    m.insert("Lossless fast e3".to_string(), Profiles::lossless(3));
    m.insert("Archive e9".to_string(), Profiles::lossless(9));
    let mut lossy = Profiles::lossless(7);
    lossy.jpeg = OptionSet::default().with("effort", "7").with("lossless_jpeg", "0").with("distance", "1.0");
    lossy.lossless = OptionSet::default().with("effort", "7").with("distance", "1.0");
    m.insert("Photo lossy d1.0".to_string(), lossy);
    let mut lossy_keep_jpeg = Profiles::lossless(7);
    lossy_keep_jpeg.lossless = OptionSet::default().with("effort", "7").with("distance", "1.0");
    m.insert("Lossy d1.0 (JPEG lossless)".to_string(), lossy_keep_jpeg);
    m
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Formats {
    pub jpeg: bool,
    pub png: bool,
    pub gif: bool,
    pub bmp: bool,
    pub tiff: bool,
    pub webp: bool,
    pub tga: bool,
    pub pnm: bool,
    pub qoi: bool,
}

impl Default for Formats {
    fn default() -> Self {
        Formats { jpeg: true, png: true, gif: true, bmp: true, tiff: true, webp: true, tga: true, pnm: true, qoi: true }
    }
}

impl Formats {
    pub fn enabled(&self, k: ImageKind) -> bool {
        match k {
            ImageKind::Jpeg => self.jpeg,
            ImageKind::Png | ImageKind::Apng => self.png,
            ImageKind::Gif => self.gif,
            ImageKind::Bmp => self.bmp,
            ImageKind::Tiff => self.tiff,
            ImageKind::WebpLossless => self.webp,
            ImageKind::WebpLossy | ImageKind::WebpAnimated => false,
            ImageKind::Tga => self.tga,
            ImageKind::Qoi => self.qoi,
            ImageKind::Pnm | ImageKind::PnmOther | ImageKind::Pfm => self.pnm,
            ImageKind::Jxl => false,
        }
    }

    /// Parse a comma list like `jpeg,png,gif`.
    pub fn from_list(s: &str) -> Formats {
        let mut f = Formats { jpeg: false, png: false, gif: false, bmp: false, tiff: false, webp: false, tga: false, pnm: false, qoi: false };
        for t in s.split(',').map(|t| t.trim().to_ascii_lowercase()) {
            match t.as_str() {
                "jpeg" | "jpg" => f.jpeg = true,
                "png" | "apng" => f.png = true,
                "gif" => f.gif = true,
                "bmp" => f.bmp = true,
                "tiff" | "tif" => f.tiff = true,
                "webp" => f.webp = true,
                "tga" => f.tga = true,
                "pnm" | "ppm" | "pgm" | "pam" | "pfm" => f.pnm = true,
                "qoi" => f.qoi = true,
                "all" => f = Formats::default(),
                _ => {}
            }
        }
        f
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OutputSettings {
    /// Mirror outputs under this folder instead of writing next to the sources.
    pub out_dir: Option<PathBuf>,
    pub existing: ExistingPolicy,
    /// Keep the original when the JXL saves less than this many percent (0 = only when larger).
    pub min_file_saving_pct: f64,
    /// Restore the modification time of folders the tool wrote into.
    pub restore_parent_mtime: bool,
    /// Use the archive's single top-level folder as the output folder when there is one.
    pub smart_root: bool,
    /// Process archives found while walking folders.
    pub archives_in_folders: bool,
    /// Process archives nested inside archives (in memory).
    pub nested_archives: bool,
    pub max_nested_depth: u32,
    /// Linux only: process nested RAR archives through a file in /dev/shm (tmpfs).
    pub nested_rar_tmpfs: bool,
    /// Encoding of non-UTF-8 zip file names: "auto" or an encoding label (shift_jis, gbk, big5, euc-kr, ...).
    pub zip_encoding: String,
    pub png_text: PngTextPolicy,
    /// Lossy encodes: put the source's exact ICC profile into the JXL (cjxl swaps it for the
    /// nearest built-in color space). sRGB profiles stay as cjxl codes them.
    pub keep_icc: bool,
    /// Carry IPTC that isn't already in the Exif/XMP into the XMP, as one block.
    pub iptc_to_xmp: bool,
}

impl Default for OutputSettings {
    fn default() -> Self {
        OutputSettings {
            out_dir: None,
            existing: ExistingPolicy::Skip,
            min_file_saving_pct: 0.0,
            restore_parent_mtime: true,
            smart_root: true,
            archives_in_folders: true,
            nested_archives: true,
            max_nested_depth: 4,
            nested_rar_tmpfs: false,
            zip_encoding: "auto".into(),
            png_text: PngTextPolicy::Xmp,
            keep_icc: true,
            iptc_to_xmp: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OriginalsSettings {
    pub policy: OriginalsPolicy,
    /// Verify lossless results (bit-exact JPEG reconstruction / identical pixels) before removing originals.
    pub verify: bool,
}

impl Default for OriginalsSettings {
    fn default() -> Self {
        OriginalsSettings { policy: OriginalsPolicy::Keep, verify: true }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GateSettings {
    /// Probe each job before it starts and skip it when the projected saving is too small.
    pub enabled: bool,
    pub min_saving_pct: f64,
    pub samples: usize,
    pub max_samples: usize,
    pub action: GateAction,
    /// For folder jobs: decide per format group instead of for the whole job.
    pub per_group: bool,
    /// Archive jobs: re-check the real saving after `early_abort_fraction` of the image bytes.
    pub early_abort: bool,
    pub early_abort_fraction: f64,
}

impl Default for GateSettings {
    fn default() -> Self {
        GateSettings {
            enabled: false,
            min_saving_pct: 10.0,
            samples: 8,
            max_samples: 32,
            action: GateAction::Skip,
            per_group: false,
            early_abort: false,
            early_abort_fraction: 0.1,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PerfSettings {
    /// Parallel cjxl processes (0 = one per physical CPU core).
    pub workers: usize,
    /// `--num_threads` for each cjxl process.
    pub threads_per_process: i32,
    pub priority: CpuPriority,
    /// Read-ahead memory: image files and archive entries read and waiting to be encoded (and
    /// those being encoded). Filled in batches.
    pub memory_budget_mb: u64,
    /// Reading stops when the read-ahead memory is full and starts the next batch when the files
    /// waiting in it are down to this share of it (percent).
    pub refill_pct: u8,
    /// Outputs wait in memory and are written in one go once they reach this size (MB; 0: as
    /// soon as each is encoded).
    pub write_batch_mb: u64,
    /// Disk I/O priority of the tool's reads and writes.
    pub io_priority: IoPriority,
}

impl Default for PerfSettings {
    fn default() -> Self {
        PerfSettings { workers: 0, threads_per_process: 2, priority: CpuPriority::Below, memory_budget_mb: 1024, refill_pct: 25, write_batch_mb: 256, io_priority: IoPriority::Normal }
    }
}

impl PerfSettings {
    pub fn effective_workers(&self) -> usize {
        if self.workers > 0 {
            self.workers
        } else {
            // Physical cores, not logical/2: hybrid and non-SMT CPUs (e.g. 8P+16E without
            // Hyper-Threading) have as many cores as logical CPUs.
            num_cpus::get_physical().max(1)
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ToolPaths {
    pub cjxl: Option<PathBuf>,
    pub djxl: Option<PathBuf>,
    pub bsdtar: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub profiles: Profiles,
    /// Name of the preset the current profiles came from (informational).
    pub preset: Option<String>,
    pub presets: BTreeMap<String, Profiles>,
    /// Built-in presets the user renamed or deleted, so loading doesn't bring them back.
    pub removed_presets: BTreeSet<String>,
    pub formats: Formats,
    pub output: OutputSettings,
    pub originals: OriginalsSettings,
    pub gate: GateSettings,
    pub perf: PerfSettings,
    pub tools: ToolPaths,
    pub use_saved_passwords: bool,
    pub gui: GuiSettings,
}

/// GUI-only preferences.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GuiSettings {
    /// Start processing as soon as something is added.
    pub auto_start: bool,
    pub show_settings: bool,
    /// Show file-level results in the log.
    pub log_files: bool,
    /// Images a probe from the probe window encodes.
    pub probe_samples: usize,
}

impl Default for GuiSettings {
    fn default() -> Self {
        GuiSettings { auto_start: true, show_settings: true, log_files: false, probe_samples: 8 }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            profiles: Profiles::default(),
            preset: Some("Lossless e7 (default)".into()),
            presets: builtin_presets(),
            removed_presets: BTreeSet::new(),
            formats: Formats::default(),
            output: OutputSettings::default(),
            originals: OriginalsSettings::default(),
            gate: GateSettings::default(),
            perf: PerfSettings::default(),
            tools: ToolPaths::default(),
            use_saved_passwords: true,
            gui: GuiSettings::default(),
        }
    }
}

pub fn config_dir() -> PathBuf {
    if let Ok(p) = std::env::var("JXL_TOOL_CONFIG_DIR") {
        return PathBuf::from(p);
    }
    directories::ProjectDirs::from("", "", "jxl-tool")
        .map(|d| d.config_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".jxl-tool"))
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

impl Settings {
    pub fn load() -> Settings {
        Self::load_from(&config_path()).unwrap_or_default()
    }

    pub fn load_from(path: &Path) -> Result<Settings> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut s: Settings = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        for (k, v) in builtin_presets() {
            if !s.removed_presets.contains(&k) {
                s.presets.entry(k).or_insert(v);
            }
        }
        Ok(s)
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&config_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp~");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Save the current options as a preset (replacing one of that name).
    pub fn save_preset(&mut self, name: &str) {
        let name = name.trim().to_string();
        self.removed_presets.remove(&name);
        self.presets.insert(name.clone(), self.profiles.clone());
        self.preset = Some(name);
    }

    pub fn delete_preset(&mut self, name: &str) {
        if self.presets.remove(name).is_some() && builtin_presets().contains_key(name) {
            self.removed_presets.insert(name.to_string());
        }
        if self.preset.as_deref() == Some(name) {
            self.preset = None;
        }
    }

    /// Rename a preset; the new name must be free. Returns the new (trimmed) name.
    pub fn rename_preset(&mut self, old: &str, new: &str) -> Result<String, String> {
        let new = new.trim();
        if new.is_empty() {
            return Err("the name is empty".into());
        }
        if new == old {
            return Ok(new.to_string());
        }
        if self.presets.contains_key(new) {
            return Err(format!("there is already a preset named '{new}'"));
        }
        let p = self.presets.remove(old).ok_or_else(|| format!("there is no preset named '{old}'"))?;
        if builtin_presets().contains_key(old) {
            self.removed_presets.insert(old.to_string());
        }
        self.removed_presets.remove(new);
        self.presets.insert(new.to_string(), p);
        if self.preset.as_deref() == Some(old) {
            self.preset = Some(new.to_string());
        }
        Ok(new.to_string())
    }

    pub fn apply_preset(&mut self, name: &str) -> bool {
        if let Some(p) = self.presets.get(name) {
            self.profiles = p.clone();
            self.preset = Some(name.to_string());
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_and_delete_presets_survive_reload() {
        let dir = std::env::temp_dir().join(format!("jxl-tool-presets-{}", std::process::id()));
        let path = dir.join("config.toml");
        let mut s = Settings::default();
        let builtin = "Lossless e7 (default)";
        assert_eq!(s.rename_preset(builtin, "  Mine  ").unwrap(), "Mine");
        assert_eq!(s.preset.as_deref(), Some("Mine"));
        let other = s.presets.keys().find(|k| *k != "Mine").unwrap().clone();
        assert!(s.rename_preset("Mine", &other).is_err());
        assert!(s.rename_preset("Mine", " ").is_err());
        s.delete_preset(&other);
        s.save_to(&path).unwrap();
        let back = Settings::load_from(&path).unwrap();
        assert!(back.presets.contains_key("Mine"));
        assert!(!back.presets.contains_key(builtin), "a renamed built-in must not come back");
        assert!(!back.presets.contains_key(&other), "a deleted built-in must not come back");
        // Taking the built-in name again makes it a normal preset.
        let mut back = back;
        back.rename_preset("Mine", builtin).unwrap();
        assert!(!back.removed_presets.contains(builtin));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrip() {
        let s = Settings::default();
        let t = toml::to_string_pretty(&s).unwrap();
        let back: Settings = toml::from_str(&t).unwrap();
        assert_eq!(s, back);
        let partial: Settings = toml::from_str("[perf]\nworkers = 3\n").unwrap();
        assert_eq!(partial.perf.workers, 3);
        assert_eq!(partial.output.existing, ExistingPolicy::Skip);
    }
}
