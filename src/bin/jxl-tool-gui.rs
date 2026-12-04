//! jxl-tool GUI. Paths given on the command line (or via "Send to" / drag onto the exe) are
//! queued; when a window is already open they are handed to it instead.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;

fn main() -> eframe::Result {
    let mut args = jxl_tool::gui::GuiArgs::default();
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("--priority") => args.priority = it.next().and_then(|v| v.into_string().ok()),
            Some("--preset") => args.preset = it.next().and_then(|v| v.into_string().ok()),
            _ => args.paths.push(PathBuf::from(a)),
        }
    }
    jxl_tool::gui::run(args)
}
