//! Timestamps and attributes: reading, converting (DOS / FILETIME / Unix) and applying.

use std::fs::Metadata;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{Local, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Times {
    pub modified: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    pub created: Option<SystemTime>,
}

impl Times {
    pub fn from_metadata(m: &Metadata) -> Times {
        Times { modified: m.modified().ok(), accessed: m.accessed().ok(), created: m.created().ok() }
    }
    pub fn of(path: &Path) -> Times {
        std::fs::metadata(path).map(|m| Times::from_metadata(&m)).unwrap_or_default()
    }
    pub fn is_empty(&self) -> bool {
        self.modified.is_none() && self.accessed.is_none() && self.created.is_none()
    }
    pub fn modified_only(t: Option<SystemTime>) -> Times {
        Times { modified: t, accessed: None, created: None }
    }
}

/// Windows FILETIME (100 ns ticks since 1601-01-01 UTC).
pub fn from_filetime(ft: u64) -> Option<SystemTime> {
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    if ft == 0 {
        return None;
    }
    if ft >= EPOCH_DIFF {
        Some(UNIX_EPOCH + Duration::from_nanos((ft - EPOCH_DIFF).saturating_mul(100)))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_nanos((EPOCH_DIFF - ft).saturating_mul(100)))
    }
}

pub fn from_unix(secs: i64) -> Option<SystemTime> {
    if secs >= 0 {
        Some(UNIX_EPOCH + Duration::from_secs(secs as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs()))
    }
}

/// Local wall-clock date/time (as stored in DOS timestamps) to an absolute time.
pub fn from_local(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> Option<SystemTime> {
    let naive = NaiveDate::from_ymd_opt(y, mo, d)?.and_hms_opt(h, mi, s.min(59))?;
    let dt = Local.from_local_datetime(&naive).earliest()?;
    Some(dt.into())
}

/// MS-DOS packed date/time (`date << 16 | time`), local time, 2 s resolution.
pub fn from_dos(packed: u32) -> Option<SystemTime> {
    let date = (packed >> 16) as u16;
    let time = packed as u16;
    let y = 1980 + (date >> 9) as i32;
    let mo = ((date >> 5) & 0xF) as u32;
    let d = (date & 0x1F) as u32;
    let h = (time >> 11) as u32;
    let mi = ((time >> 5) & 0x3F) as u32;
    let s = ((time & 0x1F) * 2) as u32;
    from_local(y, mo, d, h, mi, s)
}

/// Apply times to a file or directory. Missing values are left unchanged where possible.
pub fn apply_times(path: &Path, t: &Times) -> io::Result<()> {
    if t.is_empty() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::fs::{FileTimes, OpenOptions};
        use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let f = OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let mut ft = FileTimes::new();
        if let Some(m) = t.modified {
            ft = ft.set_modified(m);
        }
        if let Some(a) = t.accessed.or(t.modified) {
            ft = ft.set_accessed(a);
        }
        if let Some(c) = t.created {
            ft = ft.set_created(c);
        }
        f.set_times(ft)
    }
    #[cfg(not(windows))]
    {
        let cur = std::fs::metadata(path)?;
        let m = t.modified.or_else(|| cur.modified().ok()).unwrap_or_else(SystemTime::now);
        let a = t.accessed.or(t.modified).unwrap_or(m);
        filetime::set_file_times(path, filetime::FileTime::from_system_time(a), filetime::FileTime::from_system_time(m))
    }
}

/// File attributes worth carrying over (Windows: read-only/hidden; Unix: permission bits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attrs {
    pub windows: Option<u32>,
    pub unix_mode: Option<u32>,
}

impl Attrs {
    pub fn from_metadata(m: &Metadata) -> Attrs {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            Attrs { windows: Some(m.file_attributes()), unix_mode: None }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            Attrs { windows: None, unix_mode: Some(m.permissions().mode()) }
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = m;
            Attrs::default()
        }
    }
}

pub fn apply_attrs(path: &Path, a: &Attrs) -> io::Result<()> {
    #[cfg(windows)]
    {
        const KEEP: u32 = 0x1 /*READONLY*/ | 0x2 /*HIDDEN*/ | 0x20 /*ARCHIVE*/ | 0x2000 /*NOT_CONTENT_INDEXED*/;
        if let Some(w) = a.windows {
            let bits = w & KEEP;
            if bits & !0x20 != 0 {
                win_set_attrs(path, bits)?;
            }
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(m) = a.unix_mode {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(m & 0o7777))?;
        }
        Ok(())
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (path, a);
        Ok(())
    }
}

#[cfg(windows)]
fn win_set_attrs(path: &Path, attrs: u32) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let ok = unsafe { windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(wide.as_ptr(), attrs) };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Clear the read-only flag (needed before deleting on Windows).
pub fn clear_readonly(path: &Path) {
    if let Ok(m) = std::fs::metadata(path) {
        let mut p = m.permissions();
        if p.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            let _ = std::fs::set_permissions(path, p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_conv() {
        // 2020-01-01T00:00:00Z
        let ft = 132_223_104_000_000_000u64;
        let t = from_filetime(ft).unwrap();
        assert_eq!(t.duration_since(UNIX_EPOCH).unwrap().as_secs(), 1_577_836_800);
    }

    #[test]
    fn dos_conv() {
        // 2021-05-06 07:08:10 local
        let date: u32 = ((2021 - 1980) << 9) | (5 << 5) | 6;
        let time: u32 = (7 << 11) | (8 << 5) | 5;
        let t = from_dos(date << 16 | time).unwrap();
        let back: chrono::DateTime<Local> = t.into();
        assert_eq!(back.format("%Y-%m-%d %H:%M:%S").to_string(), "2021-05-06 07:08:10");
    }

    #[test]
    fn apply_roundtrip() {
        let dir = std::env::temp_dir().join(format!("jxltool-meta-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.bin");
        std::fs::write(&f, b"x").unwrap();
        let m = from_unix(1_500_000_000).unwrap();
        let c = from_unix(1_400_000_000).unwrap();
        apply_times(&f, &Times { modified: Some(m), accessed: Some(m), created: Some(c) }).unwrap();
        let got = Times::of(&f);
        assert_eq!(got.modified, Some(m));
        if cfg!(windows) {
            assert_eq!(got.created, Some(c));
        }
        apply_times(&dir, &Times::modified_only(Some(m))).unwrap();
        assert_eq!(Times::of(&dir).modified, Some(m));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
