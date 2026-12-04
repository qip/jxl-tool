//! Archive password list: storage (DPAPI on Windows, 0600 file elsewhere) and trial context.

use std::path::PathBuf;

use anyhow::{Context, Result};
use base64::Engine as _;
use parking_lot::Mutex;

pub fn store_path() -> PathBuf {
    crate::config::config_dir().join("passwords.dat")
}

/// Load the saved password list (empty when none or unreadable).
pub fn load() -> Vec<String> {
    load_inner().unwrap_or_default()
}

fn load_inner() -> Result<Vec<String>> {
    let text = std::fs::read_to_string(store_path())?;
    let blob = base64::engine::general_purpose::STANDARD.decode(text.trim())?;
    let plain = unprotect(&blob)?;
    Ok(serde_json::from_slice(&plain)?)
}

pub fn save(list: &[String]) -> Result<()> {
    let path = store_path();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let plain = serde_json::to_vec(list)?;
    let blob = protect(&plain)?;
    let text = base64::engine::general_purpose::STANDARD.encode(blob);
    let tmp = path.with_extension("dat.tmp~");
    std::fs::write(&tmp, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, &path).context("saving passwords")?;
    Ok(())
}

#[cfg(windows)]
fn protect(data: &[u8]) -> Result<Vec<u8>> {
    dpapi(data, true)
}

#[cfg(windows)]
fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
    dpapi(data, false)
}

#[cfg(windows)]
fn dpapi(data: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData};
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    let ok = unsafe {
        if encrypt {
            CryptProtectData(&input, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        } else {
            CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        }
    };
    if ok == 0 {
        anyhow::bail!("DPAPI failed: {}", std::io::Error::last_os_error());
    }
    let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec() };
    unsafe {
        LocalFree(out.pbData as _);
    }
    Ok(v)
}

#[cfg(not(windows))]
fn protect(data: &[u8]) -> Result<Vec<u8>> {
    // The file is created with mode 0600; there is no OS-level secret store dependency.
    Ok(data.to_vec())
}

#[cfg(not(windows))]
fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
    Ok(data.to_vec())
}

/// Passwords to try for one archive (job-specific first, then the saved list), remembering the
/// one that worked so nested archives and later reads try it first.
#[derive(Default)]
pub struct PasswordCtx {
    list: Vec<String>,
    found: Mutex<Option<String>>,
}

impl PasswordCtx {
    pub fn new(job: &[String], saved: &[String]) -> PasswordCtx {
        let mut list: Vec<String> = Vec::new();
        for p in job.iter().chain(saved.iter()) {
            if !p.is_empty() && !list.contains(p) {
                list.push(p.clone());
            }
        }
        PasswordCtx { list, found: Mutex::new(None) }
    }

    /// Candidates in trial order: the last password that worked, then the rest.
    pub fn candidates(&self) -> Vec<String> {
        let mut v = Vec::with_capacity(self.list.len() + 1);
        if let Some(f) = self.found.lock().clone() {
            v.push(f);
        }
        for p in &self.list {
            if !v.contains(p) {
                v.push(p.clone());
            }
        }
        v
    }

    pub fn found(&self) -> Option<String> {
        self.found.lock().clone()
    }

    pub fn set_found(&self, p: &str) {
        *self.found.lock() = Some(p.to_string());
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

/// Mask a password for display.
/// Fully masked (no characters shown); only the length is visible. Use "reveal" to see values.
pub fn mask(p: &str) -> String {
    "*".repeat(p.chars().count())
}

#[cfg(test)]
mod tests {
    #[test]
    fn mask_hides_every_character() {
        assert_eq!(super::mask("secret3"), "*******");
        assert_eq!(super::mask("日本"), "**");
        assert_eq!(super::mask(""), "");
    }

    use super::*;

    #[test]
    fn order() {
        let c = PasswordCtx::new(&["job".into()], &["a".into(), "job".into(), "b".into()]);
        assert_eq!(c.candidates(), vec!["job", "a", "b"]);
        c.set_found("b");
        assert_eq!(c.candidates(), vec!["b", "job", "a"]);
    }

    #[test]
    fn protect_roundtrip() {
        let p = protect(b"secret").unwrap();
        assert_eq!(unprotect(&p).unwrap(), b"secret");
    }
}
