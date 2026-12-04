//! 7z / CB7 reader (pure Rust). Single pass over each block, efficient for solid archives.

use std::collections::HashMap;
use std::sync::Arc;

use sevenz_rust2::{Archive, ArchiveEntry, ArchiveReader, EntryDecision, Error as SzError, Password};

use super::{ArchiveInput, ArchiveRead, EntryInfo, Flow, Listing, SResult, Sink, SourceError, open_input};
use crate::meta::{Times, from_filetime};
use crate::passwords::PasswordCtx;

pub struct SevenZReader {
    input: ArchiveInput,
    pw: Arc<PasswordCtx>,
    archive: Archive,
    /// Password needed for the header (encrypted file names), if any.
    header_pw: Option<String>,
    listing: Listing,
}

fn is_pw_error(e: &SzError) -> bool {
    matches!(e, SzError::PasswordRequired | SzError::MaybeBadPassword(_) | SzError::ChecksumVerificationFailed)
        || e.to_string().to_lowercase().contains("password")
}

fn szerr(e: SzError) -> SourceError {
    match e {
        SzError::UnsupportedCompressionMethod(m) => SourceError::Unsupported(format!("7z method {m}")),
        e if is_pw_error(&e) => SourceError::NeedsPassword,
        e => SourceError::Other(format!("7z: {e}")),
    }
}

fn nt(t: sevenz_rust2::NtTime) -> Option<std::time::SystemTime> {
    from_filetime(u64::from(t))
}

impl SevenZReader {
    pub fn open(input: ArchiveInput, pw: Arc<PasswordCtx>) -> SResult<SevenZReader> {
        let mut src = open_input(&input)?;
        let (archive, header_pw) = match Archive::read(&mut src, &Password::empty()) {
            Ok(a) => (a, None),
            Err(e) if is_pw_error(&e) => {
                let mut found = None;
                for cand in pw.candidates() {
                    let mut src = open_input(&input)?;
                    if let Ok(a) = Archive::read(&mut src, &Password::from(cand.as_str())) {
                        pw.set_found(&cand);
                        found = Some((a, Some(cand)));
                        break;
                    }
                }
                found.ok_or(SourceError::NeedsPassword)?
            }
            Err(e) => return Err(szerr(e)),
        };
        let entries = archive
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.is_anti_item())
            .map(|(i, f)| EntryInfo {
                index: i,
                name: f.name().replace('\\', "/"),
                is_dir: f.is_directory(),
                size: f.size(),
                times: Times {
                    modified: if f.has_last_modified_date { nt(f.last_modified_date()) } else { None },
                    accessed: if f.has_access_date { nt(f.access_date()) } else { None },
                    created: if f.has_creation_date { nt(f.creation_date()) } else { None },
                },
                encrypted: archive.is_file_encrypted(i),
            })
            .collect();
        let solid = archive.is_solid;
        Ok(SevenZReader { input, pw, archive, header_pw, listing: Listing { entries, solid } })
    }

    /// Find the data password by decoding the smallest encrypted file.
    fn data_password(&self) -> SResult<Password> {
        if let Some(h) = &self.header_pw {
            return Ok(Password::from(h.as_str()));
        }
        let Some(probe) = self.listing.entries.iter().filter(|e| e.encrypted && !e.is_dir && e.size > 0).min_by_key(|e| e.size).map(|e| e.index)
        else {
            return Ok(Password::empty());
        };
        for cand in self.pw.candidates() {
            let src = open_input(&self.input)?;
            let mut r = ArchiveReader::from_archive(self.archive.clone(), src, Password::from(cand.as_str()));
            let base = self.archive.files.as_ptr() as usize;
            let mut ok = false;
            let res = r.for_each_entries_with_decision(|entry, rd| {
                let idx = (entry as *const ArchiveEntry as usize).wrapping_sub(base) / std::mem::size_of::<ArchiveEntry>();
                if idx == probe {
                    let mut v = Vec::new();
                    rd.read_to_end(&mut v)?;
                    ok = true;
                    return Ok(EntryDecision::Stop);
                }
                Ok(EntryDecision::SkipBlock)
            });
            if res.is_ok() && ok {
                self.pw.set_found(&cand);
                return Ok(Password::from(cand.as_str()));
            }
        }
        Err(SourceError::NeedsPassword)
    }
}

impl ArchiveRead for SevenZReader {
    fn list(&mut self) -> SResult<Listing> {
        Ok(self.listing.clone())
    }

    fn read(&mut self, want: &dyn Fn(usize) -> bool, sink: &mut Sink<'_>) -> SResult<()> {
        let password = if self.listing.any_encrypted() { self.data_password()? } else { Password::empty() };
        let files = &self.archive.files;
        let n = files.len();
        // Highest wanted index per block: once past it, the rest of the block can be skipped.
        let block_of = &self.archive.stream_map.file_block_index;
        let mut last_wanted: HashMap<usize, usize> = HashMap::new();
        for i in 0..n {
            if let Some(b) = block_of.get(i).copied().flatten() {
                if !files[i].is_directory() && want(i) {
                    last_wanted.insert(b, i);
                }
            }
        }
        let by_name: HashMap<&str, usize> = files.iter().enumerate().map(|(i, f)| (f.name(), i)).collect();
        let base = files.as_ptr() as usize;
        let size = std::mem::size_of::<ArchiveEntry>();
        let entries = &self.listing.entries;
        let pos: HashMap<usize, usize> = entries.iter().enumerate().map(|(p, e)| (e.index, p)).collect();
        let index_of = |e: &ArchiveEntry| -> Option<usize> {
            let p = e as *const ArchiveEntry as usize;
            if p >= base && (p - base) % size == 0 && (p - base) / size < n {
                Some((p - base) / size)
            } else {
                by_name.get(e.name()).copied()
            }
        };
        let src = open_input(&self.input)?;
        let mut r = ArchiveReader::from_archive(self.archive.clone(), src, password);
        let mut sink_err: Option<SourceError> = None;
        let res = r.for_each_entries_with_decision(|entry, rd| {
            let Some(idx) = index_of(entry) else { return Ok(EntryDecision::Continue) };
            if entry.is_directory() || !want(idx) {
                let block = block_of.get(idx).copied().flatten();
                return Ok(match block.and_then(|b| last_wanted.get(&b)) {
                    Some(&last) if last > idx => EntryDecision::Continue,
                    _ if block.is_none() => EntryDecision::Continue,
                    _ => EntryDecision::SkipBlock,
                });
            }
            let mut v = Vec::with_capacity((entry.size() as usize).min(1 << 30));
            rd.read_to_end(&mut v)?;
            let info = pos.get(&idx).map(|&p| entries[p].clone()).unwrap_or(EntryInfo {
                index: idx,
                name: entry.name().to_string(),
                is_dir: false,
                size: v.len() as u64,
                times: Times::default(),
                encrypted: false,
            });
            match sink(&info, v) {
                Ok(Flow::Continue) => Ok(EntryDecision::Continue),
                Ok(Flow::Stop) => Ok(EntryDecision::Stop),
                Err(e) => {
                    sink_err = Some(e);
                    Ok(EntryDecision::Stop)
                }
            }
        });
        if let Some(e) = sink_err {
            return Err(e);
        }
        res.map_err(szerr)
    }
}
