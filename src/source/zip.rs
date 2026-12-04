//! ZIP / CBZ reader: random access, name encoding detection, NTFS/extended timestamps, passwords.

use std::io::Read;
use std::sync::Arc;

use zip::ZipArchive;
use zip::extra_fields::ExtraField;
use zip::result::ZipError;

use super::{ArchiveInput, ArchiveRead, EntryInfo, Flow, Listing, ReadSeek, SResult, Sink, SourceError, open_input, zipsalvage};
use crate::meta::{Times, from_filetime, from_local, from_unix};
use crate::passwords::PasswordCtx;

pub struct ZipReader {
    src: Src,
    pw: Arc<PasswordCtx>,
    listing: Listing,
    bad: Vec<(EntryInfo, String)>,
    /// The central directory was missing or damaged: what happened and what was found instead.
    damage: Option<String>,
}

enum Src {
    Archive(ZipArchive<Box<dyn ReadSeek>>),
    /// Entries found from their local headers ([`zipsalvage`]), in listing order.
    Recovered(Box<dyn ReadSeek>, Vec<zipsalvage::Found>),
}

fn zerr(e: ZipError) -> SourceError {
    match e {
        ZipError::UnsupportedArchive(s) => SourceError::Unsupported(s.to_string()),
        other => SourceError::Other(format!("zip: {other}")),
    }
}

struct RawName {
    raw: Vec<u8>,
    unicode_extra: Option<String>,
}

/// Pick the encoding for names that are neither UTF-8 nor covered by a Unicode Path field.
fn pick_encoding(names: &[RawName], setting: &str) -> Option<&'static encoding_rs::Encoding> {
    if !setting.eq_ignore_ascii_case("auto") {
        return encoding_rs::Encoding::for_label(setting.trim().as_bytes());
    }
    let legacy: Vec<&[u8]> = names
        .iter()
        .filter(|n| n.unicode_extra.is_none() && std::str::from_utf8(&n.raw).is_err())
        .map(|n| n.raw.as_slice())
        .collect();
    if legacy.is_empty() {
        return None;
    }
    // Prefer the system ANSI code page when it decodes everything cleanly (cp932 on Japanese Windows, ...).
    if let Some(enc) = system_encoding() {
        if legacy.iter().all(|b| !enc.decode_without_bom_handling(b).1) {
            return Some(enc);
        }
    }
    let mut det = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Deny);
    for b in &legacy {
        det.feed(b, false);
        det.feed(b"\n", false);
    }
    det.feed(b"", true);
    Some(det.guess(None, chardetng::Utf8Detection::Allow))
}

#[cfg(windows)]
fn system_encoding() -> Option<&'static encoding_rs::Encoding> {
    let cp = unsafe { windows_sys::Win32::Globalization::GetACP() };
    let label = match cp {
        932 => "shift_jis",
        936 => "gbk",
        949 => "euc-kr",
        950 => "big5",
        1250..=1258 => return encoding_rs::Encoding::for_label(format!("windows-{cp}").as_bytes()),
        874 => "windows-874",
        _ => return None,
    };
    encoding_rs::Encoding::for_label(label.as_bytes())
}

#[cfg(not(windows))]
fn system_encoding() -> Option<&'static encoding_rs::Encoding> {
    None
}

fn zip_times(f: &zip::read::ZipFile<'_, Box<dyn ReadSeek>>) -> Times {
    let mut t = Times::default();
    let mut ext_m = None;
    let mut ext_a = None;
    let mut ext_c = None;
    for field in f.extra_data_fields() {
        match field {
            ExtraField::Ntfs(n) => {
                t.modified = from_filetime(n.mtime());
                t.accessed = from_filetime(n.atime());
                t.created = from_filetime(n.ctime());
            }
            ExtraField::ExtendedTimestamp(x) => {
                ext_m = x.mod_time().and_then(|s| from_unix(s as i64));
                ext_a = x.ac_time().and_then(|s| from_unix(s as i64));
                ext_c = x.cr_time().and_then(|s| from_unix(s as i64));
            }
            _ => {}
        }
    }
    if t.modified.is_none() {
        t.modified = ext_m;
        t.accessed = t.accessed.or(ext_a);
        t.created = t.created.or(ext_c);
    }
    if t.modified.is_none() {
        if let Some(d) = f.last_modified() {
            t.modified = from_local(d.year() as i32, d.month() as u32, d.day() as u32, d.hour() as u32, d.minute() as u32, d.second() as u32);
        }
    }
    t
}

/// How reading one entry went wrong (passwords are retried on some of these).
enum Fail {
    Zip(ZipError),
    Read(std::io::Error),
    /// Found damaged while recovering a zip from its local headers.
    Damaged(String),
}

fn fail_err(f: Fail) -> SourceError {
    match f {
        Fail::Zip(e) => zerr(e),
        // The zip crate reports a CRC mismatch as "Invalid checksum".
        Fail::Read(e) => {
            let msg = e.to_string();
            SourceError::Other(if msg.contains("checksum") { "zip: CRC error (damaged data)".into() } else { format!("zip: {msg}") })
        }
        Fail::Damaged(p) => SourceError::Other(format!("zip: {p}")),
    }
}

/// A name as stored, decoded: Unicode Path field, UTF-8, or the picked legacy encoding. Err
/// when none applies.
fn decode_name(raw: RawName, enc: Option<&'static encoding_rs::Encoding>) -> Result<String, Vec<u8>> {
    if let Some(u) = raw.unicode_extra {
        return Ok(u);
    }
    match String::from_utf8(raw.raw) {
        Ok(s) => Ok(s),
        Err(e) => match enc {
            Some(enc) => Ok(enc.decode_without_bom_handling(e.as_bytes()).0.to_string()),
            None => Err(e.into_bytes()),
        },
    }
}

/// An entry of a recovered zip, read from its local header with the sizes found for it.
fn recovered_entry(r: &mut Box<dyn ReadSeek>, f: &zipsalvage::Found, pw: Option<&[u8]>, cap: usize) -> Result<Vec<u8>, Fail> {
    if let Some(p) = &f.problem {
        return Err(Fail::Damaged(p.clone()));
    }
    r.seek(std::io::SeekFrom::Start(f.header)).map_err(Fail::Read)?;
    let mut o = zip::read::ZipReadOptions::new().password(pw);
    if f.descriptor {
        o = o.override_compressed_size(f.compressed).override_uncompressed_size(f.size);
        o = match f.crc {
            Some(c) => o.override_crc(c),
            None => o.ignore_crc32(true),
        };
    }
    let Some(mut zf) = zip::read::read_zipfile_from_stream_with_options(r, o).map_err(Fail::Zip)? else {
        return Err(Fail::Damaged("no local header where it was found".into()));
    };
    let mut v = Vec::with_capacity(cap);
    zf.read_to_end(&mut v).map_err(Fail::Read)?;
    Ok(v)
}

impl ZipReader {
    pub fn open(input: ArchiveInput, pw: Arc<PasswordCtx>, encoding: &str) -> SResult<ZipReader> {
        let mut zip = match ZipArchive::new(open_input(&input)?) {
            Ok(z) => z,
            // Central directory missing or damaged (e.g. cut short): find the entries from their
            // local headers instead.
            Err(e @ (ZipError::InvalidArchive(_) | ZipError::Io(_))) => return Self::recover(input, pw, encoding, e),
            Err(e) => return Err(zerr(e)),
        };
        let mut raws = Vec::with_capacity(zip.len());
        let mut infos = Vec::with_capacity(zip.len());
        for i in 0..zip.len() {
            let f = zip.by_index_raw(i).map_err(zerr)?;
            let unicode_extra = f
                .extra_data_fields()
                .any(|x| matches!(x, ExtraField::UnicodePath(_)))
                .then(|| f.name().map(|s| s.to_string()).ok())
                .flatten();
            raws.push(RawName { raw: f.name_raw().to_vec(), unicode_extra });
            infos.push((f.is_dir(), f.size(), zip_times(&f), f.encrypted()));
        }
        let enc = pick_encoding(&raws, encoding);
        let mut entries = Vec::with_capacity(infos.len());
        for (i, (raw, (is_dir, size, times, encrypted))) in raws.into_iter().zip(infos).enumerate() {
            let name = decode_name(raw, enc).unwrap_or_else(|raw| {
                zip.by_index_raw(i).ok().and_then(|f| f.name().ok().map(|s| s.to_string())).unwrap_or_else(|| String::from_utf8_lossy(&raw).to_string())
            });
            let name = name.replace('\\', "/");
            let is_dir = is_dir || name.ends_with('/');
            entries.push(EntryInfo { index: i, name, is_dir, size, times, encrypted });
        }
        Ok(ZipReader { src: Src::Archive(zip), pw, listing: Listing { entries, solid: false }, bad: Vec::new(), damage: None })
    }

    /// Open a zip the zip crate refused (`err`) from its local headers. Fails with `err` when no
    /// entry is found that way either.
    fn recover(input: ArchiveInput, pw: Arc<PasswordCtx>, encoding: &str, err: ZipError) -> SResult<ZipReader> {
        let mut r = open_input(&input)?;
        let rec = zipsalvage::scan(&mut *r)?;
        if rec.entries.is_empty() {
            return Err(zerr(err));
        }
        let raws: Vec<RawName> = rec.entries.iter().map(|f| RawName { raw: f.name_raw.clone(), unicode_extra: f.unicode_name.clone() }).collect();
        let enc = pick_encoding(&raws, encoding);
        let entries = raws
            .into_iter()
            .zip(&rec.entries)
            .enumerate()
            .map(|(i, (raw, f))| {
                let name = decode_name(raw, enc).unwrap_or_else(|raw| String::from_utf8_lossy(&raw).to_string()).replace('\\', "/");
                EntryInfo { index: i, is_dir: name.ends_with('/'), name, size: f.size, times: f.times, encrypted: f.encrypted() }
            })
            .collect();
        let files = rec.entries.iter().filter(|f| !f.name_raw.ends_with(b"/")).count();
        let mut damage = format!("{}; read from the local headers instead ({files} file(s) found", zerr(err));
        if rec.skipped > 0 {
            damage += &format!(", {} of unreadable data skipped", crate::util::human_bytes(rec.skipped));
        }
        if rec.cut {
            damage += ", the archive ends partway through";
        }
        damage += ")";
        Ok(ZipReader { src: Src::Recovered(r, rec.entries), pw, listing: Listing { entries, solid: false }, bad: Vec::new(), damage: Some(damage) })
    }

    fn entry_data(&mut self, i: usize, pw: Option<&[u8]>) -> Result<Vec<u8>, Fail> {
        let cap = (self.listing.entries[i].size as usize).min(1 << 30);
        match &mut self.src {
            Src::Archive(zip) => {
                let mut f = match pw {
                    None => zip.by_index(i),
                    Some(p) => zip.by_index_decrypt(i, p),
                }
                .map_err(Fail::Zip)?;
                let mut v = Vec::with_capacity(cap);
                f.read_to_end(&mut v).map_err(Fail::Read)?;
                Ok(v)
            }
            Src::Recovered(r, found) => recovered_entry(r, &found[i], pw, cap),
        }
    }

    fn read_entry(&mut self, i: usize) -> SResult<Vec<u8>> {
        if !self.listing.entries[i].encrypted {
            return self.entry_data(i, None).map_err(fail_err);
        }
        for pw in self.pw.candidates() {
            match self.entry_data(i, Some(pw.as_bytes())) {
                Ok(v) => {
                    self.pw.set_found(&pw);
                    return Ok(v);
                }
                // A wrong ZipCrypto password can pass the 1-byte check; reading then fails.
                Err(Fail::Zip(ZipError::InvalidPassword) | Fail::Read(_)) => continue,
                Err(e) => return Err(fail_err(e)),
            }
        }
        Err(SourceError::NeedsPassword)
    }
}

impl ArchiveRead for ZipReader {
    fn list(&mut self) -> SResult<Listing> {
        Ok(self.listing.clone())
    }

    fn read(&mut self, want: &dyn Fn(usize) -> bool, sink: &mut Sink<'_>) -> SResult<()> {
        for i in 0..self.listing.entries.len() {
            if self.listing.entries[i].is_dir || !want(i) {
                continue;
            }
            let info = self.listing.entries[i].clone();
            // Entries are read one by one from the central directory: a damaged one (CRC
            // error, bad header, unsupported method) doesn't keep the others from being read.
            let data = match self.read_entry(i) {
                Ok(d) => d,
                Err(e @ (SourceError::NeedsPassword | SourceError::Canceled)) => return Err(e),
                Err(e) => {
                    self.bad.push((info, e.to_string()));
                    continue;
                }
            };
            if let Flow::Stop = sink(&info, data)? {
                break;
            }
        }
        Ok(())
    }

    fn take_bad_entries(&mut self) -> Vec<(EntryInfo, String)> {
        std::mem::take(&mut self.bad)
    }

    fn damage(&self) -> Option<String> {
        self.damage.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, DateTime, ZipWriter};

    type Seen = (String, bool, u64, Option<std::time::SystemTime>, Option<Vec<u8>>);

    fn pw(list: &[&str]) -> Arc<PasswordCtx> {
        Arc::new(PasswordCtx::new(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &[]))
    }

    fn noise(n: usize, mut seed: u32) -> Vec<u8> {
        (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect()
    }

    /// A folder, deflated and stored files; `stream`: written without seeking, so every file has
    /// a data descriptor (sizes and CRC after the data, not in the local header).
    fn sample(stream: bool, password: Option<&str>) -> Vec<u8> {
        let dt = DateTime::from_date_and_time(2021, 5, 6, 7, 8, 10).unwrap();
        let o = |m| {
            let o = SimpleFileOptions::default().compression_method(m).last_modified_time(dt);
            match password {
                Some(p) => o.with_aes_encryption(zip::AesMode::Aes256, p),
                None => o,
            }
        };
        let files: [(&str, CompressionMethod, Vec<u8>); 4] = [
            ("Book/a.txt", CompressionMethod::Deflated, b"hello zip ".repeat(400)),
            ("Book/b.bin", CompressionMethod::Stored, noise(3000, 1)),
            ("Book/sub/c.txt", CompressionMethod::Deflated, noise(5000, 2)),
            ("Book/d.bin", CompressionMethod::Stored, noise(2000, 3)),
        ];
        let mut buf = Vec::new();
        macro_rules! fill {
            ($z:expr) => {{
                let mut z = $z;
                z.add_directory("Book/", SimpleFileOptions::default().last_modified_time(dt)).unwrap();
                for (name, m, data) in &files {
                    z.start_file(*name, o(*m)).unwrap();
                    z.write_all(data).unwrap();
                }
                z.finish().unwrap();
            }};
        }
        if stream {
            fill!(ZipWriter::new_stream(&mut buf));
        } else {
            let mut c = Cursor::new(Vec::new());
            fill!(ZipWriter::new(&mut c));
            buf = c.into_inner();
        }
        buf
    }

    /// The archive up to its central directory: what a download cut short there looks like.
    fn without_directory(z: &[u8]) -> Vec<u8> {
        let e = z.len() - 22;
        assert_eq!(&z[e..e + 4], b"PK\x05\x06");
        z[..u32::from_le_bytes(z[e + 16..e + 20].try_into().unwrap()) as usize].to_vec()
    }

    fn open(z: &[u8], pws: &[&str]) -> ZipReader {
        ZipReader::open(ArchiveInput::Memory(Arc::new(z.to_vec())), pw(pws), "auto").unwrap()
    }

    fn all(r: &mut ZipReader) -> Vec<Seen> {
        let l = r.list().unwrap();
        let mut data = HashMap::new();
        r.read(&|_| true, &mut |e, d| {
            data.insert(e.index, d);
            Ok(Flow::Continue)
        })
        .unwrap();
        l.entries.iter().map(|e| (e.name.clone(), e.is_dir, e.size, e.times.modified, data.remove(&e.index))).collect()
    }

    /// Without its central directory a zip reads exactly as when intact: names, folders, sizes,
    /// times and every byte, with and without data descriptors.
    #[test]
    fn zip_without_central_directory_reads_like_an_intact_one() {
        for stream in [false, true] {
            let z = sample(stream, None);
            let mut intact = open(&z, &[]);
            assert!(intact.damage().is_none());
            let want = all(&mut intact);
            assert_eq!(want.len(), 5);
            let mut rec = open(&without_directory(&z), &[]);
            let d = rec.damage().expect("reported as damaged");
            assert!(d.contains("EOCD") && d.contains("4 file(s) found") && !d.contains("partway"), "{d}");
            let Src::Recovered(_, found) = &rec.src else { panic!("not recovered") };
            assert_eq!(found.iter().filter(|f| !f.name_raw.ends_with(b"/")).all(|f| f.descriptor), stream, "data descriptors");
            assert_eq!(all(&mut rec), want, "stream={stream}");
            assert!(rec.take_bad_entries().is_empty());
        }
    }

    /// Cut inside the last file: everything before it is read, that one is reported as cut off.
    #[test]
    fn cut_zip_keeps_the_files_before_the_cut() {
        for stream in [false, true] {
            let z = sample(stream, None);
            let want = all(&mut open(&z, &[]));
            let mut cut = without_directory(&z);
            cut.truncate(cut.len() - 300);
            let mut r = open(&cut, &[]);
            assert!(r.damage().unwrap().contains("ends partway through"));
            let got = all(&mut r);
            assert_eq!(got[..4], want[..4], "stream={stream}");
            assert_eq!(got[4].0, "Book/d.bin");
            assert!(got[4].4.is_none());
            let bad = r.take_bad_entries();
            assert_eq!(bad.len(), 1);
            assert!(bad[0].0.name == "Book/d.bin" && bad[0].1.contains("cut off"), "{bad:?}");
        }
    }

    /// A local header destroyed in the middle: that file is lost, the search goes on to the next
    /// one, and the files after it are read.
    #[test]
    fn damaged_stretch_is_skipped() {
        for stream in [false, true] {
            let z = sample(stream, None);
            let want = all(&mut open(&z, &[]));
            let mut d = without_directory(&z);
            let second = d.windows(4).enumerate().filter(|(_, w)| *w == b"PK\x03\x04").nth(2).unwrap().0;
            d[second..second + 4].copy_from_slice(b"XXXX");
            let mut r = open(&d, &[]);
            assert!(r.damage().unwrap().contains("unreadable data skipped"));
            let got = all(&mut r);
            let names: Vec<&str> = got.iter().map(|g| g.0.as_str()).collect();
            assert_eq!(names, ["Book/", "Book/a.txt", "Book/sub/c.txt", "Book/d.bin"], "stream={stream}");
            assert_eq!(got[3], want[4]);
        }
    }

    /// Encrypted files of a zip without its central directory still take the password.
    #[test]
    fn recovered_zip_entries_take_the_password() {
        let z = without_directory(&sample(false, Some("secret")));
        let got = all(&mut open(&z, &["wrong", "secret"]));
        let want = all(&mut open(&sample(false, None), &[]));
        assert_eq!(got.iter().map(|g| &g.4).collect::<Vec<_>>(), want.iter().map(|w| &w.4).collect::<Vec<_>>());
        let mut r = open(&z, &["wrong"]);
        assert!(matches!(r.read(&|_| true, &mut |_, _| Ok(Flow::Continue)), Err(SourceError::NeedsPassword)));
    }
}
