//! Which physical disk (or network server) a path lives on, so readers of different disks can
//! run side by side while readers of one disk take turns (see [`crate::disk`]).
//!
//! - Windows: the volume's disk extents (`IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS`), so two
//!   partitions of one drive are one disk and a volume spanning several disks is all of them.
//!   Mapped network drives and UNC paths: by server.
//! - Linux: the mount's source device, through device-mapper/md layers down to whole disks
//!   (`/sys/class/block`); NFS/SMB/sshfs mounts: by server; anything else by device number.

use std::path::{Component, Path, Prefix};
use std::sync::Arc;

/// The disks a path's reads touch, sorted: usually one (`disk:1`, `disk:sda`, `net:server`).
pub type DiskKey = Arc<[String]>;

/// The disks behind `path` (cached per volume / device).
pub fn disk_key(path: &Path) -> DiskKey {
    if let Some(server) = unc_server(path) {
        return key(vec![format!("net:{}", server.to_lowercase())]);
    }
    imp::disk_key(path)
}

/// Do two keys share a disk?
pub fn overlaps(a: &[String], b: &[String]) -> bool {
    a.iter().any(|x| b.contains(x))
}

/// For the log: "disk 1", "disk sda", "\\server".
pub fn describe(k: &[String]) -> String {
    let parts: Vec<String> = k
        .iter()
        .map(|s| match s.split_once(':') {
            Some(("disk", n)) => format!("disk {n}"),
            Some(("net", h)) => format!("\\\\{h}"),
            Some(("dev", n)) => format!("device {n}"),
            Some(("vol", v)) => format!("volume {v}"),
            _ => s.clone(),
        })
        .collect();
    parts.join(" + ")
}

fn key(mut v: Vec<String>) -> DiskKey {
    v.sort();
    v.dedup();
    v.into()
}

fn unc_server(path: &Path) -> Option<String> {
    match path.components().next()? {
        Component::Prefix(p) => match p.kind() {
            Prefix::UNC(server, _) | Prefix::VerbatimUNC(server, _) => Some(server.to_string_lossy().into_owned()),
            _ => None,
        },
        _ => None,
    }
}

/// Server of a network mount source: `//host/share`, `host:/export`, `user@host:path`.
#[cfg_attr(not(unix), allow(dead_code))]
fn net_host(source: &str) -> Option<String> {
    let host = if let Some(rest) = source.strip_prefix("//") {
        rest.split('/').next()?
    } else {
        let (h, _) = source.split_once(':')?;
        h.rsplit('@').next()?
    };
    (!host.is_empty() && !host.contains('/')).then(|| host.to_lowercase())
}

/// A mount from `/proc/self/mountinfo`.
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, PartialEq)]
struct Mount {
    dev: String,
    point: String,
    fstype: String,
    source: String,
}

/// The mount `path` (absolute, symlinks resolved) is on: the longest mount point containing it.
#[cfg_attr(not(unix), allow(dead_code))]
fn mount_for(mountinfo: &str, path: &str) -> Option<Mount> {
    let mut best: Option<Mount> = None;
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        let l: Vec<&str> = left.split(' ').collect();
        let r: Vec<&str> = right.split(' ').collect();
        if l.len() < 5 || r.len() < 2 {
            continue;
        }
        let point = unescape(l[4]);
        let inside = path == point || point == "/" || path.strip_prefix(point.as_str()).is_some_and(|rest| rest.starts_with('/'));
        if inside && best.as_ref().is_none_or(|b| point.len() >= b.point.len()) {
            best = Some(Mount { dev: l[2].to_string(), point, fstype: r[0].to_string(), source: unescape(r[1]) });
        }
    }
    best
}

/// mountinfo escapes space, tab, newline and backslash as octal (`\040`).
#[cfg_attr(not(unix), allow(dead_code))]
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() &&b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg_attr(not(unix), allow(dead_code))]
const NET_FS: &[&str] = &["nfs", "nfs4", "cifs", "smb3", "smbfs", "ceph", "glusterfs", "fuse.sshfs", "afs", "fuse.davfs2", "davfs"];

#[cfg(windows)]
mod imp {
    use super::{DiskKey, key, unc_server};
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
        IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const DRIVE_REMOTE: u32 = 4;

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    fn from_wide(b: &[u16]) -> String {
        let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        String::from_utf16_lossy(&b[..n])
    }

    pub fn disk_key(path: &Path) -> DiskKey {
        static CACHE: OnceLock<Mutex<HashMap<String, DiskKey>>> = OnceLock::new();
        let vol = volume_path(path);
        let cache = CACHE.get_or_init(Default::default);
        if let Some(k) = cache.lock().unwrap().get(&vol) {
            return k.clone();
        }
        let k = lookup(&vol);
        cache.lock().unwrap().insert(vol, k.clone());
        k
    }

    /// The volume mount point holding `path` ("C:\", or a mounted folder).
    fn volume_path(path: &Path) -> String {
        let w = wide(path.as_os_str());
        let mut buf = [0u16; 1024];
        if unsafe { GetVolumePathNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } != 0 {
            return from_wide(&buf).to_uppercase();
        }
        path.components().next().map(|c| c.as_os_str().to_string_lossy().to_uppercase()).unwrap_or_default()
    }

    fn lookup(vol: &str) -> DiskKey {
        let wv = wide(OsStr::new(vol));
        if unsafe { GetDriveTypeW(wv.as_ptr()) } == DRIVE_REMOTE {
            // Mapped network drive: by server.
            let local = wide(OsStr::new(vol.trim_end_matches('\\')));
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            if unsafe { WNetGetConnectionW(local.as_ptr(), buf.as_mut_ptr(), &mut len) } == 0 {
                if let Some(s) = unc_server(Path::new(&from_wide(&buf))) {
                    return key(vec![format!("net:{}", s.to_lowercase())]);
                }
            }
            return key(vec![format!("net:{}", vol.to_lowercase())]);
        }
        let mut name = [0u16; 128];
        if unsafe { GetVolumeNameForVolumeMountPointW(wv.as_ptr(), name.as_mut_ptr(), name.len() as u32) } == 0 {
            return key(vec![format!("vol:{vol}")]);
        }
        let guid = from_wide(&name);
        disks_of_volume(guid.trim_end_matches('\\')).map(key).unwrap_or_else(|| key(vec![format!("vol:{guid}")]))
    }

    /// Disk numbers holding a volume (`\\?\Volume{...}`). No access rights needed.
    fn disks_of_volume(volume: &str) -> Option<Vec<String>> {
        let dev = wide(OsStr::new(volume));
        let h = unsafe { CreateFileW(dev.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
        if h == INVALID_HANDLE_VALUE {
            return None;
        }
        // VOLUME_DISK_EXTENTS: u32 count (padded to 8), then 24-byte DISK_EXTENTs whose first
        // field is the u32 disk number.
        let mut out = [0u64; 128];
        let mut got = 0u32;
        let ok = unsafe {
            DeviceIoControl(h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, std::ptr::null(), 0, out.as_mut_ptr().cast(), size_of_val(&out) as u32, &mut got, std::ptr::null_mut())
        } != 0;
        unsafe { CloseHandle(h) };
        if !ok || got < 8 {
            return None;
        }
        let bytes: &[u8] = unsafe { std::slice::from_raw_parts(out.as_ptr().cast(), got as usize) };
        let n = u32::from_ne_bytes(bytes[0..4].try_into().ok()?) as usize;
        let disks: Vec<String> = (0..n)
            .filter_map(|i| bytes.get(8 + i * 24..12 + i * 24).map(|b| format!("disk:{}", u32::from_ne_bytes(b.try_into().unwrap()))))
            .collect();
        (!disks.is_empty()).then_some(disks)
    }
}

#[cfg(unix)]
mod imp {
    use super::{DiskKey, NET_FS, key, mount_for, net_host};
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};

    pub fn disk_key(path: &Path) -> DiskKey {
        static CACHE: OnceLock<Mutex<HashMap<u64, DiskKey>>> = OnceLock::new();
        // The nearest existing ancestor (a path may be gone or not made yet).
        let real = path.ancestors().find_map(|p| std::fs::canonicalize(p).ok()).unwrap_or_else(|| path.to_path_buf());
        let dev = std::fs::metadata(&real).map(|m| m.dev()).unwrap_or(0);
        let cache = CACHE.get_or_init(Default::default);
        if let Some(k) = cache.lock().unwrap().get(&dev) {
            return k.clone();
        }
        let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let k = match mount_for(&info, &real.to_string_lossy()) {
            Some(m) => {
                let net = NET_FS.contains(&m.fstype.as_str()) || m.source.starts_with("//");
                match net.then(|| net_host(&m.source)).flatten() {
                    Some(h) => key(vec![format!("net:{h}")]),
                    None if m.source.starts_with("/dev/") => {
                        let mut out = Vec::new();
                        if let Some(name) = std::fs::canonicalize(&m.source).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())) {
                            disks_of(&name, 0, &mut out);
                        }
                        if out.is_empty() { key(vec![format!("dev:{}", m.dev)]) } else { key(out) }
                    }
                    None => key(vec![format!("dev:{}", m.dev)]),
                }
            }
            None => key(vec![format!("dev:{dev}")]),
        };
        cache.lock().unwrap().insert(dev, k.clone());
        k
    }

    /// Whole disks under a block device: through dm/md "slaves", and from a partition to its disk.
    fn disks_of(name: &str, depth: u32, out: &mut Vec<String>) {
        let sys = Path::new("/sys/class/block").join(name);
        if depth < 8 {
            if let Ok(rd) = std::fs::read_dir(sys.join("slaves")) {
                let slaves: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
                if !slaves.is_empty() {
                    for s in slaves {
                        disks_of(&s, depth + 1, out);
                    }
                    return;
                }
            }
        }
        if sys.join("partition").exists() {
            if let Some(disk) = std::fs::canonicalize(&sys).ok().and_then(|p| p.parent().and_then(|d| d.file_name()).map(|d| d.to_string_lossy().into_owned())) {
                out.push(format!("disk:{disk}"));
                return;
            }
        }
        out.push(format!("disk:{name}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_and_network_sources() {
        let info = "\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
40 22 8:17 / /mnt/data rw,relatime shared:2 - xfs /dev/sdb1 rw
41 22 0:50 / /mnt/my\\040nas rw,relatime shared:3 - cifs //NAS/share rw
42 22 0:51 / /mnt/nfs rw shared:4 - nfs4 server.lan:/export rw
43 22 0:52 / /mnt/ssh rw shared:5 - fuse.sshfs me@box:/home rw";
        let m = mount_for(info, "/mnt/data/x/y.zip").unwrap();
        assert_eq!((m.point.as_str(), m.source.as_str()), ("/mnt/data", "/dev/sdb1"));
        // Not fooled by a shared prefix.
        assert_eq!(mount_for(info, "/mnt/database/a").unwrap().point, "/");
        assert_eq!(mount_for(info, "/mnt/my nas/a").unwrap().source, "//NAS/share");
        assert_eq!(net_host("//NAS/share").as_deref(), Some("nas"));
        assert_eq!(net_host("server.lan:/export").as_deref(), Some("server.lan"));
        assert_eq!(net_host("me@box:/home").as_deref(), Some("box"));
        assert_eq!(net_host("/dev/sda1"), None);
        assert!(overlaps(&["disk:1".into(), "disk:2".into()], &["disk:2".into()]));
        assert!(!overlaps(&["disk:1".into()], &["net:nas".into()]));
        assert_eq!(describe(&["disk:1".into(), "net:nas".into()]), "disk 1 + \\\\nas");
    }

    #[test]
    fn same_folder_same_disk() {
        let d = std::env::temp_dir();
        let a = disk_key(&d.join("a.zip"));
        assert_eq!(a, disk_key(&d.join("sub").join("b.zip")));
        assert!(!a.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn unc_paths_go_by_server() {
        assert_eq!(&*disk_key(Path::new(r"\\NAS\share\a.zip")), &["net:nas".to_string()]);
        assert_eq!(disk_key(Path::new(r"\\nas\other\b")), disk_key(Path::new(r"\\NAS\share\a.zip")));
    }
}
