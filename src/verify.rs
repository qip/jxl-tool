//! Round-trip checks through djxl, all in memory.

use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use image::DynamicImage;

use crate::process::ProcRegistry;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Lossless JPEG transcode: reconstructed JPEG must be byte-identical.
    JpegExact,
    /// Lossless pixels: decoded JXL must match the source pixels exactly.
    Pixels,
    /// Lossy or animated: must decode, with the same dimensions.
    DecodeOnly,
}

pub struct Verifier<'a> {
    pub djxl: &'a Path,
    pub proc: &'a ProcRegistry,
    pub job: u64,
    pub cancel: &'a AtomicBool,
    /// Names the file in crash messages.
    pub label: &'a str,
}

fn args(fmt: &str) -> Vec<String> {
    vec!["-".into(), "-".into(), "--output_format".into(), fmt.into(), "--num_threads=2".into()]
}

impl Verifier<'_> {
    fn decode(&self, jxl: &[u8], fmt: &str) -> Result<Vec<u8>, String> {
        let out = self.proc.run(self.djxl, &args(fmt), jxl, self.job, self.cancel, self.label).map_err(|e| e.to_string())?;
        if !out.success || out.stdout.is_empty() {
            return Err(out.failure("djxl"));
        }
        Ok(out.stdout)
    }

    /// `source` is what was fed to cjxl (or the decoded image when the tool decoded it).
    pub fn verify(&self, mode: Mode, original: &[u8], source: &[u8], decoded: Option<&DynamicImage>, jxl: &[u8]) -> Result<(), String> {
        match mode {
            Mode::JpegExact => {
                let rec = self.decode(jxl, "jpg")?;
                if rec == original {
                    Ok(())
                } else {
                    Err(format!("JPEG reconstruction differs ({} vs {} bytes)", rec.len(), original.len()))
                }
            }
            Mode::Pixels => {
                let pam = self.decode(jxl, "pam")?;
                let got = image::load_from_memory_with_format(&pam, image::ImageFormat::Pnm).map_err(|e| format!("reading djxl output: {e}"))?;
                let src_owned;
                let src = match decoded {
                    Some(d) => d,
                    None => {
                        src_owned = image::ImageReader::new(Cursor::new(source))
                            .with_guessed_format()
                            .map_err(|e| e.to_string())?
                            .decode()
                            .map_err(|e| format!("decoding source for comparison: {e}"))?;
                        &src_owned
                    }
                };
                if (got.width(), got.height()) != (src.width(), src.height()) {
                    return Err(format!("dimensions differ: {}x{} vs {}x{}", got.width(), got.height(), src.width(), src.height()));
                }
                if src.color().has_alpha() || got.color().has_alpha() {
                    if got.to_rgba16().as_raw() != src.to_rgba16().as_raw() {
                        return Err("decoded pixels differ from the source".into());
                    }
                } else if got.to_rgb16().as_raw() != src.to_rgb16().as_raw() {
                    return Err("decoded pixels differ from the source".into());
                }
                Ok(())
            }
            Mode::DecodeOnly => {
                let pam = self.decode(jxl, "pam")?;
                let dims = crate::decode::dimensions(&pam).ok_or("cannot read djxl output")?;
                if let Some(d) = decoded.map(|d| (d.width(), d.height())).or_else(|| crate::decode::dimensions(source)) {
                    if d != dims {
                        return Err(format!("dimensions differ: {}x{} vs {}x{}", dims.0, dims.1, d.0, d.1));
                    }
                }
                Ok(())
            }
        }
    }
}
