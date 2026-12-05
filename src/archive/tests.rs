use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;
use r7z::{ArchiveBuilder, ArchiveOptions, EncryptionOptions, EntryMeta};
use rar_rs::{
    ArchiveWriter as RarWriter, EntryWriteOptions as RarEntryOptions,
    WriterOptions as RarWriterOptions,
};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use super::volumes::group_archive_volumes;
use super::{
    ArchiveError, ArchiveFormat, ArchiveLimits, BoundedExtractWriter, ExtractionBudget,
    detect_format, extract_archive, extract_group, extract_package_archives, safe_extract_path,
};
use crate::config::ArchiveConfig;

fn make_tar_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for &(name, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, name, data).unwrap();
    }
    builder.into_inner().unwrap()
}

#[test]
fn extracts_7z_and_split_7z_volumes_with_r7z() {
    let dir = tempfile::tempdir().unwrap();
    let payload = b"pure-rust 7z payload via mjc/r7z".repeat(64);
    let archive_bytes = ArchiveBuilder::new()
        .add_file("nested/hello.txt", &payload)
        .add_file("readme.md", b"hello 7z")
        .build()
        .unwrap();

    // 1. Standalone .7z
    let single = dir.path().join("sample.7z");
    fs::write(&single, &archive_bytes).unwrap();
    let out_single = dir.path().join("out_single");
    let summary = extract_archive(&single, &out_single, &[], ArchiveLimits::default()).unwrap();
    assert_eq!(summary.format, ArchiveFormat::SevenZip);
    assert_eq!(summary.files_extracted, 2);
    assert_eq!(
        fs::read(out_single.join("nested/hello.txt")).unwrap(),
        payload
    );
    assert_eq!(fs::read(out_single.join("readme.md")).unwrap(), b"hello 7z");

    // 2. Split .7z.001 + .7z.002 streamed via MultiVolumeReader
    let mid = archive_bytes.len() / 2;
    let vol1 = dir.path().join("split.7z.001");
    let vol2 = dir.path().join("split.7z.002");
    fs::write(&vol1, &archive_bytes[..mid]).unwrap();
    fs::write(&vol2, &archive_bytes[mid..]).unwrap();

    let groups = group_archive_volumes(&[vol2.clone(), vol1.clone()]);
    assert_eq!(groups.len(), 1);
    assert!(groups[0].is_complete());
    assert_eq!(groups[0].volumes, vec![vol1, vol2]);

    let out_split = dir.path().join("out_split");
    let split_summary = extract_group(
        &groups[0],
        &out_split,
        true,
        &[],
        ArchiveLimits::default(),
        false,
    )
    .unwrap();
    assert_eq!(
        fs::canonicalize(&split_summary.destination).unwrap(),
        fs::canonicalize(out_split.join("split")).unwrap()
    );
    assert_eq!(
        fs::read(split_summary.destination.join("nested/hello.txt")).unwrap(),
        payload
    );
}

#[test]
fn extracts_encrypted_7z_using_password_bank() {
    let dir = tempfile::tempdir().unwrap();
    let opts = ArchiveOptions {
        encryption: Some(EncryptionOptions::default_for_password("correct-horse")),
        ..ArchiveOptions::default()
    };
    let bytes = ArchiveBuilder::new()
        .options(opts)
        .add_file("secret.txt", b"top secret 7z")
        .build()
        .unwrap();
    let archive_path = dir.path().join("locked.7z");
    fs::write(&archive_path, bytes).unwrap();

    let out = dir.path().join("out");
    let err = extract_archive(&archive_path, &out, &[], ArchiveLimits::default()).unwrap_err();
    assert!(matches!(err, ArchiveError::PasswordRequired));

    let wrong = extract_archive(
        &archive_path,
        &out,
        &["nope".to_string()],
        ArchiveLimits::default(),
    )
    .unwrap_err();
    assert!(
        matches!(wrong, ArchiveError::WrongPassword),
        "expected WrongPassword, got {wrong:?}"
    );

    let summary = extract_archive(
        &archive_path,
        &out,
        &["wrong-1".to_string(), "correct-horse".to_string()],
        ArchiveLimits::default(),
    )
    .unwrap();
    assert_eq!(summary.files_extracted, 1);
    assert_eq!(fs::read(out.join("secret.txt")).unwrap(), b"top secret 7z");
}

#[test]
fn extracts_rar5_encrypted_and_multi_volume_rar() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Encrypted RAR5 with password bank fallback
    let rar_path = dir.path().join("locked.rar");
    let mut writer = RarWriter::create_with(
        &rar_path,
        RarWriterOptions::new()
            .password("rar-secret")
            .encrypt_headers(true)
            .kdf_strength(8),
    )
    .unwrap();
    writer
        .add_bytes(
            "docs/note.txt",
            b"hello from rar-rs",
            RarEntryOptions::new(),
        )
        .unwrap();
    writer.finish().unwrap();

    let out = dir.path().join("out_rar");
    let err = extract_archive(&rar_path, &out, &[], ArchiveLimits::default()).unwrap_err();
    assert!(matches!(
        err,
        ArchiveError::PasswordRequired | ArchiveError::WrongPassword
    ));

    let summary = extract_archive(
        &rar_path,
        &out,
        &["wrong".to_string(), "rar-secret".to_string()],
        ArchiveLimits::default(),
    )
    .unwrap();
    assert_eq!(summary.format, ArchiveFormat::Rar);
    assert_eq!(summary.files_extracted, 1);
    assert_eq!(
        fs::read(out.join("docs/note.txt")).unwrap(),
        b"hello from rar-rs"
    );

    // 2. Multi-volume RAR5 (.part1.rar + .part2.rar) with incompressible payload
    let multi_base = dir.path().join("multi.rar");
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let big_payload: Vec<u8> = (0..160_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state & 0xFF) as u8
        })
        .collect();
    let mut mv_writer =
        RarWriter::create_with(&multi_base, RarWriterOptions::new().volume_size(64 * 1024))
            .unwrap();
    mv_writer
        .add_bytes("blob.bin", &big_payload, RarEntryOptions::new())
        .unwrap();
    let report = mv_writer.finish().unwrap();
    assert!(
        report.volume_paths().len() >= 2,
        "expected multi-volume RAR output, got {:?}",
        report.volume_paths()
    );

    let groups = group_archive_volumes(report.volume_paths());
    assert_eq!(groups.len(), 1);
    assert!(groups[0].is_complete());

    let out_mv = dir.path().join("out_mv");
    let mv_summary = extract_group(
        &groups[0],
        &out_mv,
        true,
        &[],
        ArchiveLimits::default(),
        false,
    )
    .unwrap();
    assert_eq!(
        fs::read(mv_summary.destination.join("blob.bin")).unwrap(),
        big_payload
    );
}

#[test]
fn extracts_zip_and_aes_encrypted_zip_with_zlib_rs() {
    let dir = tempfile::tempdir().unwrap();
    let zip_path = dir.path().join("bundle.zip");
    {
        let file = File::create(&zip_path).unwrap();
        let mut zw = ZipWriter::new(file);
        let opts = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .with_aes_encryption(zip::AesMode::Aes256, "zip-pass");
        zw.start_file("sub/file.txt", opts).unwrap();
        zw.write_all(b"aes encrypted zip via zlib-rs").unwrap();
        zw.finish().unwrap();
    }

    let out = dir.path().join("out_zip");
    let err = extract_archive(&zip_path, &out, &[], ArchiveLimits::default()).unwrap_err();
    assert!(matches!(err, ArchiveError::PasswordRequired));

    let summary = extract_archive(
        &zip_path,
        &out,
        &["bad".to_string(), "zip-pass".to_string()],
        ArchiveLimits::default(),
    )
    .unwrap();
    assert_eq!(summary.format, ArchiveFormat::Zip);
    assert_eq!(summary.files_extracted, 1);
    assert_eq!(
        fs::read(out.join("sub/file.txt")).unwrap(),
        b"aes encrypted zip via zlib-rs"
    );
}

#[test]
fn extracts_tar_tar_gz_tar_zst_and_tar_xz() {
    let dir = tempfile::tempdir().unwrap();
    let tar_bytes = make_tar_bytes(&[("dir/a.txt", b"alpha"), ("b.txt", b"beta")]);

    // .tar
    let tar_path = dir.path().join("test.tar");
    fs::write(&tar_path, &tar_bytes).unwrap();
    let out_tar = dir.path().join("out_tar");
    let s = extract_archive(&tar_path, &out_tar, &[], ArchiveLimits::default()).unwrap();
    assert_eq!(s.format, ArchiveFormat::Tar);
    assert_eq!(fs::read(out_tar.join("dir/a.txt")).unwrap(), b"alpha");

    // .tar.gz (flate2 zlib-rs)
    let gz_path = dir.path().join("test.tar.gz");
    {
        let mut enc = GzEncoder::new(File::create(&gz_path).unwrap(), Compression::fast());
        enc.write_all(&tar_bytes).unwrap();
        enc.finish().unwrap();
    }
    let out_gz = dir.path().join("out_gz");
    let s = extract_archive(&gz_path, &out_gz, &[], ArchiveLimits::default()).unwrap();
    assert_eq!(s.format, ArchiveFormat::TarGz);
    assert_eq!(fs::read(out_gz.join("b.txt")).unwrap(), b"beta");

    // .tar.xz (lzma-rust2)
    let xz_path = dir.path().join("test.tar.xz");
    {
        let mut enc = lzma_rust2::XzWriter::new(
            File::create(&xz_path).unwrap(),
            lzma_rust2::XzOptions::default(),
        )
        .unwrap();
        enc.write_all(&tar_bytes).unwrap();
        enc.finish().unwrap();
    }
    let out_lzma_xz = dir.path().join("out_xz");
    let s = extract_archive(&xz_path, &out_lzma_xz, &[], ArchiveLimits::default()).unwrap();
    assert_eq!(s.format, ArchiveFormat::TarXz);
    assert_eq!(fs::read(out_lzma_xz.join("dir/a.txt")).unwrap(), b"alpha");

    // .tar.zst (minimal valid raw-block Zstd frame containing tar_bytes, decoded by ruzstd)
    let zst_path = dir.path().join("test.tar.zst");
    fs::write(&zst_path, build_uncompressed_zstd_frame(&tar_bytes)).unwrap();
    let out_zst = dir.path().join("out_zst");
    let s = extract_archive(&zst_path, &out_zst, &[], ArchiveLimits::default()).unwrap();
    assert_eq!(s.format, ArchiveFormat::TarZst);
    assert_eq!(fs::read(out_zst.join("b.txt")).unwrap(), b"beta");
}

/// Encodes arbitrary bytes as a valid RFC 8878 Zstandard frame using raw blocks
/// (`block_type = 0`) so we can exercise `ruzstd::decoding::StreamingDecoder`
/// without pulling in a zstd encoder dependency.
fn build_uncompressed_zstd_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 32);
    // Magic number: 0xFD2FB528 little-endian
    out.extend_from_slice(&0xFD2F_B528_u32.to_le_bytes());
    // Frame_Header_Descriptor: Single_Segment_Flag=1 (bit 5), 4-byte FCS -> 0xA0.
    out.push(0xA0);
    let payload_len = u32::try_from(payload.len()).expect("test payload fits in u32");
    out.extend_from_slice(&payload_len.to_le_bytes());
    let chunk_size = 64 * 1024;
    let total_chunks = payload.len().div_ceil(chunk_size).max(1);
    for (i, chunk) in payload.chunks(chunk_size).enumerate() {
        let is_last = u32::from(i + 1 == total_chunks);
        let chunk_len = u32::try_from(chunk.len()).expect("chunk fits in u32");
        let header = is_last | (chunk_len << 3);
        out.push((header & 0xFF) as u8);
        out.push(((header >> 8) & 0xFF) as u8);
        out.push(((header >> 16) & 0xFF) as u8);
        out.extend_from_slice(chunk);
    }
    out
}

#[test]
fn volume_grouping_detects_missing_parts_and_orders_sets() {
    let paths = vec![
        PathBuf::from("/dl/show.part03.rar"),
        PathBuf::from("/dl/show.part01.rar"),
        PathBuf::from("/dl/legacy.r01"),
        PathBuf::from("/dl/legacy.rar"),
        PathBuf::from("/dl/legacy.r00"),
        PathBuf::from("/dl/split.7z.002"),
        PathBuf::from("/dl/split.7z.001"),
        PathBuf::from("/dl/notes.txt"),
    ];
    let groups = group_archive_volumes(&paths);
    assert_eq!(groups.len(), 3);

    let show = groups.iter().find(|g| g.stem == "show").unwrap();
    assert!(!show.is_complete());
    assert_eq!(show.missing_part, Some(2));

    let legacy = groups.iter().find(|g| g.stem == "legacy").unwrap();
    assert!(legacy.is_complete());
    assert_eq!(legacy.primary, PathBuf::from("/dl/legacy.rar"));
    assert_eq!(legacy.volumes.len(), 3);

    let seven_z = groups.iter().find(|g| g.stem == "split").unwrap();
    assert!(seven_z.is_complete());
    assert_eq!(seven_z.primary, PathBuf::from("/dl/split.7z.001"));
    assert_eq!(seven_z.volumes.len(), 2);
}

#[test]
fn rejects_zip_slip_symlinks_and_zip_bombs() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("dest");
    fs::create_dir_all(&dest).unwrap();

    // 1. Path traversal / absolute / Windows drive rejection
    for evil in [
        "../escape.txt",
        "a/../../escape.txt",
        "/etc/passwd",
        "C:/Windows/win.ini",
        "foo\\..\\..\\escape.txt",
    ] {
        assert!(
            matches!(
                safe_extract_path(&dest, evil),
                Err(ArchiveError::UnsafePath(_))
            ),
            "expected UnsafePath for {evil:?}"
        );
    }

    // 2. 7z symlink rejection
    let symlink_7z = dir.path().join("link.7z");
    let bytes = ArchiveBuilder::new()
        .add_symlink("evil_link", "/etc/passwd", EntryMeta::symlink())
        .build()
        .unwrap();
    fs::write(&symlink_7z, bytes).unwrap();
    let err = extract_archive(&symlink_7z, &dest, &[], ArchiveLimits::default()).unwrap_err();
    assert!(matches!(
        err,
        ArchiveError::UnsupportedEntryType {
            kind: "symlink",
            ..
        }
    ));

    // 3. TAR symlink rejection
    let symlink_tar = dir.path().join("link.tar");
    {
        let mut builder = tar::Builder::new(File::create(&symlink_tar).unwrap());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_cksum();
        builder
            .append_link(&mut header, "evil_link", "/etc/passwd")
            .unwrap();
        builder.finish().unwrap();
    }
    let err = extract_archive(&symlink_tar, &dest, &[], ArchiveLimits::default()).unwrap_err();
    assert!(matches!(
        err,
        ArchiveError::UnsupportedEntryType {
            kind: "symlink",
            ..
        }
    ));

    // 4. Zip-bomb byte limit abort
    let bomb_zip = dir.path().join("bomb.zip");
    {
        let mut zw = ZipWriter::new(File::create(&bomb_zip).unwrap());
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zw.start_file("zeros.bin", opts).unwrap();
        zw.write_all(&vec![0_u8; 64 * 1024]).unwrap();
        zw.finish().unwrap();
    }
    let err = extract_archive(
        &bomb_zip,
        &dest,
        &[],
        ArchiveLimits {
            max_extracted_bytes: 16 * 1024,
            max_compression_ratio: 0,
        },
    )
    .unwrap_err();
    assert!(matches!(err, ArchiveError::SizeLimitExceeded { .. }));
    assert!(
        !dest.join("zeros.bin").exists(),
        "partial bomb file should be removed"
    );

    // 5. Zip-bomb compression ratio abort
    let mut budget = ExtractionBudget::new(
        ArchiveLimits {
            max_extracted_bytes: 0,
            max_compression_ratio: 10,
        },
        100,
    )
    .with_ratio_min_bytes(512);
    let mut sink = Vec::new();
    {
        let mut writer = BoundedExtractWriter::new(&mut sink, &mut budget);
        let write_res = writer.write_all(&[0_u8; 2048]);
        assert!(write_res.is_err());
    }
    assert!(matches!(
        budget.take_limit_error(),
        Some(ArchiveError::CompressionRatioExceeded { .. })
    ));
}

#[test]
fn delete_after_extract_is_opt_in_and_preserves_volumes_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let archive_path = dir.path().join("pkg.zip");
    {
        let mut zw = ZipWriter::new(File::create(&archive_path).unwrap());
        let opts = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .with_aes_encryption(zip::AesMode::Aes256, "pw");
        zw.start_file("ok.txt", opts).unwrap();
        zw.write_all(b"ok").unwrap();
        zw.finish().unwrap();
    }

    // Failure with delete_after_extract=true MUST NOT delete archive!
    let mut cfg = ArchiveConfig {
        auto_extract: true,
        delete_after_extract: true,
        extract_into_subfolder: true,
        ..ArchiveConfig::default()
    };
    let failed = extract_package_archives(
        std::slice::from_ref(&archive_path),
        dir.path(),
        &cfg,
        &["wrong".to_string()],
    );
    assert_eq!(failed.len(), 1);
    assert!(failed[0].1.is_err());
    assert!(
        archive_path.exists(),
        "failed extraction must preserve archive"
    );

    // Success with delete_after_extract=false preserves archive
    cfg.delete_after_extract = false;
    let kept = extract_package_archives(
        std::slice::from_ref(&archive_path),
        dir.path(),
        &cfg,
        &["pw".to_string()],
    );
    assert_eq!(kept[0].1.as_ref().unwrap().volumes_deleted, 0);
    assert!(archive_path.exists());
    assert_eq!(fs::read(dir.path().join("pkg/ok.txt")).unwrap(), b"ok");

    // Success with delete_after_extract=true deletes archive
    cfg.delete_after_extract = true;
    let deleted = extract_package_archives(
        std::slice::from_ref(&archive_path),
        dir.path(),
        &cfg,
        &["pw".to_string()],
    );
    assert_eq!(deleted[0].1.as_ref().unwrap().volumes_deleted, 1);
    assert!(!archive_path.exists());
}

#[test]
fn detects_format_by_extension_and_magic_bytes() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        detect_format(Path::new("a.tar.gz")),
        Some(ArchiveFormat::TarGz)
    );
    assert_eq!(
        detect_format(Path::new("a.tgz")),
        Some(ArchiveFormat::TarGz)
    );
    assert_eq!(
        detect_format(Path::new("a.tar.zst")),
        Some(ArchiveFormat::TarZst)
    );
    assert_eq!(
        detect_format(Path::new("a.tar.xz")),
        Some(ArchiveFormat::TarXz)
    );
    assert_eq!(
        detect_format(Path::new("a.7z.001")),
        Some(ArchiveFormat::SevenZip)
    );

    // Magic bytes detection on extensionless file
    let magic_7z = dir.path().join("extensionless");
    fs::write(&magic_7z, [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C, 0x00, 0x04]).unwrap();
    assert_eq!(detect_format(&magic_7z), Some(ArchiveFormat::SevenZip));
}
