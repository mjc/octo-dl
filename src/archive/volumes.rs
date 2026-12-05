//! Multi-part archive volume grouping and sequential seekable reader.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::ArchiveFormat;

/// A logical archive (single file or ordered multi-volume set) ready to inspect or extract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveGroup {
    /// Archive container format.
    pub format: ArchiveFormat,
    /// Base display stem used for subfolder naming (e.g. `"release"` for `release.part01.rar`).
    pub stem: String,
    /// Primary volume path passed to archive readers (e.g. `foo.part01.rar`, `foo.rar`, `foo.7z.001`).
    pub primary: PathBuf,
    /// All volumes belonging to this archive in logical order.
    pub volumes: Vec<PathBuf>,
    /// Missing 1-based volume index if the set is incomplete (e.g. `Some(2)` when part 2 is absent).
    pub missing_part: Option<u32>,
}

impl ArchiveGroup {
    /// Returns `true` when every expected volume in the set is present.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.missing_part.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct GroupKey {
    parent: PathBuf,
    stem_lower: String,
    kind: MultiVolumeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MultiVolumeKind {
    RarPart,
    RarLegacy,
    SevenZipSplit,
    ZipSplit,
}

#[derive(Debug)]
struct VolumeCandidate {
    parent: PathBuf,
    stem: String,
    stem_lower: String,
    kind: MultiVolumeKind,
    /// Order index:
    /// - `RarPart`: 1-based part number (`part01` -> 1)
    /// - `RarLegacy`: 0 for `.rar`, 1 for `.r00`, 2 for `.r01`, ...
    /// - `SevenZipSplit`: 1-based number (`.001` -> 1)
    /// - `ZipSplit`: 1-based for `.z01`..`.zNN`, `u32::MAX` for final `.zip`
    index: u32,
    path: PathBuf,
}

/// Groups a list of file paths into logical single-file and multi-volume archives.
///
/// Non-archive files are ignored. Multi-volume sets are validated for contiguous
/// numbering so premature extraction is refused if a part is missing.
#[must_use]
pub fn group_archive_volumes(paths: &[PathBuf]) -> Vec<ArchiveGroup> {
    let mut multi: BTreeMap<GroupKey, (String, BTreeMap<u32, PathBuf>)> = BTreeMap::new();
    let mut singles: Vec<ArchiveGroup> = Vec::new();

    for path in paths {
        if let Some(candidate) = classify_multi_volume(path) {
            let key = GroupKey {
                parent: candidate.parent,
                stem_lower: candidate.stem_lower,
                kind: candidate.kind,
            };
            let entry = multi
                .entry(key)
                .or_insert_with(|| (candidate.stem, BTreeMap::new()));
            entry.1.insert(candidate.index, candidate.path);
            continue;
        }

        if let Some((format, stem)) = classify_standalone(path) {
            singles.push(ArchiveGroup {
                format,
                stem,
                primary: path.clone(),
                volumes: vec![path.clone()],
                missing_part: None,
            });
        }
    }

    // Reconcile standalone `.rar` / `.zip` files that actually anchor a legacy `.r00` or `.z01` set.
    let mut result = Vec::with_capacity(multi.len() + singles.len());
    let mut consumed_singles = Vec::new();
    for (idx, single) in singles.iter().enumerate() {
        let Some(parent) = single.primary.parent() else {
            continue;
        };
        let parent_buf = parent.to_path_buf();
        let stem_lower = single.stem.to_ascii_lowercase();
        match single.format {
            ArchiveFormat::Rar => {
                let key = GroupKey {
                    parent: parent_buf,
                    stem_lower,
                    kind: MultiVolumeKind::RarLegacy,
                };
                if let Some((_, parts)) = multi.get_mut(&key) {
                    parts.insert(0, single.primary.clone());
                    consumed_singles.push(idx);
                }
            }
            ArchiveFormat::Zip => {
                let key = GroupKey {
                    parent: parent_buf,
                    stem_lower,
                    kind: MultiVolumeKind::ZipSplit,
                };
                if let Some((_, parts)) = multi.get_mut(&key) {
                    parts.insert(u32::MAX, single.primary.clone());
                    consumed_singles.push(idx);
                }
            }
            ArchiveFormat::SevenZip
            | ArchiveFormat::Tar
            | ArchiveFormat::TarGz
            | ArchiveFormat::TarZst
            | ArchiveFormat::TarXz => {}
        }
    }

    for (idx, single) in singles.into_iter().enumerate() {
        if !consumed_singles.contains(&idx) {
            result.push(single);
        }
    }

    for (key, (stem, parts)) in multi {
        result.push(finalize_multi_group(key.kind, stem, &parts));
    }

    result.sort_by(|left, right| left.primary.cmp(&right.primary));
    result
}

fn finalize_multi_group(
    kind: MultiVolumeKind,
    stem: String,
    parts: &BTreeMap<u32, PathBuf>,
) -> ArchiveGroup {
    match kind {
        MultiVolumeKind::RarPart => {
            let missing_part = find_missing_one_based(parts);
            let volumes: Vec<PathBuf> = parts.values().cloned().collect();
            let primary = parts.get(&1).cloned().unwrap_or_else(|| volumes[0].clone());
            ArchiveGroup {
                format: ArchiveFormat::Rar,
                stem,
                primary,
                volumes,
                missing_part,
            }
        }
        MultiVolumeKind::RarLegacy => {
            let missing_part = if parts.contains_key(&0) {
                let max_idx = parts.keys().next_back().copied().unwrap_or(0);
                (1..=max_idx)
                    .find(|expected| !parts.contains_key(expected))
                    .map(|idx| idx + 1)
            } else {
                Some(1)
            };
            let volumes: Vec<PathBuf> = parts.values().cloned().collect();
            let primary = parts.get(&0).cloned().unwrap_or_else(|| volumes[0].clone());
            ArchiveGroup {
                format: ArchiveFormat::Rar,
                stem,
                primary,
                volumes,
                missing_part,
            }
        }
        MultiVolumeKind::SevenZipSplit => {
            let missing_part = find_missing_one_based(parts);
            let volumes: Vec<PathBuf> = parts.values().cloned().collect();
            let primary = parts.get(&1).cloned().unwrap_or_else(|| volumes[0].clone());
            ArchiveGroup {
                format: ArchiveFormat::SevenZip,
                stem,
                primary,
                volumes,
                missing_part,
            }
        }
        MultiVolumeKind::ZipSplit => {
            // Split ZIP requires `.z01..zNN` contiguous AND the trailing `.zip` central directory.
            let has_zip = parts.contains_key(&u32::MAX);
            let max_z = parts
                .keys()
                .copied()
                .filter(|&k| k != u32::MAX)
                .max()
                .unwrap_or(0);
            let missing_part = if max_z == 0 {
                Some(1)
            } else if let Some(gap) = (1..=max_z).find(|expected| !parts.contains_key(expected)) {
                Some(gap)
            } else if !has_zip {
                Some(max_z.saturating_add(1))
            } else {
                None
            };
            let volumes: Vec<PathBuf> = parts.values().cloned().collect();
            let primary = parts
                .get(&u32::MAX)
                .cloned()
                .unwrap_or_else(|| volumes[0].clone());
            ArchiveGroup {
                format: ArchiveFormat::Zip,
                stem,
                primary,
                volumes,
                missing_part,
            }
        }
    }
}

fn find_missing_one_based(parts: &BTreeMap<u32, PathBuf>) -> Option<u32> {
    let max_part = parts.keys().next_back().copied().unwrap_or(0);
    if max_part == 0 {
        return Some(1);
    }
    (1..=max_part).find(|expected| !parts.contains_key(expected))
}

fn classify_multi_volume(path: &Path) -> Option<VolumeCandidate> {
    let file_name = path.file_name()?.to_str()?;
    let parent = path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    let lower = file_name.to_ascii_lowercase();

    // RAR5 / new-style: `<stem>.part01.rar`
    if let Some(before_rar) = lower.strip_suffix(".rar")
        && let Some(part_pos) = before_rar.rfind(".part")
    {
        let digits = &before_rar[part_pos + 5..];
        if !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && let Ok(part_num) = digits.parse::<u32>()
            && part_num >= 1
            && part_pos > 0
        {
            let stem = file_name[..part_pos].to_string();
            return Some(VolumeCandidate {
                parent,
                stem_lower: stem.to_ascii_lowercase(),
                stem,
                kind: MultiVolumeKind::RarPart,
                index: part_num,
                path: path.to_path_buf(),
            });
        }
    }

    // 7z split: `<stem>.7z.001`
    if let Some(dot_pos) = lower.rfind('.') {
        let ext = &lower[dot_pos + 1..];
        let before_ext = &lower[..dot_pos];
        if ext.len() >= 3
            && ext.bytes().all(|b| b.is_ascii_digit())
            && let Some(stem_lower) = before_ext.strip_suffix(".7z")
            && !stem_lower.is_empty()
            && let Ok(part_num) = ext.parse::<u32>()
            && part_num >= 1
        {
            let stem = file_name[..stem_lower.len()].to_string();
            return Some(VolumeCandidate {
                parent,
                stem_lower: stem_lower.to_string(),
                stem,
                kind: MultiVolumeKind::SevenZipSplit,
                index: part_num,
                path: path.to_path_buf(),
            });
        }

        // Legacy RAR split: `<stem>.r00`..`r99` / `.s00`..`s99`
        if ext.len() == 3
            && let Some(prefix_byte) = ext.as_bytes().first().copied()
            && (prefix_byte == b'r' || prefix_byte == b's')
            && ext[1..].bytes().all(|b| b.is_ascii_digit())
            && dot_pos > 0
            && let Ok(num) = ext[1..].parse::<u32>()
        {
            let offset = if prefix_byte == b'r' { 1 } else { 101 };
            let stem = file_name[..dot_pos].to_string();
            return Some(VolumeCandidate {
                parent,
                stem_lower: stem.to_ascii_lowercase(),
                stem,
                kind: MultiVolumeKind::RarLegacy,
                index: offset + num,
                path: path.to_path_buf(),
            });
        }

        // Split ZIP: `<stem>.z01`, `<stem>.z02`, ...
        if ext.len() >= 3
            && ext.starts_with('z')
            && ext[1..].bytes().all(|b| b.is_ascii_digit())
            && dot_pos > 0
            && let Ok(part_num) = ext[1..].parse::<u32>()
            && part_num >= 1
        {
            let stem = file_name[..dot_pos].to_string();
            return Some(VolumeCandidate {
                parent,
                stem_lower: stem.to_ascii_lowercase(),
                stem,
                kind: MultiVolumeKind::ZipSplit,
                index: part_num,
                path: path.to_path_buf(),
            });
        }
    }

    None
}

fn classify_standalone(path: &Path) -> Option<(ArchiveFormat, String)> {
    let file_name = path.file_name()?.to_str()?;
    let lower = file_name.to_ascii_lowercase();

    let suffix_table: &[(&str, ArchiveFormat)] = &[
        (".tar.gz", ArchiveFormat::TarGz),
        (".tgz", ArchiveFormat::TarGz),
        (".tar.zst", ArchiveFormat::TarZst),
        (".tzst", ArchiveFormat::TarZst),
        (".tar.xz", ArchiveFormat::TarXz),
        (".txz", ArchiveFormat::TarXz),
        (".tar", ArchiveFormat::Tar),
        (".7z", ArchiveFormat::SevenZip),
        (".rar", ArchiveFormat::Rar),
        (".zip", ArchiveFormat::Zip),
    ];

    for &(suffix, format) in suffix_table {
        if lower.ends_with(suffix) && file_name.len() > suffix.len() {
            let stem = file_name[..file_name.len() - suffix.len()].to_string();
            return Some((format, stem));
        }
    }
    None
}

/// Concatenated read + seek adapter over sequential split archive volumes.
///
/// Allows `r7z` and `zip` readers to stream split volumes (`.7z.001` + `.7z.002`,
/// or `.z01` + `.zip`) directly without creating temporary concatenated files.
pub struct MultiVolumeReader {
    volumes: Vec<VolumeSegment>,
    total_len: u64,
    position: u64,
    active_index: usize,
    active_file: Option<File>,
}

struct VolumeSegment {
    path: PathBuf,
    start: u64,
    len: u64,
}

impl MultiVolumeReader {
    /// Opens an ordered list of volume paths for sequential read/seek access.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `paths` is empty or any volume metadata cannot be read.
    pub fn open(paths: &[PathBuf]) -> io::Result<Self> {
        if paths.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "multi-volume reader requires at least one volume path",
            ));
        }

        let mut volumes = Vec::with_capacity(paths.len());
        let mut offset = 0_u64;
        for path in paths {
            let len = std::fs::metadata(path)?.len();
            volumes.push(VolumeSegment {
                path: path.clone(),
                start: offset,
                len,
            });
            offset = offset.checked_add(len).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "multi-volume total size overflow",
                )
            })?;
        }

        Ok(Self {
            volumes,
            total_len: offset,
            position: 0,
            active_index: usize::MAX,
            active_file: None,
        })
    }

    fn locate_volume(&self, pos: u64) -> Option<usize> {
        if pos >= self.total_len {
            return None;
        }
        let idx = self
            .volumes
            .partition_point(|seg| seg.start.saturating_add(seg.len) <= pos);
        (idx < self.volumes.len()).then_some(idx)
    }

    fn ensure_active_volume(&mut self, index: usize, local_offset: u64) -> io::Result<&mut File> {
        if self.active_index != index || self.active_file.is_none() {
            let mut file = File::open(&self.volumes[index].path)?;
            file.seek(SeekFrom::Start(local_offset))?;
            self.active_file = Some(file);
            self.active_index = index;
        } else if let Some(file) = self.active_file.as_mut() {
            file.seek(SeekFrom::Start(local_offset))?;
        }
        self.active_file
            .as_mut()
            .ok_or_else(|| io::Error::other("active volume handle unexpectedly absent"))
    }
}

impl Read for MultiVolumeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.position >= self.total_len {
            return Ok(0);
        }

        let Some(index) = self.locate_volume(self.position) else {
            return Ok(0);
        };
        let seg_start = self.volumes[index].start;
        let seg_len = self.volumes[index].len;
        let local_offset = self.position - seg_start;
        let remaining_in_seg = seg_len - local_offset;
        let to_read = usize::try_from(remaining_in_seg)
            .unwrap_or(buf.len())
            .min(buf.len());

        let file = self.ensure_active_volume(index, local_offset)?;
        let n = file.read(&mut buf[..to_read])?;
        self.position = self.position.saturating_add(n as u64);
        Ok(n)
    }
}

impl Seek for MultiVolumeReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target: i128 = match pos {
            SeekFrom::Start(offset) => i128::from(offset),
            SeekFrom::Current(delta) => i128::from(self.position) + i128::from(delta),
            SeekFrom::End(delta) => i128::from(self.total_len) + i128::from(delta),
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot seek before start of multi-volume archive",
            ));
        }
        let next_pos = u64::try_from(target)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek offset overflow"))?;
        self.position = next_pos;
        Ok(self.position)
    }
}
