//! Archive readers. All of them deliver entry contents as in-memory buffers.

use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::formats::ArchiveKind;
use crate::meta::Times;
use crate::passwords::PasswordCtx;

pub mod bsdtar;
#[cfg(feature = "rar")]
pub mod rar;
pub mod sevenz;
pub mod tar;
pub mod zip;
mod zipsalvage;

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("password required (none of the known passwords worked)")]
    NeedsPassword,
    #[error("unsupported archive: {0}")]
    Unsupported(String),
    #[error("canceled")]
    Canceled,
    #[error("{0}")]
    Other(String),
}

impl From<std::io::Error> for SourceError {
    fn from(e: std::io::Error) -> Self {
        SourceError::Other(e.to_string())
    }
}

pub type SResult<T> = Result<T, SourceError>;

#[derive(Clone, Debug)]
pub struct EntryInfo {
    /// Position in archive order.
    pub index: usize,
    /// Decoded name, `/`-separated, as stored in the archive.
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub times: Times,
    pub encrypted: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Listing {
    pub entries: Vec<EntryInfo>,
    pub solid: bool,
}

impl Listing {
    pub fn file_count(&self) -> usize {
        self.entries.iter().filter(|e| !e.is_dir).count()
    }
    pub fn any_encrypted(&self) -> bool {
        self.entries.iter().any(|e| e.encrypted)
    }
}

pub enum Flow {
    Continue,
    Stop,
}

/// Callback receiving (entry, bytes).
pub type Sink<'a> = dyn FnMut(&EntryInfo, Vec<u8>) -> SResult<Flow> + 'a;

pub trait ArchiveRead: Send {
    fn list(&mut self) -> SResult<Listing>;
    /// Stream entries in archive order; `want(index)` selects which files are delivered.
    fn read(&mut self, want: &dyn Fn(usize) -> bool, sink: &mut Sink<'_>) -> SResult<()>;
    /// Entries `read` left out because they couldn't be read (damaged data, e.g. a CRC error)
    /// while the rest of the archive could, with the reason. Readers that can't go past a bad
    /// entry (solid or streamed formats) fail the whole `read` instead.
    fn take_bad_entries(&mut self) -> Vec<(EntryInfo, String)> {
        Vec::new()
    }
    /// The archive is damaged but was opened another way (a zip without its central directory,
    /// read from its local headers): what happened. Its entries can be read; some may fail.
    fn damage(&self) -> Option<String> {
        None
    }
}

/// Where an archive comes from.
#[derive(Clone)]
pub enum ArchiveInput {
    Path(PathBuf),
    Memory(Arc<Vec<u8>>),
}

impl ArchiveInput {
    pub fn describe(&self) -> String {
        match self {
            ArchiveInput::Path(p) => p.display().to_string(),
            ArchiveInput::Memory(b) => format!("<in-memory archive, {} bytes>", b.len()),
        }
    }
}

pub trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

pub fn open_input(input: &ArchiveInput) -> SResult<Box<dyn ReadSeek>> {
    Ok(match input {
        ArchiveInput::Path(p) => Box::new(std::io::BufReader::with_capacity(1 << 16, crate::ioprio::open(p)?)),
        ArchiveInput::Memory(b) => Box::new(std::io::Cursor::new(SharedBytes(b.clone()))),
    })
}

/// `Arc<Vec<u8>>` usable with `Cursor`.
#[derive(Clone)]
pub struct SharedBytes(pub Arc<Vec<u8>>);
impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

pub struct OpenOptions<'a> {
    pub passwords: Arc<PasswordCtx>,
    pub zip_encoding: &'a str,
    pub bsdtar: Option<&'a Path>,
    /// Linux: allow nested RAR through a tmpfs file.
    pub rar_tmpfs: bool,
}

/// Open an archive with the best reader for its kind.
pub fn open(kind: ArchiveKind, input: ArchiveInput, opts: &OpenOptions<'_>) -> SResult<Box<dyn ArchiveRead>> {
    match kind {
        ArchiveKind::Zip => Ok(Box::new(zip::ZipReader::open(input, opts.passwords.clone(), opts.zip_encoding)?)),
        ArchiveKind::SevenZ => Ok(Box::new(sevenz::SevenZReader::open(input, opts.passwords.clone())?)),
        ArchiveKind::Tar => Ok(Box::new(tar::TarReader::new(input, false))),
        ArchiveKind::TarGz => Ok(Box::new(tar::TarReader::new(input, true))),
        ArchiveKind::TarOther => open_bsdtar(input, opts),
        ArchiveKind::Rar => open_rar(input, opts),
    }
}

fn open_bsdtar(input: ArchiveInput, opts: &OpenOptions<'_>) -> SResult<Box<dyn ArchiveRead>> {
    let Some(bsd) = opts.bsdtar else {
        return Err(SourceError::Unsupported("bsdtar is needed for this archive type but was not found".into()));
    };
    match input {
        ArchiveInput::Path(p) => Ok(Box::new(bsdtar::BsdtarReader::new(bsd.to_path_buf(), p, opts.passwords.clone()))),
        ArchiveInput::Memory(_) => Err(SourceError::Unsupported("this archive type can't be read from memory".into())),
    }
}

#[cfg(feature = "rar")]
fn open_rar(input: ArchiveInput, opts: &OpenOptions<'_>) -> SResult<Box<dyn ArchiveRead>> {
    match input {
        ArchiveInput::Path(p) => Ok(Box::new(rar::RarReader::open(p, opts.passwords.clone())?)),
        ArchiveInput::Memory(bytes) => {
            if cfg!(target_os = "linux") && opts.rar_tmpfs && Path::new("/dev/shm").is_dir() {
                let p = PathBuf::from(format!("/dev/shm/jxl-tool-{}-{:08x}.rar", std::process::id(), rand::random::<u32>()));
                std::fs::write(&p, bytes.as_slice())?;
                Ok(Box::new(rar::RarReader::open_temp(p, opts.passwords.clone())?))
            } else {
                Err(SourceError::Unsupported("nested RAR archives can't be opened from memory".into()))
            }
        }
    }
}

#[cfg(not(feature = "rar"))]
fn open_rar(input: ArchiveInput, opts: &OpenOptions<'_>) -> SResult<Box<dyn ArchiveRead>> {
    open_bsdtar(input, opts)
}

/// Smart output root: when every entry lives under one top-level folder, return that folder name.
pub fn single_root(listing: &Listing) -> Option<String> {
    let mut root: Option<&str> = None;
    let mut has_nested = false;
    for e in &listing.entries {
        let name = e.name.trim_start_matches(['/', '\\']);
        let mut parts = name.splitn(2, ['/', '\\']);
        let first = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("");
        if first.is_empty() {
            continue;
        }
        if rest.is_empty() && !e.is_dir {
            return None; // a file at the top level
        }
        if !rest.is_empty() {
            has_nested = true;
        }
        match root {
            None => root = Some(first),
            Some(r) if r == first => {}
            Some(_) => return None,
        }
    }
    if has_nested { root.map(|s| s.to_string()) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(name: &str, dir: bool) -> EntryInfo {
        EntryInfo { index: 0, name: name.into(), is_dir: dir, size: 0, times: Times::default(), encrypted: false }
    }

    #[test]
    fn roots() {
        let l = Listing { entries: vec![e("A/", true), e("A/1.png", false), e("A/b/2.png", false)], solid: false };
        assert_eq!(single_root(&l).as_deref(), Some("A"));
        let l = Listing { entries: vec![e("A/1.png", false), e("x.png", false)], solid: false };
        assert_eq!(single_root(&l), None);
        let l = Listing { entries: vec![e("A/1.png", false), e("B/2.png", false)], solid: false };
        assert_eq!(single_root(&l), None);
        let l = Listing { entries: vec![e("A/", true)], solid: false };
        assert_eq!(single_root(&l), None);
    }
}
