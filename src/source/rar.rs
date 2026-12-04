//! RAR / CBR reader through the UnRAR library (RAR4 + RAR5, solid, multi-volume, passwords).
//! UnRAR only opens files by path, so nested RAR archives need a tmpfs file (Linux opt-in).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use unrar::Archive;
use unrar::error::{Code, UnrarError};

use super::{ArchiveRead, EntryInfo, Flow, Listing, SResult, Sink, SourceError};
use crate::meta::{Times, from_dos};
use crate::passwords::PasswordCtx;

pub struct RarReader {
    path: PathBuf,
    pw: Arc<PasswordCtx>,
    /// Remove `path` when dropped (tmpfs copy of a nested archive).
    temp: bool,
    /// Password that opened encrypted headers.
    header_pw: Option<String>,
    listing: Listing,
}

fn is_pw(e: &UnrarError) -> bool {
    matches!(e.code, Code::MissingPassword | Code::BadPassword)
}

fn rerr(e: UnrarError) -> SourceError {
    if is_pw(&e) {
        SourceError::NeedsPassword
    } else {
        SourceError::Other(format!("rar: {e}"))
    }
}

fn list_with(path: &PathBuf, pw: Option<&str>) -> Result<Listing, UnrarError> {
    let archive = match pw {
        Some(p) => Archive::with_password(path, p.as_bytes()),
        None => Archive::new(path),
    };
    let open = archive.open_for_listing()?;
    let solid = open.is_solid();
    let mut entries = Vec::new();
    for (i, h) in open.enumerate() {
        let h = h?;
        entries.push(EntryInfo {
            index: i,
            name: h.filename.to_string_lossy().replace('\\', "/"),
            is_dir: h.is_directory(),
            size: h.unpacked_size,
            times: Times::modified_only(from_dos(h.file_time)),
            encrypted: h.is_encrypted(),
        });
    }
    // Same open mode and header order as above, so entries line up by position.
    if let Some(precise) = precise_times(path, pw).filter(|t| t.len() == entries.len() && plausible(&entries, t)) {
        for (e, t) in entries.iter_mut().zip(precise) {
            if t.modified.is_some() {
                e.times = t;
            }
        }
    }
    Ok(Listing { entries, solid })
}

/// Guards against reading the wrong bytes (a struct layout mismatch gives dates near 1601): each
/// precise time must lie within a DST shift, plus the DOS time's 2-second step, of the DOS time.
fn plausible(entries: &[EntryInfo], precise: &[Times]) -> bool {
    entries.iter().zip(precise).all(|(e, t)| match (e.times.modified, t.modified) {
        (Some(a), Some(b)) => {
            let d = a.duration_since(b).or_else(|_| b.duration_since(a)).unwrap_or_default();
            d <= std::time::Duration::from_secs(2 * 3600 + 2)
        }
        _ => true,
    })
}

/// UnRAR's `wchar_t`: only its size matters here.
#[cfg(windows)]
type WChar = u16;
#[cfg(not(windows))]
type WChar = i32;

/// `RAROpenArchiveDataEx` exactly as UnRAR's dll.hpp declares it, under `#pragma pack(1)`.
/// unrar_sys mirrors these structs as plain `repr(C)`, which pads after each pointer and shifts
/// every later field by 4 bytes, so the time fields can't be read through its types.
#[repr(C, packed)]
#[allow(dead_code)]
struct RawOpenEx {
    arc_name: *const std::ffi::c_char,
    arc_name_w: *const WChar,
    open_mode: u32,
    open_result: u32,
    cmt_buf: *mut std::ffi::c_char,
    cmt_buf_size: u32,
    cmt_size: u32,
    cmt_state: u32,
    flags: u32,
    callback: *const std::ffi::c_void,
    user_data: isize,
    op_flags: u32,
    cmt_buf_w: *mut WChar,
    reserved: [u32; 25],
}

/// `RARHeaderDataEx` under `#pragma pack(1)`, see [`RawOpenEx`].
#[repr(C, packed)]
#[allow(dead_code)]
struct RawHeaderEx {
    arc_name: [std::ffi::c_char; 1024],
    arc_name_w: [WChar; 1024],
    file_name: [std::ffi::c_char; 1024],
    file_name_w: [WChar; 1024],
    flags: u32,
    pack_size: u32,
    pack_size_high: u32,
    unp_size: u32,
    unp_size_high: u32,
    host_os: u32,
    file_crc: u32,
    file_time: u32,
    unp_ver: u32,
    method: u32,
    file_attr: u32,
    cmt_buf: *mut std::ffi::c_char,
    cmt_buf_size: u32,
    cmt_size: u32,
    cmt_state: u32,
    dict_size: u32,
    hash_type: u32,
    hash: [std::ffi::c_char; 32],
    redir_type: u32,
    redir_name: *mut WChar,
    redir_name_size: u32,
    dir_target: u32,
    mtime_low: u32,
    mtime_high: u32,
    ctime_low: u32,
    ctime_high: u32,
    atime_low: u32,
    atime_high: u32,
    arc_name_ex: *mut WChar,
    arc_name_ex_size: u32,
    file_name_ex: *mut WChar,
    file_name_ex_size: u32,
    reserved: [u32; 982],
}

/// Full-precision entry times (FILETIME, UTC) from UnRAR's extended headers: RAR5 and RAR4
/// extended times are kept to 100 ns, plus creation/access time when the archive stores them.
/// The unrar crate only exposes the DOS time (2-second steps, local time). None when the
/// archive can't be listed this way; the DOS time stays then.
#[cfg(any(windows, target_os = "linux"))]
fn precise_times(path: &std::path::Path, pw: Option<&str>) -> Option<Vec<Times>> {
    use crate::meta::from_filetime;
    use unrar_sys as ffi;

    // Wide path on Windows; bytes on Linux, as the unrar crate passes it.
    #[cfg(windows)]
    let (name, name_w): (Option<std::ffi::CString>, Vec<u16>) = {
        use std::os::windows::ffi::OsStrExt;
        (None, path.as_os_str().encode_wide().chain(Some(0)).collect())
    };
    #[cfg(target_os = "linux")]
    let (name, name_w): (Option<std::ffi::CString>, Vec<WChar>) = {
        use std::os::unix::ffi::OsStrExt;
        (Some(std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?), Vec::new())
    };
    let cpw = match pw {
        Some(p) => Some(std::ffi::CString::new(p).ok()?),
        None => None,
    };
    // SAFETY: all-zero is a valid value for both structs (null pointers, zero counts).
    let mut open: RawOpenEx = unsafe { std::mem::zeroed() };
    open.arc_name = name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr());
    open.arc_name_w = if name_w.is_empty() { std::ptr::null() } else { name_w.as_ptr() };
    open.open_mode = ffi::RAR_OM_LIST;
    let mut h: Box<RawHeaderEx> = Box::new(unsafe { std::mem::zeroed() });
    // SAFETY: the structs match dll.hpp's packed layout; `name`, `name_w`, `cpw`, `open` and
    // `h` outlive every call; the handle is closed exactly once.
    unsafe {
        let handle = ffi::RAROpenArchiveEx(&open as *const RawOpenEx as *const ffi::OpenArchiveDataEx);
        if handle.is_null() {
            return None;
        }
        if let Some(p) = &cpw {
            ffi::RARSetPassword(handle, p.as_ptr());
        }
        let mut out = Vec::new();
        let ok = loop {
            match ffi::RARReadHeaderEx(handle, &mut *h as *mut RawHeaderEx as *const ffi::HeaderDataEx) {
                ffi::ERAR_END_ARCHIVE => break true,
                ffi::ERAR_SUCCESS => {}
                _ => break false,
            }
            let ft = |lo: u32, hi: u32| from_filetime(((hi as u64) << 32) | lo as u64);
            out.push(Times {
                modified: ft(h.mtime_low, h.mtime_high),
                accessed: ft(h.atime_low, h.atime_high),
                created: ft(h.ctime_low, h.ctime_high),
            });
            if ffi::RARProcessFile(handle, ffi::RAR_SKIP, std::ptr::null(), std::ptr::null()) != ffi::ERAR_SUCCESS {
                break false;
            }
        };
        ffi::RARCloseArchive(handle);
        ok.then_some(out)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn precise_times(_path: &std::path::Path, _pw: Option<&str>) -> Option<Vec<Times>> {
    None
}

impl RarReader {
    pub fn open(path: PathBuf, pw: Arc<PasswordCtx>) -> SResult<RarReader> {
        Self::open_inner(path, pw, false)
    }

    pub fn open_temp(path: PathBuf, pw: Arc<PasswordCtx>) -> SResult<RarReader> {
        let r = Self::open_inner(path.clone(), pw, true);
        if r.is_err() {
            let _ = std::fs::remove_file(&path);
        }
        r
    }

    fn open_inner(path: PathBuf, pw: Arc<PasswordCtx>, temp: bool) -> SResult<RarReader> {
        let (listing, header_pw) = match list_with(&path, None) {
            Ok(l) => (l, None),
            Err(e) if is_pw(&e) => {
                let mut found = None;
                for cand in pw.candidates() {
                    if let Ok(l) = list_with(&path, Some(&cand)) {
                        pw.set_found(&cand);
                        found = Some((l, Some(cand)));
                        break;
                    }
                }
                found.ok_or(SourceError::NeedsPassword)?
            }
            Err(e) => return Err(rerr(e)),
        };
        Ok(RarReader { path, pw, temp, header_pw, listing })
    }

    /// One pass with a given password. Entries in `done` are not delivered again (after a retry).
    fn pass(&self, pw: Option<&str>, want: &dyn Fn(usize) -> bool, sink: &mut Sink<'_>, done: &mut HashSet<usize>) -> Result<bool, PassError> {
        let archive = match pw {
            Some(p) => Archive::with_password(&self.path, p.as_bytes()),
            None => Archive::new(&self.path),
        };
        let mut cur = archive.open_for_processing().map_err(PassError::Rar)?;
        let mut idx = 0usize;
        loop {
            let Some(h) = cur.read_header().map_err(PassError::Rar)? else { break };
            let entry = h.entry();
            let i = idx;
            idx += 1;
            if entry.is_directory() || done.contains(&i) || !want(i) {
                cur = h.skip().map_err(PassError::Rar)?;
                continue;
            }
            let (data, next) = h.read().map_err(PassError::Rar)?;
            cur = next;
            done.insert(i);
            let info = self.listing.entries.get(i).cloned().unwrap_or(EntryInfo {
                index: i,
                name: String::new(),
                is_dir: false,
                size: data.len() as u64,
                times: Times::default(),
                encrypted: false,
            });
            match sink(&info, data).map_err(PassError::Sink)? {
                Flow::Continue => {}
                Flow::Stop => return Ok(true),
            }
        }
        Ok(true)
    }
}

enum PassError {
    Rar(UnrarError),
    Sink(SourceError),
}

impl ArchiveRead for RarReader {
    fn list(&mut self) -> SResult<Listing> {
        Ok(self.listing.clone())
    }

    fn read(&mut self, want: &dyn Fn(usize) -> bool, sink: &mut Sink<'_>) -> SResult<()> {
        let mut done = HashSet::new();
        let mut candidates: Vec<Option<String>> = Vec::new();
        if let Some(h) = &self.header_pw {
            candidates.push(Some(h.clone()));
        } else if self.listing.any_encrypted() {
            candidates.extend(self.pw.candidates().into_iter().map(Some));
        } else {
            candidates.push(None);
        }
        let mut last_pw_error = false;
        for cand in candidates {
            match self.pass(cand.as_deref(), want, sink, &mut done) {
                Ok(_) => {
                    if let Some(p) = &cand {
                        self.pw.set_found(p);
                    }
                    return Ok(());
                }
                Err(PassError::Sink(e)) => return Err(e),
                Err(PassError::Rar(e)) if is_pw(&e) => {
                    last_pw_error = true;
                    continue;
                }
                Err(PassError::Rar(e)) => return Err(rerr(e)),
            }
        }
        if last_pw_error || self.listing.any_encrypted() {
            Err(SourceError::NeedsPassword)
        } else {
            Ok(())
        }
    }
}

impl Drop for RarReader {
    fn drop(&mut self) {
        if self.temp {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};
    use std::time::{Duration, UNIX_EPOCH};

    /// Offsets as dll.hpp lays them out under `#pragma pack(1)` on 64-bit targets.
    #[test]
    fn raw_structs_match_packed_dll_hpp() {
        let w = size_of::<WChar>();
        let names = 1024 + 1024 * w + 1024 + 1024 * w;
        let cmt_buf = names + 11 * 4;
        assert_eq!(offset_of!(RawHeaderEx, cmt_buf), cmt_buf);
        let redir_name = cmt_buf + 8 + 5 * 4 + 32 + 4;
        assert_eq!(offset_of!(RawHeaderEx, redir_name), redir_name);
        assert_eq!(offset_of!(RawHeaderEx, mtime_low), redir_name + 8 + 2 * 4);
        assert_eq!(size_of::<RawHeaderEx>(), redir_name + 8 + 8 * 4 + 8 + 4 + 8 + 4 + 982 * 4);
        assert_eq!(offset_of!(RawOpenEx, cmt_buf_w), 8 + 8 + 4 + 4 + 8 + 4 * 4 + 8 + 8 + 4);
        assert_eq!(size_of::<RawOpenEx>(), 8 + 8 + 4 + 4 + 8 + 4 * 4 + 8 + 8 + 4 + 8 + 25 * 4);
    }

    #[test]
    fn implausible_precise_times_are_rejected() {
        let at = |s: u64| Some(UNIX_EPOCH + Duration::from_secs(s));
        let e = |dos: Option<std::time::SystemTime>| EntryInfo {
            index: 0,
            name: "a".into(),
            is_dir: false,
            size: 0,
            times: Times::modified_only(dos),
            encrypted: false,
        };
        let t = |m| Times { modified: m, accessed: None, created: None };
        let dos = 1_643_461_062; // 2-second DOS step: precise time may be up to 2 s later
        assert!(plausible(&[e(at(dos))], &[t(at(dos + 1))]));
        // A DST shift between the DOS (local) time and the UTC time is still plausible.
        assert!(plausible(&[e(at(dos))], &[t(at(dos + 3600))]));
        // Garbage from a wrong layout (1601) is not.
        assert!(!plausible(&[e(at(dos))], &[t(Some(UNIX_EPOCH - Duration::from_secs(11_644_473_600)))]));
        assert!(plausible(&[e(None)], &[t(at(5))]));
    }
}
