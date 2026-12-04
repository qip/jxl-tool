//! Fallback reader: `bsdtar -cf - --format pax @archive` converts any archive libarchive can read
//! into a tar stream on stdout, which is parsed in memory.
//!
//! Passwords: bsdtar's `--passphrase` is unusable here. In `-c @archive` mode libarchive 3.7–3.8
//! hands it to the writer and aborts ("PROGRAMMER ERROR … archive_read_add_passphrase"). Without
//! it, bsdtar asks through readpassphrase(). That reads /dev/tty, or stdin when there is no
//! terminal, so on Unix bsdtar runs in its own session (never prompts on the user's terminal) and
//! the password goes to stdin. On Windows tar.exe only reads a password from a console, so
//! encrypted archives that need this fallback can't be opened there.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;

use super::tar::walk_tar;
use super::{ArchiveRead, Flow, Listing, SResult, Sink, SourceError};
use crate::passwords::PasswordCtx;

pub struct BsdtarReader {
    exe: PathBuf,
    path: PathBuf,
    pw: Arc<PasswordCtx>,
    listing: Option<Listing>,
    /// The password `list()` needed for this archive, if any.
    pass: Option<String>,
}

impl BsdtarReader {
    pub fn new(exe: PathBuf, path: PathBuf, pw: Arc<PasswordCtx>) -> BsdtarReader {
        BsdtarReader { exe, path, pw, listing: None, pass: None }
    }

    fn run(&self, pw: Option<&str>, want: &dyn Fn(usize) -> bool, sink: &mut dyn FnMut(super::EntryInfo, Option<Vec<u8>>) -> SResult<Flow>) -> SResult<()> {
        let mut cmd = Command::new(&self.exe);
        cmd.arg("-cf").arg("-").arg("--format").arg("pax").arg(format!("@{}", self.path.display()));
        cmd.stdin(if pw.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW: no console, so a password prompt fails instead of waiting.
            cmd.creation_flags(0x0800_0000);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // New session without a controlling terminal: readpassphrase() can't open /dev/tty
            // and reads stdin instead of prompting the user.
            // SAFETY: setsid is async-signal-safe and touches no memory of the parent.
            #[cfg(target_os = "linux")]
            let parent = std::process::id() as libc::pid_t;
            unsafe {
                cmd.pre_exec(move || {
                    libc::setsid();
                    // Killed with the tool (this thread waits for bsdtar below).
                    #[cfg(target_os = "linux")]
                    crate::process::die_with_parent(parent);
                    Ok(())
                });
            }
        }
        let mut child = cmd.spawn().map_err(|e| SourceError::Other(format!("bsdtar: {e}")))?;
        if let (Some(p), Some(mut stdin)) = (pw, child.stdin.take()) {
            // Tiny write, fits the pipe buffer; bsdtar may never read it (archive not encrypted).
            let _ = stdin.write_all(format!("{p}\n").as_bytes());
        }
        let mut stdout = child.stdout.take().expect("piped");
        let mut stderr = child.stderr.take().expect("piped");
        let err_t = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut stderr, &mut s);
            s
        });

        // `stopped`: the sink asked to stop or failed, so bsdtar is cut off on purpose and its
        // exit status ("Write error" on the closed pipe) means nothing.
        let mut stopped = false;
        let res = walk_tar(&mut stdout, want, &mut |info, data| {
            let r = sink(info, data);
            if !matches!(r, Ok(Flow::Continue)) {
                stopped = true;
            }
            r
        });
        if stopped {
            let _ = child.kill();
        } else {
            // The tar parser stops at the end-of-archive marker; read bsdtar's block padding
            // too, or it fails writing to a closed pipe.
            let _ = std::io::copy(&mut stdout, &mut std::io::sink());
        }
        drop(stdout);
        let status = child.wait().map_err(|e| SourceError::Other(format!("bsdtar: {e}")))?;
        let err = err_t.join().unwrap_or_default();
        if stopped || status.success() {
            return res;
        }
        Err(classify(&err))
    }
}

/// Map a failed bsdtar run's stderr to an error. Password prompts and failures mention the
/// passphrase ("Enter passphrase:", "Incorrect passphrase", "Couldn't read passphrase").
fn classify(stderr: &str) -> SourceError {
    let low = stderr.to_lowercase();
    if low.contains("passphrase") || low.contains("password") || low.contains("encrypt") {
        if cfg!(windows) {
            return SourceError::Other(
                "encrypted archive that only bsdtar can read; Windows tar.exe can't take a password from jxl-tool".into(),
            );
        }
        return SourceError::NeedsPassword;
    }
    // Keep the message short: the prompt loop alone can be thousands of lines.
    let msg: Vec<&str> = stderr
        .lines()
        .map(|l| {
            let l = l.trim();
            ["bsdtar: ", "tar.exe: ", "tar: "].iter().find_map(|p| l.strip_prefix(p)).unwrap_or(l)
        })
        .filter(|l| !l.is_empty())
        .take(3)
        .collect();
    SourceError::Other(format!("bsdtar: {}", msg.join("; ")))
}

impl ArchiveRead for BsdtarReader {
    fn list(&mut self) -> SResult<Listing> {
        if let Some(l) = &self.listing {
            return Ok(l.clone());
        }
        let mut entries = Vec::new();
        let attempt = |pw: Option<&str>, entries: &mut Vec<super::EntryInfo>| {
            entries.clear();
            self.run(pw, &|_| false, &mut |info, _| {
                entries.push(info);
                Ok(Flow::Continue)
            })
        };
        let mut pass = None;
        match attempt(None, &mut entries) {
            Ok(()) => {}
            Err(SourceError::NeedsPassword) => {
                for c in self.pw.candidates() {
                    if attempt(Some(&c), &mut entries).is_ok() {
                        self.pw.set_found(&c);
                        pass = Some(c);
                        break;
                    }
                }
                if pass.is_none() {
                    return Err(SourceError::NeedsPassword);
                }
            }
            Err(e) => return Err(e),
        }
        let l = Listing { entries, solid: true };
        self.listing = Some(l.clone());
        self.pass = pass;
        Ok(l)
    }

    fn read(&mut self, want: &dyn Fn(usize) -> bool, sink: &mut Sink<'_>) -> SResult<()> {
        // Only an archive that needed a password gets one; without a listing fall back to the
        // job's remembered password (harmless on stdin when the archive isn't encrypted).
        let pw = if self.listing.is_some() { self.pass.clone() } else { self.pw.found() };
        self.run(pw.as_deref(), want, &mut |info, data| match data {
            Some(d) => sink(&info, d),
            None => Ok(Flow::Continue),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_bsdtar_errors() {
        let prompt = "Enter passphrase:".repeat(50) + "bsdtar: (null)\n";
        let e = classify(&prompt);
        if cfg!(windows) {
            assert!(matches!(e, SourceError::Other(_)));
        } else {
            assert!(matches!(e, SourceError::NeedsPassword));
        }
        match classify("bsdtar: Error opening archive: Unrecognized archive format\n\n") {
            SourceError::Other(m) => assert_eq!(m, "bsdtar: Error opening archive: Unrecognized archive format"),
            _ => panic!("not a password error"),
        }
    }
}
