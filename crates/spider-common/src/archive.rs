use crate::Result;
use crate::fs::AtomicTempFile;
use anyhow::Context;
use std::fs::{self, File};
use std::io;
use std::path::Path;
use tracing::{info, warn};

pub const MIN_ZSTD_LEVEL: i32 = -7;
pub const MAX_ZSTD_LEVEL: i32 = 22;
pub const MAX_ARCHIVE_THREADS: u32 = 256;

/// Validate optional zstd compression level (`-7..=22`) and worker thread count (`1..=256`).
pub fn validate_archive_options(level: Option<i32>, threads: Option<u32>) -> Result<()> {
    if let Some(lvl) = level
        && !(MIN_ZSTD_LEVEL..=MAX_ZSTD_LEVEL).contains(&lvl)
    {
        anyhow::bail!(
            "Invalid compression level {lvl}: expected {MIN_ZSTD_LEVEL}..={MAX_ZSTD_LEVEL}"
        );
    }
    if let Some(t) = threads
        && (t == 0 || t > MAX_ARCHIVE_THREADS)
    {
        anyhow::bail!("Invalid archive threads {t}: expected 1..={MAX_ARCHIVE_THREADS}");
    }
    Ok(())
}

/// Supported archive output formats inferred from output path extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    TarZst,
}

impl ArchiveFormat {
    /// Detect archive format from the output filename (`.tar.zst` or `.tzst`).
    pub fn from_path(path: &Path) -> Result<Self> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if name.ends_with(".tar.zst") || name.ends_with(".tzst") {
            Ok(Self::TarZst)
        } else {
            anyhow::bail!(
                "Unsupported archive format for '{}': expected .tar.zst or .tzst",
                path.display()
            )
        }
    }
}

/// Configuration for [`create_archive`].
#[derive(Debug, Clone, Default)]
pub struct ArchiveConfig {
    pub level: Option<i32>,
    pub threads: Option<u32>,
    pub reuse_existing: bool,
}

/// Create an archive at `output` from `source` according to `cfg` and the detected [`ArchiveFormat`].
pub fn create_archive(source: &Path, output: &Path, cfg: &ArchiveConfig) -> Result<()> {
    let format = ArchiveFormat::from_path(output)?;
    validate_archive_options(cfg.level, cfg.threads)?;
    if !source.exists() {
        anyhow::bail!("Archive source not found: {}", source.display());
    }
    if !source.is_dir() && !source.is_file() {
        anyhow::bail!(
            "Archive source is not a file or directory: {}",
            source.display()
        );
    }

    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "Failed to create archive output directory: {}",
                parent.display()
            )
        })?;
    }

    match format {
        ArchiveFormat::TarZst => create_tar_zst(source, output, cfg),
    }
}

fn create_tar_zst(source: &Path, output: &Path, cfg: &ArchiveConfig) -> Result<()> {
    if cfg.reuse_existing
        && let Ok(meta) = fs::metadata(output)
    {
        if meta.len() > 0 && verify_tar_zst(output).is_ok() {
            info!("Reusing verified archive: {}", output.display());
            return Ok(());
        }
        warn!(
            "Existing .tar.zst archive is empty or corrupted, recreating: {}",
            output.display()
        );
        let _ = fs::remove_file(output);
    }

    let level = cfg.level.unwrap_or(6);
    let default_threads = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1)
        .clamp(1, 8);
    let threads = cfg.threads.unwrap_or(default_threads).max(1);

    info!(
        "Creating tar.zst archive {} from {} (level={}, threads={})",
        output.display(),
        source.display(),
        level,
        threads
    );

    let mut temp = AtomicTempFile::new(output).with_context(|| {
        format!(
            "Failed to create staging file for archive: {}",
            output.display()
        )
    })?;

    {
        let mut encoder = zstd::Encoder::new(temp.file_mut(), level)
            .context("Failed to initialize zstd encoder")?;
        encoder
            .include_checksum(true)
            .context("Failed to enable zstd frame checksum")?;
        encoder
            .multithread(threads)
            .context("Failed to configure zstd multithreading")?;
        let mut builder = tar::Builder::new(encoder);
        // Never dereference symlinks by default: prevents exfiltrating external host files
        // and avoids infinite recursion on circular symlinks.
        builder.follow_symlinks(false);

        let base_name = source
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("backup");

        if source.is_dir() {
            builder
                .append_dir_all(base_name, source)
                .with_context(|| format!("Failed to append directory: {}", source.display()))?;
        } else {
            builder
                .append_path_with_name(source, base_name)
                .with_context(|| format!("Failed to append file: {}", source.display()))?;
        }

        builder.finish().context("Failed to finish tar archive")?;
        let encoder = builder
            .into_inner()
            .context("Failed to finalize tar builder")?;
        encoder.finish().context("Failed to finish zstd encoding")?;
    }

    temp.persist()
        .with_context(|| format!("Failed to persist archive: {}", output.display()))?;
    Ok(())
}

fn verify_tar_zst(path: &Path) -> Result<()> {
    let file = File::open(path)?;
    let decoder = zstd::Decoder::new(file)?;
    let mut archive = tar::Archive::new(decoder);
    for entry in archive.entries()? {
        let mut entry = entry?;
        io::copy(&mut entry, &mut io::sink())?;
    }
    // Drain the remaining zstd stream past the tar end-of-archive blocks so the
    // zstd frame trailer and content checksum are completely verified.
    let mut decoder = archive.into_inner();
    io::copy(&mut decoder, &mut io::sink())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn archive_format_detection_handles_extensions() {
        assert_eq!(
            ArchiveFormat::from_path(Path::new("out/20260611.tar.zst")).unwrap(),
            ArchiveFormat::TarZst
        );
        assert_eq!(
            ArchiveFormat::from_path(Path::new("OUT/DATA.TAR.ZST")).unwrap(),
            ArchiveFormat::TarZst
        );
        assert_eq!(
            ArchiveFormat::from_path(Path::new("out/data.tzst")).unwrap(),
            ArchiveFormat::TarZst
        );
        assert!(ArchiveFormat::from_path(Path::new("out/20260611.7z")).is_err());
        assert!(ArchiveFormat::from_path(Path::new("out/20260611.zip")).is_err());
    }

    #[test]
    fn tar_zst_roundtrip_dir_and_file() {
        let base =
            std::env::temp_dir().join(format!("spider_common_tarzst_{}", Uuid::new_v4().simple()));
        let src_dir = base.join("sample_dir");
        fs::create_dir_all(src_dir.join("sub")).unwrap();
        fs::write(src_dir.join("a.txt"), b"hello-a").unwrap();
        fs::write(src_dir.join("sub").join("b.txt"), b"hello-b").unwrap();

        let archive_path = base.join("out.tar.zst");
        let cfg = ArchiveConfig::default();
        create_archive(&src_dir, &archive_path, &cfg).unwrap();
        assert!(archive_path.exists());
        assert!(verify_tar_zst(&archive_path).is_ok());

        // Verify exact extracted contents
        let extract_dir = base.join("extracted");
        let file = File::open(&archive_path).unwrap();
        let decoder = zstd::Decoder::new(file).unwrap();
        let mut tar_archive = tar::Archive::new(decoder);
        tar_archive.unpack(&extract_dir).unwrap();

        assert_eq!(
            fs::read(extract_dir.join("sample_dir").join("a.txt")).unwrap(),
            b"hello-a"
        );
        assert_eq!(
            fs::read(extract_dir.join("sample_dir").join("sub").join("b.txt")).unwrap(),
            b"hello-b"
        );

        // Also test reuse_existing recovers from a corrupt file
        fs::write(&archive_path, b"corrupt-bytes").unwrap();
        let reuse_cfg = ArchiveConfig {
            reuse_existing: true,
            ..Default::default()
        };
        create_archive(&src_dir, &archive_path, &reuse_cfg).unwrap();
        assert!(verify_tar_zst(&archive_path).is_ok());

        // Also test single-file archive
        let single_out = base.join("single.tar.zst");
        create_archive(&src_dir.join("a.txt"), &single_out, &cfg).unwrap();
        assert!(verify_tar_zst(&single_out).is_ok());

        // Trailing garbage after a valid zstd frame must fail verification
        let mut corrupted_tail = fs::read(&single_out).unwrap();
        corrupted_tail.extend_from_slice(b"corrupt-trailing-zstd-frame");
        fs::write(&single_out, &corrupted_tail).unwrap();
        assert!(verify_tar_zst(&single_out).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn validate_archive_options_enforces_bounds() {
        assert!(validate_archive_options(None, None).is_ok());
        assert!(validate_archive_options(Some(-7), Some(1)).is_ok());
        assert!(validate_archive_options(Some(22), Some(16)).is_ok());

        assert!(validate_archive_options(Some(-8), None).is_err());
        assert!(validate_archive_options(Some(23), None).is_err());
        assert!(validate_archive_options(None, Some(0)).is_err());
        assert!(validate_archive_options(None, Some(257)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn tar_zst_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let base =
            std::env::temp_dir().join(format!("spider_common_symlink_{}", Uuid::new_v4().simple()));
        let outside = base.join("outside_secret.txt");
        let src_dir = base.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(&outside, b"TOP_SECRET_HOST_FILE").unwrap();
        fs::write(src_dir.join("normal.txt"), b"ok").unwrap();
        symlink(&outside, src_dir.join("link.txt")).unwrap();
        // Also add a circular symlink to verify no infinite recursion
        symlink(&src_dir, src_dir.join("loop")).unwrap();

        let archive_path = base.join("out.tar.zst");
        create_archive(&src_dir, &archive_path, &ArchiveConfig::default()).unwrap();

        let file = File::open(&archive_path).unwrap();
        let decoder = zstd::Decoder::new(file).unwrap();
        let mut archive = tar::Archive::new(decoder);
        let mut saw_symlink = false;
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.header().entry_type().is_symlink() {
                saw_symlink = true;
                let mut body = Vec::new();
                io::Read::read_to_end(&mut entry, &mut body).unwrap();
                assert!(
                    body.is_empty(),
                    "symlink entry must not embed target contents"
                );
            }
        }
        assert!(saw_symlink);

        let _ = fs::remove_dir_all(&base);
    }
}
