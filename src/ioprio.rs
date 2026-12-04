//! Disk I/O priority of the tool's own file I/O (sources read into memory, outputs written), set
//! per thread with [`set_thread`].
//!
//! - Linux: the thread's I/O class (`ioprio_set`), which child processes it starts inherit
//!   (bsdtar). Honored by the BFQ scheduler (the usual one for hard disks); `none`/`mq-deadline`
//!   ignore it.
//! - Windows: a priority hint on each file the tool opens ([`open`], [`apply`]). UnRAR and bsdtar
//!   open their files themselves and read them at normal priority.

use std::cell::Cell;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use crate::config::IoPriority;

thread_local! {
    static LEVEL: Cell<IoPriority> = const { Cell::new(IoPriority::Normal) };
}

/// Use `p` for this thread's file I/O from now on.
pub fn set_thread(p: IoPriority) {
    if LEVEL.with(|l| l.replace(p)) == p {
        return;
    }
    #[cfg(target_os = "linux")]
    linux::set(p);
}

/// This thread's I/O priority.
pub fn current() -> IoPriority {
    LEVEL.with(|l| l.get())
}

/// Give an open file this thread's I/O priority (Windows; on Linux the thread's class applies).
/// False if the system refused.
pub fn apply(f: &File) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{FILE_IO_PRIORITY_HINT_INFO, FileIoPriorityHintInfo, IoPriorityHintLow, IoPriorityHintVeryLow, SetFileInformationByHandle};
        let hint = match current() {
            IoPriority::Normal => return true,
            IoPriority::Low => IoPriorityHintLow,
            IoPriority::VeryLow => IoPriorityHintVeryLow,
        };
        // The system wants this buffer 8-byte aligned (ERROR_NOACCESS otherwise).
        #[repr(C, align(8))]
        struct Aligned(FILE_IO_PRIORITY_HINT_INFO);
        let info = Aligned(FILE_IO_PRIORITY_HINT_INFO { PriorityHint: hint });
        // SAFETY: a valid open handle and a correctly sized, aligned FILE_IO_PRIORITY_HINT_INFO.
        unsafe { SetFileInformationByHandle(f.as_raw_handle() as _, FileIoPriorityHintInfo, &info.0 as *const _ as *const _, size_of::<FILE_IO_PRIORITY_HINT_INFO>() as u32) != 0 }
    }
    #[cfg(not(windows))]
    {
        let _ = f;
        true
    }
}

/// `File::open` at this thread's I/O priority.
pub fn open(path: &Path) -> io::Result<File> {
    let f = File::open(path)?;
    apply(&f);
    Ok(f)
}

/// `std::fs::read` at this thread's I/O priority.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    let mut f = open(path)?;
    let mut v = Vec::with_capacity(f.metadata().map(|m| m.len() as usize).unwrap_or(0));
    f.read_to_end(&mut v)?;
    Ok(v)
}

#[cfg(target_os = "linux")]
mod linux {
    use crate::config::IoPriority;

    /// `IOPRIO_WHO_PROCESS`: with id 0, the calling thread.
    const WHO_PROCESS: libc::c_long = 1;
    const CLASS_SHIFT: libc::c_long = 13;
    const CLASS_BE: libc::c_long = 2;
    const CLASS_IDLE: libc::c_long = 3;

    pub fn value(p: IoPriority) -> libc::c_long {
        match p {
            // IOPRIO_CLASS_NONE: follows the CPU nice value, as if never set.
            IoPriority::Normal => 0,
            // Best effort, lowest of its 8 levels.
            IoPriority::Low => (CLASS_BE << CLASS_SHIFT) | 7,
            IoPriority::VeryLow => CLASS_IDLE << CLASS_SHIFT,
        }
    }

    pub fn set(p: IoPriority) {
        // SAFETY: plain syscall with integer arguments.
        unsafe { libc::syscall(libc::SYS_ioprio_set, WHO_PROCESS, 0 as libc::c_long, value(p)) };
    }

    #[cfg(test)]
    pub fn get() -> libc::c_long {
        // SAFETY: plain syscall with integer arguments.
        unsafe { libc::syscall(libc::SYS_ioprio_get, WHO_PROCESS, 0 as libc::c_long) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowered_io_priority_is_applied() {
        let dir = std::env::temp_dir().join(format!("jxl-ioprio-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.bin");
        std::fs::write(&p, b"0123456789").unwrap();
        std::thread::spawn(move || {
            for level in [IoPriority::Low, IoPriority::VeryLow, IoPriority::Normal] {
                set_thread(level);
                assert_eq!(current(), level);
                #[cfg(target_os = "linux")]
                if level != IoPriority::Normal {
                    assert_eq!(linux::get(), linux::value(level));
                }
                let f = File::open(&p).unwrap();
                assert!(apply(&f), "hint refused for {level:?}: {}", io::Error::last_os_error());
                assert_eq!(read(&p).unwrap(), b"0123456789");
            }
        })
        .join()
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
