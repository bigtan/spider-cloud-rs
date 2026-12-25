use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::Arc;

/// Build an HTTP redirect policy for cloud API calls that caps hops at 5 and forbids
/// `https://` -> non-`https://` protocol downgrades.
pub(crate) fn api_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many HTTP redirects");
        }
        if let Some(prev) = attempt.previous().last()
            && prev.scheme() == "https"
            && attempt.url().scheme() != "https"
        {
            return attempt.error("refusing HTTPS to non-HTTPS redirect downgrade");
        }
        attempt.follow()
    })
}

/// Thread-safe source for opening isolated byte-range readers without sharing
/// mutable kernel file cursors across `File::try_clone()` handles.
pub(crate) struct SharedFileSource {
    #[cfg(unix)]
    file: Arc<File>,
    #[cfg(not(unix))]
    path: PathBuf,
}

impl SharedFileSource {
    pub(crate) fn new(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let file = File::open(path)?;
            Ok(Self {
                file: Arc::new(file),
            })
        }
        #[cfg(not(unix))]
        {
            // Verify upfront that the file can be opened before spawning workers.
            let _ = File::open(path)?;
            Ok(Self {
                path: path.to_path_buf(),
            })
        }
    }

    pub(crate) fn open_section(&self, offset: u64, len: u64) -> io::Result<SectionReader> {
        #[cfg(unix)]
        {
            Ok(SectionReader {
                file: Arc::clone(&self.file),
                offset,
                remaining: len,
            })
        }
        #[cfg(not(unix))]
        {
            use std::io::{Seek, SeekFrom};
            let mut file = File::open(&self.path)?;
            file.seek(SeekFrom::Start(offset))?;
            Ok(SectionReader {
                inner: file.take(len),
            })
        }
    }
}

/// Positioned byte-range reader safe to hand off to `reqwest::blocking::Body`.
pub(crate) struct SectionReader {
    #[cfg(unix)]
    file: Arc<File>,
    #[cfg(unix)]
    offset: u64,
    #[cfg(unix)]
    remaining: u64,
    #[cfg(not(unix))]
    inner: io::Take<File>,
}

impl Read for SectionReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            if self.remaining == 0 || buf.is_empty() {
                return Ok(0);
            }
            let max_to_read = (buf.len() as u64).min(self.remaining) as usize;
            let n = self.file.read_at(&mut buf[..max_to_read], self.offset)?;
            self.offset += n as u64;
            self.remaining -= n as u64;
            Ok(n)
        }
        #[cfg(not(unix))]
        {
            self.inner.read(buf)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn shared_file_source_reads_concurrent_sections_accurately() {
        let path = std::env::temp_dir().join(format!(
            "spider_uploader_section_reader_{}.bin",
            uuid::Uuid::new_v4()
        ));
        let payload: Vec<u8> = (0..65_536u32).map(|i| (i % 251) as u8).collect();
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&payload).unwrap();
        }

        let source = SharedFileSource::new(&path).unwrap();
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for idx in 0..8u64 {
                let source_ref = &source;
                let expected = payload[(idx as usize * 8192)..((idx as usize + 1) * 8192)].to_vec();
                handles.push(scope.spawn(move || {
                    let mut reader = source_ref.open_section(idx * 8192, 8192).unwrap();
                    let mut out = Vec::new();
                    reader.read_to_end(&mut out).unwrap();
                    assert_eq!(out, expected);
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
        });

        let _ = std::fs::remove_file(&path);
    }
}
