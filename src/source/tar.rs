//! TAR / TAR.GZ reader (streaming).

use std::io::Read;

use super::{ArchiveInput, ArchiveRead, EntryInfo, Flow, Listing, SResult, Sink, SourceError, open_input};
use crate::meta::{Times, from_unix};

pub struct TarReader {
    input: ArchiveInput,
    gz: bool,
    listing: Option<Listing>,
}

impl TarReader {
    pub fn new(input: ArchiveInput, gz: bool) -> TarReader {
        TarReader { input, gz, listing: None }
    }

    fn stream(&self) -> SResult<Box<dyn Read + Send>> {
        let r = open_input(&self.input)?;
        Ok(if self.gz { Box::new(flate2::read::MultiGzDecoder::new(r)) } else { Box::new(r) })
    }
}

/// Walk a tar stream; `want(index)` decides whose contents are read.
pub fn walk_tar<R: Read>(
    reader: R,
    want: &dyn Fn(usize) -> bool,
    sink: &mut dyn FnMut(EntryInfo, Option<Vec<u8>>) -> SResult<Flow>,
) -> SResult<()> {
    let mut ar = tar::Archive::new(reader);
    let entries = ar.entries().map_err(|e| SourceError::Other(format!("tar: {e}")))?;
    let mut index = 0usize;
    for e in entries {
        let mut e = e.map_err(|e| SourceError::Other(format!("tar: {e}")))?;
        let ty = e.header().entry_type();
        if !(ty.is_file() || ty.is_dir()) {
            continue;
        }
        let name = String::from_utf8_lossy(&e.path_bytes()).replace('\\', "/");
        let mtime = e.header().mtime().ok().and_then(|s| from_unix(s as i64));
        let info = EntryInfo {
            index,
            name,
            is_dir: ty.is_dir(),
            size: e.size(),
            times: Times::modified_only(mtime),
            encrypted: false,
        };
        let i = index;
        index += 1;
        let data = if !info.is_dir && want(i) {
            let mut v = Vec::with_capacity((info.size as usize).min(1 << 30));
            e.read_to_end(&mut v).map_err(|e| SourceError::Other(format!("tar: {e}")))?;
            Some(v)
        } else {
            None
        };
        if let Flow::Stop = sink(info, data)? {
            break;
        }
    }
    Ok(())
}

impl ArchiveRead for TarReader {
    fn list(&mut self) -> SResult<Listing> {
        if let Some(l) = &self.listing {
            return Ok(l.clone());
        }
        let mut entries = Vec::new();
        walk_tar(self.stream()?, &|_| false, &mut |info, _| {
            entries.push(info);
            Ok(Flow::Continue)
        })?;
        let l = Listing { entries, solid: self.gz };
        self.listing = Some(l.clone());
        Ok(l)
    }

    fn read(&mut self, want: &dyn Fn(usize) -> bool, sink: &mut Sink<'_>) -> SResult<()> {
        walk_tar(self.stream()?, want, &mut |info, data| match data {
            Some(d) => sink(&info, d),
            None => Ok(Flow::Continue),
        })
    }
}
