//! File-system helpers: safe names, atomic writes, unique names, removing originals.

use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use crate::config::OriginalsPolicy;

const WIN_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Make one path component safe to create on this OS.
pub fn sanitize_component(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c == '\0' || c == '/' || c == '\\' || (cfg!(windows) && (c < ' ' || "<>:\"|?*".contains(c))) {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cfg!(windows) {
        while out.ends_with('.') || out.ends_with(' ') {
            out.pop();
        }
        let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
        if WIN_RESERVED.contains(&stem.as_str()) {
            out.insert(0, '_');
        }
    }
    out
}

/// Turn an archive entry name into a safe relative path. `..`, roots and drive prefixes are dropped,
/// so nothing can be written outside the destination folder.
pub fn sanitize_rel_path(name: &str) -> Option<PathBuf> {
    let mut p = PathBuf::new();
    for part in name.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            continue;
        }
        let c = sanitize_component(part);
        if c.is_empty() || c == "." || c == ".." {
            continue;
        }
        p.push(c);
    }
    if p.as_os_str().is_empty() { None } else { Some(p) }
}

/// True if `child` stays within `root` lexically (defense in depth after sanitizing).
pub fn is_within(root: &Path, child: &Path) -> bool {
    child.starts_with(root) && !child.components().any(|c| matches!(c, Component::ParentDir))
}

/// `name.ext` -> `name (2).ext`, `name (3).ext`, ... until free.
pub fn unique_path(p: &Path) -> PathBuf {
    if !p.exists() {
        return p.to_path_buf();
    }
    let parent = p.parent().unwrap_or(Path::new(""));
    let file = p.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
    let (stem, ext) = if p.is_dir() {
        (file.clone(), String::new())
    } else {
        match file.rfind('.') {
            Some(i) if i > 0 => (file[..i].to_string(), file[i..].to_string()),
            _ => (file.clone(), String::new()),
        }
    };
    for n in 2.. {
        let cand = parent.join(format!("{stem} ({n}){ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    unreachable!()
}

/// Write `data` to `dest` through a temporary sibling file and a rename.
/// With `sync`, the data is flushed to disk before the rename (used when originals get removed).
pub fn write_atomic(dest: &Path, data: &[u8], overwrite: bool, sync: bool) -> io::Result<()> {
    if !overwrite && dest.exists() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} exists", dest.display())));
    }
    let name = dest.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
    let tmp = dest.with_file_name(format!("{name}.{:08x}.tmp~", rand::random::<u32>()));
    let res = (|| {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        crate::ioprio::apply(&f);
        f.write_all(data)?;
        if sync {
            f.sync_all()?;
        }
        drop(f);
        if overwrite && dest.exists() {
            crate::meta::clear_readonly(dest);
        }
        std::fs::rename(&tmp, dest)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Write a new file (no temporary; used inside the private `.jxl-partial` folder).
pub fn write_new(dest: &Path, data: &[u8]) -> io::Result<()> {
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::File::create(dest)?;
    crate::ioprio::apply(&f);
    f.write_all(data)
}

/// Folder at a job's root that takes originals "recycled" where there is no Recycle Bin. Scans
/// skip it.
pub const RECYCLED_DIR: &str = "jxl-recycled";

/// What happened to an original.
#[derive(Debug, PartialEq, Eq)]
pub enum Removed {
    Kept,
    Recycled,
    /// Moved here (inside the job root's `RECYCLED_DIR`).
    Moved(PathBuf),
    Deleted,
}

/// Apply the originals policy to one path. "Recycle" on a drive without a Recycle Bin (network
/// and removable drives, where Windows would delete for good), or when the Recycle Bin / trash
/// refuses, moves the file to `<job_root>/jxl-recycled/<its path under job_root>` instead.
pub fn remove_original(path: &Path, policy: OriginalsPolicy, job_root: &Path) -> io::Result<Removed> {
    match policy {
        OriginalsPolicy::Keep => Ok(Removed::Kept),
        OriginalsPolicy::Recycle if !has_recycle_bin(path) => move_to_recycled(path, job_root).map(Removed::Moved),
        OriginalsPolicy::Recycle => match trash::delete(path) {
            Ok(()) => Ok(Removed::Recycled),
            Err(e) => move_to_recycled(path, job_root)
                .map(Removed::Moved)
                .map_err(|e2| io::Error::other(format!("recycle bin: {e}; moving to {RECYCLED_DIR}: {e2}"))),
        },
        OriginalsPolicy::Delete => {
            let r = std::fs::remove_file(path);
            match r {
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    crate::meta::clear_readonly(path);
                    std::fs::remove_file(path)
                }
                other => other,
            }
            .map(|()| Removed::Deleted)
        }
    }
}

/// Move `path` into `<job_root>/jxl-recycled`, at its path relative to `job_root` (a free name
/// if that is taken). The file keeps its times; returns where it went.
pub fn move_to_recycled(path: &Path, job_root: &Path) -> io::Result<PathBuf> {
    let rel = match path.strip_prefix(job_root) {
        Ok(r) if !r.as_os_str().is_empty() => r.to_path_buf(),
        _ => PathBuf::from(path.file_name().ok_or_else(|| io::Error::other("no file name"))?),
    };
    let dest = free_name(&job_root.join(RECYCLED_DIR).join(rel));
    if let Some(d) = dest.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::rename(path, &dest)?;
    Ok(dest)
}

/// `p`, or `stem (2).ext`, `stem (3).ext`... whichever doesn't exist yet.
fn free_name(p: &Path) -> PathBuf {
    if !p.exists() {
        return p.to_path_buf();
    }
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..).map(|n| p.with_file_name(format!("{stem} ({n}){ext}"))).find(|c| !c.exists()).unwrap()
}

/// Whether recycling `path` really goes to a Recycle Bin: only fixed local drives have one
/// (Windows deletes files on network and removable drives for good). Elsewhere the trash is
/// tried, and `remove_original` falls back to the folder if it refuses.
#[cfg(windows)]
pub fn has_recycle_bin(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumePathNameW};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = [0u16; 1024];
    // SAFETY: both buffers are valid; `wide` is NUL-terminated and `root` holds 1024 units.
    let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) };
    if ok == 0 {
        return false;
    }
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: `root` is NUL-terminated by GetVolumePathNameW.
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
}

#[cfg(not(windows))]
pub fn has_recycle_bin(_path: &Path) -> bool {
    true
}

/// All volumes of a multi-volume RAR set given its first volume (or just the path).
pub fn volume_set(first: &Path) -> Vec<PathBuf> {
    let mut out = vec![first.to_path_buf()];
    let Some(dir) = first.parent() else { return out };
    let name = first.file_name().map(|f| f.to_string_lossy().to_lowercase()).unwrap_or_default();
    let stem = crate::formats::archive_stem(&name).to_lowercase();
    let new_style = name.ends_with(".rar") && name.len() > stem.len() + 4 && name[stem.len()..].starts_with(".part");
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_lowercase();
            if n == name {
                continue;
            }
            let matches = if new_style {
                n.starts_with(&format!("{stem}.part")) && n.ends_with(".rar") && crate::formats::is_continuation_volume(&n)
            } else {
                let base = name.trim_end_matches(".rar").trim_end_matches(".cbr");
                n.starts_with(base)
                    && n.len() == base.len() + 4
                    && crate::formats::is_continuation_volume(&n)
            };
            if matches {
                out.push(e.path());
            }
        }
    }
    out
}

/// Move everything from `src` into `dst` (replacing files), then remove `src`.
pub fn merge_move(src: &Path, dst: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let target = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            merge_move(&e.path(), &target)?;
        } else {
            if target.exists() {
                crate::meta::clear_readonly(&target);
            }
            std::fs::rename(e.path(), &target)?;
        }
    }
    std::fs::remove_dir(src)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycled_folder_keeps_paths_and_times() {
        let root = std::env::temp_dir().join(format!("jxl-tool-recycled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sub = root.join("a").join("b");
        std::fs::create_dir_all(&sub).unwrap();
        let f = sub.join("x.jpg");
        std::fs::write(&f, b"one").unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
        std::fs::File::options().write(true).open(&f).unwrap().set_modified(old).unwrap();
        let to = move_to_recycled(&f, &root).unwrap();
        assert_eq!(to, root.join(RECYCLED_DIR).join("a").join("b").join("x.jpg"));
        assert!(!f.exists());
        assert_eq!(std::fs::metadata(&to).unwrap().modified().unwrap(), old);
        // The same name again (a second run): a free name next to it.
        std::fs::write(&f, b"two").unwrap();
        let to2 = move_to_recycled(&f, &root).unwrap();
        assert_eq!(to2, root.join(RECYCLED_DIR).join("a").join("b").join("x (2).jpg"));
        assert_eq!(std::fs::read(&to2).unwrap(), b"two");
        // A file outside the root goes in by its name.
        let outside = std::env::temp_dir().join(format!("jxl-tool-recycled-out-{}.png", std::process::id()));
        std::fs::write(&outside, b"3").unwrap();
        assert_eq!(move_to_recycled(&outside, &root).unwrap(), root.join(RECYCLED_DIR).join(outside.file_name().unwrap()));
        #[cfg(windows)]
        assert!(has_recycle_bin(&root), "the temp folder is on a fixed drive");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rel_paths() {
        assert_eq!(sanitize_rel_path("../../etc/passwd").unwrap(), PathBuf::from("etc").join("passwd"));
        assert_eq!(sanitize_rel_path("/abs/x.png").unwrap(), PathBuf::from("abs").join("x.png"));
        assert_eq!(sanitize_rel_path("a\\b\\c.jpg").unwrap(), PathBuf::from("a").join("b").join("c.jpg"));
        assert!(sanitize_rel_path("../..").is_none());
        if cfg!(windows) {
            assert_eq!(sanitize_rel_path("C:/x/CON.txt").unwrap(), PathBuf::from("C_").join("x").join("_CON.txt"));
            assert_eq!(sanitize_component("a?b. "), "a_b");
        }
    }
}
