//! jxl-tool: batch JPEG XL conversion of files, folders and archives on top of `cjxl`.
//!
//! The engine is shared by the CLI (`jxl-tool`) and the GUI (`jxl-tool-gui`).
//! Archives are read fully in memory: no extracted originals are ever written to disk.

pub mod cjxlopts;
pub mod config;
pub mod convert;
pub mod decode;
pub mod disk;
pub mod diskid;
pub mod engine;
pub mod estimate;
pub mod formats;
pub mod fsops;
pub mod imgmeta;
pub mod ioprio;
pub mod iptc;
pub mod ipc;
pub mod jxlfile;
pub mod meta;
pub mod passwords;
pub mod pngtext;
pub mod probe;
pub mod process;
pub mod repair;
pub mod report;
pub mod scan;
pub mod source;
pub mod tools;
pub mod util;
pub mod verify;

#[cfg(feature = "gui")]
pub mod gui;

pub use config::Settings;
pub use engine::Engine;
