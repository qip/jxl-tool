//! `jxl-repair`: fix JPEG XL files already converted, in place, without changing their dates.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;

use jxl_tool::config::{Settings, config_path};
use jxl_tool::passwords::{self, PasswordCtx};
use jxl_tool::repair::{self, Event, Options};
use jxl_tool::tools::Tools;

/// Fix JPEG XL files in place. File dates and attributes stay as they are (and so does the
/// folder's modification date).
///
/// - Compressed Exif/XMP boxes (brob) become plain boxes, which ExifTool 12.x and most viewers
///   can read.
/// - Lossy files made from a JPEG get the JPEG's XMP back (cjxl drops it when re-encoding).
/// - Lossy files where cjxl replaced the ICC profile by a built-in color space get the
///   original's exact profile back (sRGB stays as it is).
/// - With --iptc-to-xmp, IPTC the original has (and its Exif/XMP doesn't) goes into the XMP.
///
/// Originals are looked up next to each file (a.jxl → a.jpg/a.png/..., a.png.jxl → a.png),
/// under --sources when the outputs went to another folder, and, with --archives, inside the
/// archive an output folder was extracted from.
#[derive(Parser)]
#[command(name = "jxl-repair", version)]
struct Args {
    /// .jxl files or folders (searched recursively).
    #[arg(required = true)]
    paths: Vec<PathBuf>,
    /// Show what would change; write nothing.
    #[arg(short = 'n', long)]
    dry_run: bool,
    /// Don't put ICC profiles back.
    #[arg(long)]
    no_icc: bool,
    /// Carry the original's IPTC into the XMP when it isn't already in the Exif/XMP.
    #[arg(long)]
    iptc_to_xmp: bool,
    /// Look for originals inside archives next to the output folders.
    #[arg(long)]
    archives: bool,
    /// Originals are in this folder tree (outputs written elsewhere with --out): DIR matches
    /// each given folder, e.g. `jxl-repair E:\Out --sources D:\Photos` for outputs of
    /// `jxl-tool convert D:\Photos\Trip --out E:\Out`.
    #[arg(long, value_name = "DIR")]
    sources: Option<PathBuf>,
    /// Archive passwords to try (repeatable; tried before the saved list).
    #[arg(long = "password", value_name = "PW")]
    passwords: Vec<String>,
    /// File with one password per line.
    #[arg(long, value_name = "FILE")]
    password_file: Option<PathBuf>,
    /// Don't use the saved password list.
    #[arg(long)]
    no_saved_passwords: bool,
    /// Also list files that needed no change.
    #[arg(short, long)]
    verbose: bool,
    /// Only print problems and the summary.
    #[arg(short, long)]
    quiet: bool,
}

fn main() -> ExitCode {
    match real_main() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn real_main() -> Result<ExitCode> {
    let a = Args::parse();
    let p = config_path();
    let settings = if p.exists() { Settings::load_from(&p).unwrap_or_default() } else { Settings::default() };
    let mut pws = a.passwords.clone();
    if let Some(f) = &a.password_file {
        let text = std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
        pws.extend(text.lines().map(|l| l.trim_end_matches('\r').to_string()).filter(|l| !l.is_empty()));
    }
    let saved = if a.no_saved_passwords || !a.archives { Vec::new() } else { passwords::load() };
    let tools = Tools::discover(&settings.tools);
    let o = Options {
        dry_run: a.dry_run,
        keep_icc: !a.no_icc,
        iptc_to_xmp: a.iptc_to_xmp,
        archives: a.archives,
        sources: match &a.sources {
            Some(s) if !s.is_dir() => anyhow::bail!("--sources {}: not a folder", s.display()),
            Some(s) => Some(std::path::absolute(s)?),
            None => None,
        },
        passwords: Arc::new(PasswordCtx::new(&pws, &saved)),
        zip_encoding: settings.output.zip_encoding.clone(),
        bsdtar: tools.bsdtar.path.clone(),
    };
    let fixed_word = if a.dry_run { "would fix" } else { "fixed" };
    let (verbose, quiet) = (a.verbose, a.quiet);
    let mut report = |e: Event| match e {
        Event::Fixed { path, what } if !quiet => println!("{fixed_word}: {} ({what})", path.display()),
        Event::Unchanged { path } if verbose => println!("ok: {}", path.display()),
        Event::Warn { path, msg } => eprintln!("warning: {}: {msg}", path.display()),
        Event::Error { path, msg } => eprintln!("error: {}: {msg}", path.display()),
        _ => {}
    };
    let s = repair::run(&a.paths, &o, &mut report);
    println!(
        "{} JPEG XL files checked, {} {}: {} with plain metadata boxes, {} with their XMP back, {} with their ICC profile back, {} with IPTC in XMP{}{}",
        s.checked,
        s.fixed,
        fixed_word,
        s.plain_boxes,
        s.xmp,
        s.icc,
        s.iptc,
        if s.no_original > 0 { format!("; original not found for {}", s.no_original) } else { String::new() },
        if s.errors > 0 { format!("; {} errors", s.errors) } else { String::new() },
    );
    Ok(if s.errors > 0 { ExitCode::from(1) } else { ExitCode::SUCCESS })
}
