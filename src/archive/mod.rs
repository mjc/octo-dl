//! Pure-Rust archive extraction and post-download archive processing.
//!
//! Supports `.7z` (via `r7z`), `.rar` RAR4/RAR5/RAR7 (via `rar-rs`), `.zip`
//! (via `zip` with pure-Rust `zlib-rs`), and `.tar` / `.tar.gz` / `.tar.zst` /
//! `.tar.xz` (via `tar` + `flate2(zlib-rs)` / `ruzstd` / `lzma-rust2`).

mod extractors;
pub mod volumes;

#[cfg(test)]
mod tests;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

use crate::config::ArchiveConfig;
use crate::download::resolve_output_path_under_root;

pub use self::volumes::{ArchiveGroup, MultiVolumeReader, group_archive_volumes};

/// Minimum extracted byte count before compression-ratio zip-bomb checks engage.
///
/// Prevents false positives on tiny text or JSON files that legitimately compress >100x.
const RATIO_CHECK_MIN_BYTES: u64 = 1024 * 1024;

/// Supported pure-Rust archive formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArchiveFormat {
    SevenZip,
    Rar,
    Zip,
    Tar,
    TarGz,
    TarZst,
    TarXz,
}

impl ArchiveFormat {
    /// Human-readable short format label for logs and UI status messages.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SevenZip => "7z",
            Self::Rar => "rar",
            Self::Zip => "zip",
            Self::Tar => "tar",
            Self::TarGz => "tar.gz",
            Self::TarZst => "tar.zst",
            Self::TarXz => "tar.xz",
        }
    }
}

/// Resource limits enforced during streaming archive extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveLimits {
    /// Maximum cumulative extracted bytes (`0` disables the byte cap).
    pub max_extracted_bytes: u64,
    /// Maximum allowed ratio of extracted bytes to compressed archive bytes (`0` disables).
    pub max_compression_ratio: u32,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_extracted_bytes: crate::config::DEFAULT_ARCHIVE_MAX_EXTRACTED_BYTES,
            max_compression_ratio: crate::config::DEFAULT_ARCHIVE_MAX_COMPRESSION_RATIO,
        }
    }
}

impl From<&ArchiveConfig> for ArchiveLimits {
    fn from(config: &ArchiveConfig) -> Self {
        Self {
            max_extracted_bytes: config.max_extracted_bytes,
            max_compression_ratio: config.max_compression_ratio,
        }
    }
}

/// Summary returned after an archive or volume set extracts cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractionSummary {
    pub format: ArchiveFormat,
    pub destination: PathBuf,
    pub files_extracted: usize,
    pub directories_created: usize,
    pub bytes_extracted: u64,
    pub volumes_deleted: usize,
}

/// Errors produced by archive detection, validation, and extraction.
#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("unsupported archive format: {}", .0.display())]
    UnsupportedFormat(PathBuf),
    #[error("incomplete multi-volume archive '{stem}': missing part {missing_part}")]
    IncompleteVolumeSet { stem: String, missing_part: u32 },
    #[error("archive is encrypted and requires a password")]
    PasswordRequired,
    #[error("none of the configured archive passwords decrypted the archive")]
    WrongPassword,
    #[error("unsafe archive entry path rejected: {0}")]
    UnsafePath(String),
    #[error("unsupported archive entry type ({kind}) rejected: {path}")]
    UnsupportedEntryType { path: String, kind: &'static str },
    #[error("archive extraction exceeded byte limit ({extracted} > {limit} bytes)")]
    SizeLimitExceeded { extracted: u64, limit: u64 },
    #[error(
        "archive extraction exceeded compression ratio limit ({extracted} extracted / {compressed} compressed > {max_ratio}x)"
    )]
    CompressionRatioExceeded {
        extracted: u64,
        compressed: u64,
        max_ratio: u32,
    },
    #[error("{0}")]
    Extraction(String),
    #[error("archive I/O error: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct ExtractionCounters {
    pub(super) files_extracted: usize,
    pub(super) directories_created: usize,
}

#[derive(Debug, Clone)]
pub(super) struct ExtractionBudget {
    limits: ArchiveLimits,
    compressed_bytes: u64,
    extracted_bytes: u64,
    ratio_min_bytes: u64,
    limit_error: Option<LimitViolation>,
}

#[derive(Debug, Clone, Copy)]
enum LimitViolation {
    Size {
        extracted: u64,
        limit: u64,
    },
    Ratio {
        extracted: u64,
        compressed: u64,
        max_ratio: u32,
    },
}

impl ExtractionBudget {
    pub(super) const fn new(limits: ArchiveLimits, compressed_bytes: u64) -> Self {
        Self {
            limits,
            compressed_bytes,
            extracted_bytes: 0,
            ratio_min_bytes: RATIO_CHECK_MIN_BYTES,
            limit_error: None,
        }
    }

    #[cfg(test)]
    const fn with_ratio_min_bytes(mut self, min_bytes: u64) -> Self {
        self.ratio_min_bytes = min_bytes;
        self
    }

    fn record_bytes(&mut self, count: u64) -> Result<(), io::Error> {
        let next = self.extracted_bytes.saturating_add(count);
        if self.limits.max_extracted_bytes > 0 && next > self.limits.max_extracted_bytes {
            self.limit_error = Some(LimitViolation::Size {
                extracted: next,
                limit: self.limits.max_extracted_bytes,
            });
            return Err(io::Error::other("archive size limit exceeded"));
        }
        if self.limits.max_compression_ratio > 0
            && self.compressed_bytes > 0
            && next >= self.ratio_min_bytes
        {
            let max_allowed = self
                .compressed_bytes
                .saturating_mul(u64::from(self.limits.max_compression_ratio));
            if next > max_allowed {
                self.limit_error = Some(LimitViolation::Ratio {
                    extracted: next,
                    compressed: self.compressed_bytes,
                    max_ratio: self.limits.max_compression_ratio,
                });
                return Err(io::Error::other("archive compression ratio exceeded"));
            }
        }
        self.extracted_bytes = next;
        Ok(())
    }

    pub(super) fn take_limit_error(&mut self) -> Option<ArchiveError> {
        self.limit_error.take().map(|violation| match violation {
            LimitViolation::Size { extracted, limit } => {
                ArchiveError::SizeLimitExceeded { extracted, limit }
            }
            LimitViolation::Ratio {
                extracted,
                compressed,
                max_ratio,
            } => ArchiveError::CompressionRatioExceeded {
                extracted,
                compressed,
                max_ratio,
            },
        })
    }

    pub(super) const fn extracted_bytes(&self) -> u64 {
        self.extracted_bytes
    }
}

pub(super) struct BoundedExtractWriter<'a, W: Write> {
    inner: W,
    budget: &'a mut ExtractionBudget,
}

impl<'a, W: Write> BoundedExtractWriter<'a, W> {
    pub(super) const fn new(inner: W, budget: &'a mut ExtractionBudget) -> Self {
        Self { inner, budget }
    }
}

impl<W: Write> Write for BoundedExtractWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.budget.record_bytes(buf.len() as u64)?;
        self.inner.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Detects an archive format from filename extension, falling back to magic bytes.
#[must_use]
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "Filename is ASCII-lowercased immediately before suffix checks"
)]
pub fn detect_format(path: &Path) -> Option<ArchiveFormat> {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            return Some(ArchiveFormat::TarGz);
        }
        if lower.ends_with(".tar.zst") || lower.ends_with(".tzst") {
            return Some(ArchiveFormat::TarZst);
        }
        if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
            return Some(ArchiveFormat::TarXz);
        }
        if lower.ends_with(".tar") {
            return Some(ArchiveFormat::Tar);
        }
        if lower.ends_with(".7z") || is_split_7z_name(&lower) {
            return Some(ArchiveFormat::SevenZip);
        }
        if lower.ends_with(".rar") {
            return Some(ArchiveFormat::Rar);
        }
        if lower.ends_with(".zip") {
            return Some(ArchiveFormat::Zip);
        }
    }

    detect_format_by_magic(path)
}

#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "Caller passes an ASCII-lowercased filename"
)]
fn is_split_7z_name(lower: &str) -> bool {
    let Some(dot_pos) = lower.rfind('.') else {
        return false;
    };
    let ext = &lower[dot_pos + 1..];
    ext.len() >= 3 && ext.bytes().all(|b| b.is_ascii_digit()) && lower[..dot_pos].ends_with(".7z")
}

fn detect_format_by_magic(path: &Path) -> Option<ArchiveFormat> {
    let mut file = File::open(path).ok()?;
    let mut header = [0_u8; 265];
    let n = file.read(&mut header).ok()?;
    let bytes = &header[..n];

    // 7z: 37 7A BC AF 27 1C
    if bytes.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        return Some(ArchiveFormat::SevenZip);
    }
    // RAR4 (52 61 72 21 1A 07 00) or RAR5+ (52 61 72 21 1A 07 01 00)
    if bytes.starts_with(&[0x52, 0x61, 0x72, 0x21, 0x1A, 0x07]) {
        return Some(ArchiveFormat::Rar);
    }
    // ZIP: PK\x03\x04 or PK\x05\x06 or PK\x07\x08
    if bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
    {
        return Some(ArchiveFormat::Zip);
    }
    // POSIX ustar at offset 257
    if bytes.len() >= 262 && &bytes[257..262] == b"ustar" {
        return Some(ArchiveFormat::Tar);
    }
    None
}

/// Validates and resolves an archive entry path strictly beneath `dest_root`.
///
/// Rejects absolute paths, Windows drive prefixes, `..` traversal, NUL bytes,
/// reserved artifact filenames, and any existing symlink component under `dest_root`.
pub(super) fn safe_extract_path(
    dest_root: &Path,
    raw_entry_name: &str,
) -> Result<PathBuf, ArchiveError> {
    if raw_entry_name.contains('\0') {
        return Err(ArchiveError::UnsafePath(raw_entry_name.to_string()));
    }

    let normalized = raw_entry_name.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Err(ArchiveError::UnsafePath(raw_entry_name.to_string()));
    }
    if trimmed.starts_with('/') {
        return Err(ArchiveError::UnsafePath(raw_entry_name.to_string()));
    }

    // Reject Windows drive letters like `C:/foo` or `C:foo`.
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(ArchiveError::UnsafePath(raw_entry_name.to_string()));
    }

    // Strip benign leading `./` segments while still rejecting any `..` or root components.
    let mut cleaned_parts = Vec::new();
    for component in Path::new(trimmed).components() {
        match component {
            Component::Normal(part) => cleaned_parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ArchiveError::UnsafePath(raw_entry_name.to_string()));
            }
        }
    }
    if cleaned_parts.is_empty() {
        return Err(ArchiveError::UnsafePath(raw_entry_name.to_string()));
    }
    let clean_rel = cleaned_parts.join("/");

    let resolved = resolve_output_path_under_root(dest_root, &clean_rel)
        .map_err(|_| ArchiveError::UnsafePath(raw_entry_name.to_string()))?;
    ensure_no_symlink_components(dest_root, &resolved)?;
    Ok(resolved)
}

fn ensure_no_symlink_components(dest_root: &Path, target: &Path) -> Result<(), ArchiveError> {
    let canonical_root = fs::canonicalize(dest_root).unwrap_or_else(|_| dest_root.to_path_buf());
    let rel = target
        .strip_prefix(&canonical_root)
        .or_else(|_| target.strip_prefix(dest_root))
        .map_err(|_| ArchiveError::UnsafePath(target.display().to_string()))?;
    let mut current = if target.starts_with(&canonical_root) {
        canonical_root
    } else {
        dest_root.to_path_buf()
    };
    for component in rel.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(ArchiveError::UnsafePath(format!(
                    "destination component is a symlink: {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(err) => return Err(ArchiveError::Io(err)),
        }
    }
    Ok(())
}

pub(super) fn ensure_directory(dest_root: &Path, dir: &Path) -> Result<(), ArchiveError> {
    ensure_no_symlink_components(dest_root, dir)?;
    fs::create_dir_all(dir)?;
    ensure_no_symlink_components(dest_root, dir)?;
    Ok(())
}

pub(super) fn safe_create_file(dest_root: &Path, target: &Path) -> Result<File, ArchiveError> {
    if let Some(parent) = target.parent() {
        ensure_directory(dest_root, parent)?;
    }
    ensure_no_symlink_components(dest_root, target)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(target)?;
    Ok(file)
}

fn total_volume_bytes(volumes: &[PathBuf]) -> io::Result<u64> {
    let mut total = 0_u64;
    for path in volumes {
        total = total.saturating_add(fs::metadata(path)?.len());
    }
    Ok(total)
}

/// Extracts a single archive file (or multi-volume archive anchored at `path`) into `dest_dir`.
///
/// # Errors
///
/// Returns [`ArchiveError`] on unsupported format, wrong/missing password,
/// path traversal or symlink rejection, zip-bomb limit violation, or I/O errors.
pub fn extract_archive(
    path: &Path,
    dest_dir: &Path,
    passwords: &[String],
    limits: ArchiveLimits,
) -> Result<ExtractionSummary, ArchiveError> {
    let format =
        detect_format(path).ok_or_else(|| ArchiveError::UnsupportedFormat(path.to_path_buf()))?;
    fs::create_dir_all(dest_dir)?;
    let volumes = vec![path.to_path_buf()];
    let compressed_bytes = total_volume_bytes(&volumes)?;
    let mut budget = ExtractionBudget::new(limits, compressed_bytes);
    let counters =
        extractors::extract_with_format(format, path, &volumes, dest_dir, passwords, &mut budget)?;
    Ok(ExtractionSummary {
        format,
        destination: dest_dir.to_path_buf(),
        files_extracted: counters.files_extracted,
        directories_created: counters.directories_created,
        bytes_extracted: budget.extracted_bytes(),
        volumes_deleted: 0,
    })
}

/// Extracts a grouped single-file or multi-volume archive set.
///
/// When `delete_after_extract` is `true`, source archive volumes are removed
/// only after full extraction succeeds without error.
///
/// # Errors
///
/// Returns [`ArchiveError`] if the volume set is incomplete or extraction fails.
pub fn extract_group(
    group: &ArchiveGroup,
    dest_root: &Path,
    extract_into_subfolder: bool,
    passwords: &[String],
    limits: ArchiveLimits,
    delete_after_extract: bool,
) -> Result<ExtractionSummary, ArchiveError> {
    if let Some(missing_part) = group.missing_part {
        return Err(ArchiveError::IncompleteVolumeSet {
            stem: group.stem.clone(),
            missing_part,
        });
    }

    fs::create_dir_all(dest_root)?;
    let destination = if extract_into_subfolder {
        safe_extract_path(dest_root, &group.stem)?
    } else {
        dest_root.to_path_buf()
    };
    fs::create_dir_all(&destination)?;

    let compressed_bytes = total_volume_bytes(&group.volumes)?;
    let mut budget = ExtractionBudget::new(limits, compressed_bytes);
    let counters = extractors::extract_with_format(
        group.format,
        &group.primary,
        &group.volumes,
        &destination,
        passwords,
        &mut budget,
    )?;

    let mut volumes_deleted = 0;
    if delete_after_extract {
        for volume in &group.volumes {
            match fs::remove_file(volume) {
                Ok(()) => volumes_deleted += 1,
                Err(err) => {
                    log::warn!(
                        "Extracted {} but failed to delete source volume {}: {err}",
                        group.primary.display(),
                        volume.display()
                    );
                }
            }
        }
    }

    Ok(ExtractionSummary {
        format: group.format,
        destination,
        files_extracted: counters.files_extracted,
        directories_created: counters.directories_created,
        bytes_extracted: budget.extracted_bytes(),
        volumes_deleted,
    })
}

/// Groups and extracts all recognized archives among `files` using `config`.
///
/// Non-archive files in `files` are ignored. Incomplete multi-volume groups
/// return `Err(ArchiveError::IncompleteVolumeSet { .. })` without touching disk.
#[must_use]
pub fn extract_package_archives(
    files: &[PathBuf],
    dest_root: &Path,
    config: &ArchiveConfig,
    passwords: &[String],
) -> Vec<(PathBuf, Result<ExtractionSummary, ArchiveError>)> {
    let groups = group_archive_volumes(files);
    let limits = ArchiveLimits::from(config);
    let mut results = Vec::with_capacity(groups.len());

    for group in groups {
        let primary = group.primary.clone();
        let target_parent = primary
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(dest_root);
        let outcome = extract_group(
            &group,
            target_parent,
            config.extract_into_subfolder,
            passwords,
            limits,
            config.delete_after_extract,
        );
        results.push((primary, outcome));
    }

    results
}
