//! Pure-Rust per-format archive extractors.

use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use lzma_rust2::XzReader;
use r7z::{Archive as SevenZipArchive, EntryType as SevenZipEntryType, R7zError};
use rar_rs::{
    ArchiveReader as RarArchiveReader, ExtractOptions as RarExtractOptions,
    OpenOptions as RarOpenOptions, RarError,
};
use ruzstd::decoding::StreamingDecoder as ZstdDecoder;
use tar::{Archive as TarArchive, EntryType as TarEntryType};
use zip::ZipArchive;
use zip::result::ZipError;

use super::volumes::MultiVolumeReader;
use super::{
    ArchiveError, ArchiveFormat, BoundedExtractWriter, ExtractionBudget, ExtractionCounters,
    ensure_directory, safe_create_file, safe_extract_path,
};

/// Maximum per-block LZMA2 dictionary allocation allowed for `.tar.xz` streams (256 MiB).
const XZ_MEM_LIMIT_KIB: u32 = 256 * 1024;

pub(super) fn extract_with_format(
    format: ArchiveFormat,
    primary: &Path,
    volumes: &[PathBuf],
    dest_root: &Path,
    passwords: &[String],
    budget: &mut ExtractionBudget,
) -> Result<ExtractionCounters, ArchiveError> {
    match format {
        ArchiveFormat::SevenZip => extract_7z(volumes, dest_root, passwords, budget),
        ArchiveFormat::Rar => extract_rar(primary, dest_root, passwords, budget),
        ArchiveFormat::Zip => extract_zip(volumes, dest_root, passwords, budget),
        ArchiveFormat::Tar => {
            let file = BufReader::new(File::open(primary)?);
            extract_tar_reader(file, dest_root, budget)
        }
        ArchiveFormat::TarGz => {
            let file = BufReader::new(File::open(primary)?);
            let decoder = GzDecoder::new(file);
            extract_tar_reader(decoder, dest_root, budget)
        }
        ArchiveFormat::TarZst => {
            let file = BufReader::new(File::open(primary)?);
            let decoder = ZstdDecoder::new(file)
                .map_err(|error| ArchiveError::Extraction(format!("zstd header error: {error}")))?;
            extract_tar_reader(decoder, dest_root, budget)
        }
        ArchiveFormat::TarXz => {
            let file = BufReader::new(File::open(primary)?);
            let decoder = XzReader::new_mem_limit(file, true, XZ_MEM_LIMIT_KIB);
            extract_tar_reader(decoder, dest_root, budget)
        }
    }
}

fn candidate_passwords(passwords: &[String]) -> Vec<Option<&str>> {
    let mut attempts = Vec::with_capacity(passwords.len() + 1);
    attempts.push(None);
    for pw in passwords {
        if !pw.is_empty() {
            attempts.push(Some(pw.as_str()));
        }
    }
    attempts
}

fn open_7z_archive(
    volumes: &[PathBuf],
    password: Option<&str>,
) -> Result<SevenZipArchive, R7zError> {
    if volumes.len() == 1 {
        SevenZipArchive::open_with_password(&volumes[0], password)
    } else {
        let reader = MultiVolumeReader::open(volumes).map_err(R7zError::Io)?;
        SevenZipArchive::from_reader_with_password(reader, password)
    }
}

fn is_7z_wrong_password_error(error: &R7zError) -> bool {
    match error {
        R7zError::WrongPassword
        | R7zError::Crc
        | R7zError::Decompression
        | R7zError::Parse
        | R7zError::InvalidProperty(_)
        | R7zError::InvalidFolderGraph
        | R7zError::UnsupportedCodec(_)
        | R7zError::LimitExceeded(_)
        | R7zError::ResourceLimitExceeded { .. } => true,
        R7zError::Io(io_err) => {
            matches_io_decryption_failure(io_err) || io_err.kind() == io::ErrorKind::Other
        }
        _ => false,
    }
}

fn extract_7z(
    volumes: &[PathBuf],
    dest_root: &Path,
    passwords: &[String],
    budget: &mut ExtractionBudget,
) -> Result<ExtractionCounters, ArchiveError> {
    let attempts = candidate_passwords(passwords);
    let mut saw_password_needed = false;

    for (attempt_idx, password) in attempts.iter().copied().enumerate() {
        let archive = match open_7z_archive(volumes, password) {
            Ok(archive) => archive,
            Err(R7zError::PasswordRequired | R7zError::WrongPassword) => {
                saw_password_needed = true;
                continue;
            }
            Err(error)
                if password.is_some()
                    && saw_password_needed
                    && is_7z_wrong_password_error(&error) =>
            {
                continue;
            }
            Err(R7zError::Io(io_err)) => return Err(ArchiveError::Io(io_err)),
            Err(error) => return Err(ArchiveError::Extraction(format!("7z open failed: {error}"))),
        };

        let mut attempt_budget = budget.clone();
        match extract_7z_opened(&archive, dest_root, password, &mut attempt_budget) {
            Ok(counters) => {
                *budget = attempt_budget;
                return Ok(counters);
            }
            Err(ArchiveError::PasswordRequired | ArchiveError::WrongPassword) => {
                saw_password_needed = true;
                if attempt_idx + 1 == attempts.len() {
                    return Err(if passwords.is_empty() {
                        ArchiveError::PasswordRequired
                    } else {
                        ArchiveError::WrongPassword
                    });
                }
            }
            Err(other) => return Err(other),
        }
    }

    Err(if saw_password_needed && !passwords.is_empty() {
        ArchiveError::WrongPassword
    } else {
        ArchiveError::PasswordRequired
    })
}

fn extract_7z_opened(
    archive: &SevenZipArchive,
    dest_root: &Path,
    password: Option<&str>,
    budget: &mut ExtractionBudget,
) -> Result<ExtractionCounters, ArchiveError> {
    let mut counters = ExtractionCounters::default();

    // Pre-validate all entries (reject symlinks & path escapes before writing anything)
    // and create declared directories.
    let mut directories = Vec::new();
    for entry in archive.entries() {
        match entry.entry_type {
            SevenZipEntryType::Anti => {}
            SevenZipEntryType::Symlink | SevenZipEntryType::EmptySymlink => {
                return Err(ArchiveError::UnsupportedEntryType {
                    path: entry.name,
                    kind: "symlink",
                });
            }
            SevenZipEntryType::Directory => {
                let target = safe_extract_path(dest_root, &entry.name)?;
                directories.push(target);
            }
            SevenZipEntryType::File | SevenZipEntryType::EmptyFile => {
                let _ = safe_extract_path(dest_root, &entry.name)?;
            }
        }
    }

    for dir in directories {
        ensure_directory(dest_root, &dir)?;
        counters.directories_created += 1;
    }

    let mut callback_error: Option<ArchiveError> = None;
    let stream_result = archive.stream_files_with_password(password, |entry, reader| {
        match entry.entry_type {
            SevenZipEntryType::Symlink | SevenZipEntryType::EmptySymlink => {
                callback_error = Some(ArchiveError::UnsupportedEntryType {
                    path: entry.name.clone(),
                    kind: "symlink",
                });
                return Err(R7zError::Cancelled);
            }
            SevenZipEntryType::Directory | SevenZipEntryType::Anti => return Ok(()),
            SevenZipEntryType::File | SevenZipEntryType::EmptyFile => {}
        }

        let target = match safe_extract_path(dest_root, &entry.name) {
            Ok(path) => path,
            Err(err) => {
                callback_error = Some(err);
                return Err(R7zError::Cancelled);
            }
        };

        let file = match safe_create_file(dest_root, &target) {
            Ok(file) => file,
            Err(err) => {
                callback_error = Some(err);
                return Err(R7zError::Cancelled);
            }
        };

        let mut writer = BoundedExtractWriter::new(file, budget);
        match io::copy(reader, &mut writer) {
            Ok(_) => {
                counters.files_extracted += 1;
                Ok(())
            }
            Err(io_err) => {
                drop(writer);
                let _ = fs::remove_file(&target);
                budget
                    .take_limit_error()
                    .map_or(Err(R7zError::Io(io_err)), |limit_err| {
                        callback_error = Some(limit_err);
                        Err(R7zError::Cancelled)
                    })
            }
        }
    });

    if let Some(err) = callback_error {
        return Err(err);
    }

    match stream_result {
        Ok(()) => Ok(counters),
        Err(R7zError::PasswordRequired) => Err(ArchiveError::PasswordRequired),
        Err(error) if password.is_some() && is_7z_wrong_password_error(&error) => {
            Err(ArchiveError::WrongPassword)
        }
        Err(R7zError::WrongPassword) => Err(ArchiveError::WrongPassword),
        Err(R7zError::Io(io_err)) => Err(ArchiveError::Io(io_err)),
        Err(error) => Err(ArchiveError::Extraction(format!(
            "7z extraction failed: {error}"
        ))),
    }
}

const fn is_rar_special_unix_mode(host_os: u64, attributes: u64) -> Option<&'static str> {
    if host_os != 1 {
        return None;
    }
    let file_type = attributes & 0o170_000;
    match file_type {
        0o120_000 => Some("symlink"),
        0o060_000 => Some("block device"),
        0o020_000 => Some("character device"),
        0o010_000 => Some("fifo"),
        _ => None,
    }
}

fn extract_rar(
    primary: &Path,
    dest_root: &Path,
    passwords: &[String],
    budget: &mut ExtractionBudget,
) -> Result<ExtractionCounters, ArchiveError> {
    let attempts = candidate_passwords(passwords);
    let mut saw_password_needed = false;

    for (attempt_idx, password) in attempts.iter().copied().enumerate() {
        let mut open_opts = RarOpenOptions::new();
        if let Some(pw) = password {
            open_opts = open_opts.password(pw);
        } else {
            open_opts = open_opts.without_password();
        }

        let mut reader = match RarArchiveReader::open_with(primary, open_opts) {
            Ok(reader) => reader,
            Err(RarError::Encrypted(_) | RarError::WrongPassword) => {
                saw_password_needed = true;
                continue;
            }
            Err(RarError::Io(io_err)) => return Err(ArchiveError::Io(io_err)),
            Err(error) => {
                return Err(ArchiveError::Extraction(format!(
                    "RAR open failed: {error}"
                )));
            }
        };

        let mut attempt_budget = budget.clone();
        match extract_rar_opened(
            &mut reader,
            dest_root,
            password.is_some(),
            &mut attempt_budget,
        ) {
            Ok(counters) => {
                *budget = attempt_budget;
                return Ok(counters);
            }
            Err(ArchiveError::PasswordRequired | ArchiveError::WrongPassword) => {
                saw_password_needed = true;
                if attempt_idx + 1 == attempts.len() {
                    return Err(if passwords.is_empty() {
                        ArchiveError::PasswordRequired
                    } else {
                        ArchiveError::WrongPassword
                    });
                }
            }
            Err(other) => return Err(other),
        }
    }

    Err(if saw_password_needed && !passwords.is_empty() {
        ArchiveError::WrongPassword
    } else {
        ArchiveError::PasswordRequired
    })
}

fn extract_rar_opened(
    reader: &mut RarArchiveReader,
    dest_root: &Path,
    has_password: bool,
    budget: &mut ExtractionBudget,
) -> Result<ExtractionCounters, ArchiveError> {
    // Collect entry metadata up front so we can validate paths/types before mutating the filesystem.
    let mut items = Vec::new();
    for entry_ref in reader.entries() {
        let meta = entry_ref.metadata();
        let name = meta.name().to_string();
        if let Some(kind) = is_rar_special_unix_mode(meta.host_os(), meta.attributes()) {
            return Err(ArchiveError::UnsupportedEntryType { path: name, kind });
        }
        let target = safe_extract_path(dest_root, &name)?;
        items.push((entry_ref.id(), target, meta.is_dir(), meta.is_encrypted()));
    }

    let mut counters = ExtractionCounters::default();
    for (id, target, is_dir, is_encrypted) in items {
        if is_dir {
            ensure_directory(dest_root, &target)?;
            counters.directories_created += 1;
            continue;
        }
        if is_encrypted && !has_password {
            return Err(ArchiveError::PasswordRequired);
        }

        let file = safe_create_file(dest_root, &target)?;
        let mut writer = BoundedExtractWriter::new(file, budget);
        match reader.copy_entry_to_with_options(id, &mut writer, RarExtractOptions::default()) {
            Ok(_) => {
                counters.files_extracted += 1;
            }
            Err(err) => {
                drop(writer);
                let _ = fs::remove_file(&target);
                if let Some(limit_err) = budget.take_limit_error() {
                    return Err(limit_err);
                }
                match err {
                    RarError::Encrypted(_) => return Err(ArchiveError::PasswordRequired),
                    RarError::WrongPassword => return Err(ArchiveError::WrongPassword),
                    RarError::Crc { .. } | RarError::HashMismatch { .. } | RarError::Format(_)
                        if is_encrypted =>
                    {
                        return Err(ArchiveError::WrongPassword);
                    }
                    RarError::Io(io_err) => return Err(ArchiveError::Io(io_err)),
                    other => {
                        return Err(ArchiveError::Extraction(format!(
                            "RAR extraction failed: {other}"
                        )));
                    }
                }
            }
        }
    }

    Ok(counters)
}

fn extract_zip(
    volumes: &[PathBuf],
    dest_root: &Path,
    passwords: &[String],
    budget: &mut ExtractionBudget,
) -> Result<ExtractionCounters, ArchiveError> {
    if volumes.len() == 1 {
        let file = File::open(&volumes[0])?;
        extract_zip_reader(file, dest_root, passwords, budget)
    } else {
        let reader = MultiVolumeReader::open(volumes)?;
        extract_zip_reader(reader, dest_root, passwords, budget)
    }
}

fn extract_zip_reader<R: Read + io::Seek>(
    reader: R,
    dest_root: &Path,
    passwords: &[String],
    budget: &mut ExtractionBudget,
) -> Result<ExtractionCounters, ArchiveError> {
    let mut archive = ZipArchive::new(reader)
        .map_err(|error| ArchiveError::Extraction(format!("ZIP open failed: {error}")))?;
    let entry_count = archive.len();
    let mut counters = ExtractionCounters::default();

    // First pass: validate all entry names and reject symlinks before writing files.
    for index in 0..entry_count {
        let name = archive
            .name_for_index(index)
            .ok_or_else(|| ArchiveError::Extraction(format!("missing ZIP entry {index}")))?
            .map_err(|error| ArchiveError::Extraction(format!("invalid ZIP entry name: {error}")))?
            .into_owned();
        let _ = safe_extract_path(dest_root, &name)?;
    }

    let attempts = candidate_passwords(passwords);
    let mut preferred_password_idx: usize = 0;

    for index in 0..entry_count {
        preferred_password_idx = extract_zip_entry(
            &mut archive,
            index,
            dest_root,
            &attempts,
            preferred_password_idx,
            !passwords.is_empty(),
            budget,
            &mut counters,
        )?;
    }

    Ok(counters)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Per-entry ZIP extraction coordinates archive, password candidates, budget, and counters"
)]
fn extract_zip_entry<R: Read + io::Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
    dest_root: &Path,
    attempts: &[Option<&str>],
    preferred_password_idx: usize,
    has_configured_passwords: bool,
    budget: &mut ExtractionBudget,
    counters: &mut ExtractionCounters,
) -> Result<usize, ArchiveError> {
    let mut saw_password_needed = false;

    let mut order = Vec::with_capacity(attempts.len());
    order.push(preferred_password_idx);
    for candidate_idx in 0..attempts.len() {
        if candidate_idx != preferred_password_idx {
            order.push(candidate_idx);
        }
    }

    for candidate_idx in order {
        let password = attempts[candidate_idx];
        let entry_result = match password {
            None => archive.by_index(index),
            Some(pw) => archive.by_index_decrypt(index, pw.as_bytes()),
        };

        let mut entry = match entry_result {
            Ok(entry) => entry,
            Err(ZipError::UnsupportedArchive(msg)) if msg == ZipError::PASSWORD_REQUIRED => {
                saw_password_needed = true;
                continue;
            }
            Err(ZipError::InvalidPassword) => {
                saw_password_needed = true;
                continue;
            }
            Err(ZipError::Io(io_err)) => return Err(ArchiveError::Io(io_err)),
            Err(error) => {
                return Err(ArchiveError::Extraction(format!(
                    "ZIP entry open failed: {error}"
                )));
            }
        };

        let entry_name = entry
            .name()
            .map_err(|error| ArchiveError::Extraction(format!("invalid ZIP entry name: {error}")))?
            .into_owned();
        if entry.is_symlink() {
            return Err(ArchiveError::UnsupportedEntryType {
                path: entry_name,
                kind: "symlink",
            });
        }

        let target = safe_extract_path(dest_root, &entry_name)?;
        if entry.is_dir() {
            ensure_directory(dest_root, &target)?;
            counters.directories_created += 1;
            return Ok(candidate_idx);
        }

        let file = safe_create_file(dest_root, &target)?;
        let mut attempt_budget = budget.clone();
        let mut writer = BoundedExtractWriter::new(file, &mut attempt_budget);
        match io::copy(&mut entry, &mut writer) {
            Ok(_) => {
                drop(writer);
                *budget = attempt_budget;
                counters.files_extracted += 1;
                return Ok(candidate_idx);
            }
            Err(io_err) => {
                drop(writer);
                let _ = fs::remove_file(&target);
                if let Some(limit_err) = attempt_budget.take_limit_error() {
                    return Err(limit_err);
                }
                if password.is_some() && matches_io_decryption_failure(&io_err) {
                    saw_password_needed = true;
                    continue;
                }
                return Err(ArchiveError::Io(io_err));
            }
        }
    }

    Err(if saw_password_needed && has_configured_passwords {
        ArchiveError::WrongPassword
    } else {
        ArchiveError::PasswordRequired
    })
}

fn matches_io_decryption_failure(err: &io::Error) -> bool {
    let kind = err.kind();
    kind == io::ErrorKind::InvalidData
        || kind == io::ErrorKind::InvalidInput
        || kind == io::ErrorKind::UnexpectedEof
}

fn extract_tar_reader<R: Read>(
    reader: R,
    dest_root: &Path,
    budget: &mut ExtractionBudget,
) -> Result<ExtractionCounters, ArchiveError> {
    let mut archive = TarArchive::new(reader);
    let mut counters = ExtractionCounters::default();

    let entries = archive
        .entries()
        .map_err(|error| ArchiveError::Extraction(format!("TAR read failed: {error}")))?;

    for entry_result in entries {
        let mut entry = entry_result
            .map_err(|error| ArchiveError::Extraction(format!("TAR entry error: {error}")))?;
        let entry_type = entry.header().entry_type();
        let raw_path = entry
            .path()
            .map_err(|error| ArchiveError::Extraction(format!("TAR path error: {error}")))?
            .to_string_lossy()
            .into_owned();

        match entry_type {
            TarEntryType::Symlink => {
                return Err(ArchiveError::UnsupportedEntryType {
                    path: raw_path,
                    kind: "symlink",
                });
            }
            TarEntryType::Link => {
                return Err(ArchiveError::UnsupportedEntryType {
                    path: raw_path,
                    kind: "hardlink",
                });
            }
            TarEntryType::Char => {
                return Err(ArchiveError::UnsupportedEntryType {
                    path: raw_path,
                    kind: "character device",
                });
            }
            TarEntryType::Block => {
                return Err(ArchiveError::UnsupportedEntryType {
                    path: raw_path,
                    kind: "block device",
                });
            }
            TarEntryType::Fifo => {
                return Err(ArchiveError::UnsupportedEntryType {
                    path: raw_path,
                    kind: "fifo",
                });
            }
            TarEntryType::XGlobalHeader
            | TarEntryType::XHeader
            | TarEntryType::GNULongName
            | TarEntryType::GNULongLink
            | TarEntryType::GNUSparse => {}
            TarEntryType::Directory => {
                let target = safe_extract_path(dest_root, &raw_path)?;
                ensure_directory(dest_root, &target)?;
                counters.directories_created += 1;
            }
            TarEntryType::Regular | TarEntryType::Continuous => {
                let target = safe_extract_path(dest_root, &raw_path)?;
                let file = safe_create_file(dest_root, &target)?;
                let mut writer = BoundedExtractWriter::new(file, budget);
                match io::copy(&mut entry, &mut writer) {
                    Ok(_) => {
                        counters.files_extracted += 1;
                    }
                    Err(io_err) => {
                        drop(writer);
                        let _ = fs::remove_file(&target);
                        if let Some(limit_err) = budget.take_limit_error() {
                            return Err(limit_err);
                        }
                        return Err(ArchiveError::Io(io_err));
                    }
                }
            }
            _ => {
                return Err(ArchiveError::UnsupportedEntryType {
                    path: raw_path,
                    kind: "special entry",
                });
            }
        }
    }

    Ok(counters)
}
