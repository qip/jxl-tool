//! Locating cjxl / djxl / bsdtar and reading their capabilities.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cjxlopts::Capabilities;
use crate::config::ToolPaths;

#[derive(Clone, Debug, Default)]
pub struct Tool {
    pub path: Option<PathBuf>,
    pub version: String,
}

impl Tool {
    pub fn available(&self) -> bool {
        self.path.is_some()
    }
}

#[derive(Clone, Debug, Default)]
pub struct Tools {
    pub cjxl: Tool,
    pub djxl: Tool,
    pub bsdtar: Tool,
    pub caps: Capabilities,
}

fn exe_name(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

/// Look for an executable: configured path, next to our own executable, then PATH.
pub fn find_tool(name: &str, configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = configured {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    let file = exe_name(name);
    if let Ok(me) = std::env::current_exe() {
        if let Some(dir) = me.parent() {
            let p = dir.join(&file);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let p = dir.join(&file);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Every `name` executable next to jxl-tool and on PATH, in search order.
fn find_all(name: &str) -> Vec<PathBuf> {
    let file = exe_name(name);
    let mut dirs: Vec<PathBuf> = std::env::current_exe().ok().and_then(|m| m.parent().map(Path::to_path_buf)).into_iter().collect();
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    dirs.into_iter().map(|d| d.join(&file)).filter(|p| p.is_file()).collect()
}

fn hidden(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

fn first_line(cmd: &Path, args: &[&str]) -> String {
    hidden(Command::new(cmd).args(args))
        .output()
        .ok()
        .map(|o| {
            let mut s = String::from_utf8_lossy(&o.stdout).to_string();
            if s.trim().is_empty() {
                s = String::from_utf8_lossy(&o.stderr).to_string();
            }
            s.lines().next().unwrap_or("").trim().to_string()
        })
        .unwrap_or_default()
}

impl Tools {
    pub fn discover(paths: &ToolPaths) -> Tools {
        crate::process::quiet_error_dialogs();
        let mut t = Tools::default();
        if let Some(p) = find_tool("cjxl", paths.cjxl.as_deref()) {
            t.cjxl.version = first_line(&p, &["--version"]);
            if let Ok(o) = hidden(Command::new(&p).args(["-h", "-v", "-v", "-v", "-v"])).output() {
                let mut help = String::from_utf8_lossy(&o.stdout).to_string();
                help.push_str(&String::from_utf8_lossy(&o.stderr));
                t.caps = Capabilities::from_help(&help);
            }
            t.cjxl.path = Some(p);
        }
        if let Some(p) = find_tool("djxl", paths.djxl.as_deref()) {
            t.djxl.version = first_line(&p, &["--version"]);
            t.djxl.path = Some(p);
        }
        // bsdtar: Windows ships it as tar.exe in System32; on Linux GNU tar is "tar", so prefer
        // "bsdtar". Other tars on PATH (Git for Windows, MSYS) are GNU tar, so every candidate is
        // checked until one reports bsdtar.
        let mut cands: Vec<PathBuf> = paths.bsdtar.iter().filter(|p| p.is_file()).cloned().collect();
        cands.extend(find_all("bsdtar"));
        if cfg!(windows) {
            if let Some(root) = std::env::var_os("SystemRoot") {
                cands.push(PathBuf::from(root).join("System32").join("tar.exe"));
            }
            cands.extend(find_all("tar"));
        }
        let mut seen = std::collections::HashSet::new();
        for p in cands.into_iter().filter(|p| p.is_file()) {
            if !seen.insert(p.to_string_lossy().to_lowercase()) {
                continue;
            }
            let v = first_line(&p, &["--version"]);
            if v.contains("bsdtar") {
                t.bsdtar.version = v;
                t.bsdtar.path = Some(p);
                break;
            }
        }
        t
    }
}
