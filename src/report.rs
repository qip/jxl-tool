//! Per-item results and run reports (CSV / JSON).

use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::formats::ImageKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemOutcome {
    /// Written as JPEG XL.
    Converted,
    /// Encoded, but the original was kept (JXL larger / saving below the minimum / conversion failed inside an archive).
    Kept,
    /// Not converted (disabled or unsupported format, output exists, ...).
    Skipped,
    /// Non-image archive entry written as-is.
    Copied,
    Failed,
}

impl ItemOutcome {
    pub fn label(self) -> &'static str {
        match self {
            ItemOutcome::Converted => "converted",
            ItemOutcome::Kept => "kept original",
            ItemOutcome::Skipped => "skipped",
            ItemOutcome::Copied => "copied",
            ItemOutcome::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ItemResult {
    pub job: u64,
    pub name: String,
    pub kind: Option<ImageKind>,
    pub outcome: ItemOutcome,
    pub in_bytes: u64,
    pub out_bytes: u64,
    pub secs: f64,
    pub verified: bool,
    pub note: String,
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() }
}

pub fn write_csv(path: &Path, items: &[ItemResult]) -> std::io::Result<()> {
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    // BOM so Excel opens UTF-8 names correctly.
    f.write_all("\u{FEFF}job,name,format,outcome,in_bytes,out_bytes,ratio,seconds,verified,note\n".as_bytes())?;
    for r in items {
        let ratio = if r.in_bytes > 0 { format!("{:.4}", r.out_bytes as f64 / r.in_bytes as f64) } else { String::new() };
        writeln!(
            f,
            "{},{},{},{},{},{},{},{:.3},{},{}",
            r.job,
            csv_field(&r.name),
            r.kind.map(|k| k.label()).unwrap_or(""),
            r.outcome.label(),
            r.in_bytes,
            r.out_bytes,
            ratio,
            r.secs,
            r.verified,
            csv_field(&r.note)
        )?;
    }
    f.flush()
}

pub fn write_json(path: &Path, items: &[ItemResult]) -> std::io::Result<()> {
    let f = std::io::BufWriter::new(std::fs::File::create(path)?);
    serde_json::to_writer_pretty(f, items).map_err(std::io::Error::other)
}

/// Write CSV or JSON depending on the extension.
pub fn write(path: &Path, items: &[ItemResult]) -> std::io::Result<()> {
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")) { write_json(path, items) } else { write_csv(path, items) }
}
