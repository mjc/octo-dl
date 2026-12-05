//! Shared multi-volume archive filename and split-folder name heuristics.

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MultiVolumeKind {
    RarPart,
    RarLegacy,
    SevenZipSplit,
    ZipSplit,
    ZipNumericSplit,
    GenericNumericSplit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiVolumePart {
    pub stem: String,
    pub stem_lower: String,
    pub kind: MultiVolumeKind,
    /// Order index within the archive set:
    /// - `RarPart`: 1-based (`part01` -> 1)
    /// - `RarLegacy`: 0 for `.rar`, 1..=100 for `.r00`..`.r99`, 101..=200 for `.s00`..`.s99`
    /// - `SevenZipSplit`: 1-based (`.7z.001` -> 1)
    /// - `ZipSplit`: 1-based for `.z01`..`.zNN`, `u32::MAX` for `.zip`
    /// - `ZipNumericSplit`: 1-based (`.zip.001` -> 1)
    /// - `GenericNumericSplit`: 1-based (`.001` -> 1)
    pub index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveFileClassification {
    MultiVolume(MultiVolumePart),
    StandaloneRar { stem: String, stem_lower: String },
    StandaloneZip { stem: String, stem_lower: String },
}

fn classify_numeric_split(
    file_name: &str,
    dot_pos: usize,
    before_ext: &str,
    ext: &str,
) -> Option<MultiVolumePart> {
    if !ext.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let part_num = ext.parse::<u32>().ok().filter(|&n| n >= 1)?;

    if ext.len() >= 3 {
        if let Some(stem_lower) = before_ext.strip_suffix(".7z")
            && !stem_lower.is_empty()
        {
            return Some(MultiVolumePart {
                stem: file_name[..stem_lower.len()].to_string(),
                stem_lower: stem_lower.to_string(),
                kind: MultiVolumeKind::SevenZipSplit,
                index: part_num,
            });
        }
        if let Some(stem_lower) = before_ext.strip_suffix(".zip")
            && !stem_lower.is_empty()
        {
            return Some(MultiVolumePart {
                stem: file_name[..stem_lower.len()].to_string(),
                stem_lower: stem_lower.to_string(),
                kind: MultiVolumeKind::ZipNumericSplit,
                index: part_num,
            });
        }
    }

    // Generic numeric split: `<stem>.001`, `<stem>.002`, `<stem>.0001`
    // Avoid 4-digit release years like `Movie.2024` by requiring 3 digits or a leading `'0'`.
    if ext.len() == 3 || (ext.len() >= 4 && ext.starts_with('0')) {
        return Some(MultiVolumePart {
            stem: file_name[..dot_pos].to_string(),
            stem_lower: before_ext.to_string(),
            kind: MultiVolumeKind::GenericNumericSplit,
            index: part_num,
        });
    }

    None
}

/// Classifies a single file name (not a directory path) for multi-volume archive membership.
#[must_use]
pub fn classify_archive_file_name(file_name: &str) -> Option<ArchiveFileClassification> {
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
            return Some(ArchiveFileClassification::MultiVolume(MultiVolumePart {
                stem_lower: stem.to_ascii_lowercase(),
                stem,
                kind: MultiVolumeKind::RarPart,
                index: part_num,
            }));
        }
    }

    let dot_pos = lower.rfind('.')?;
    if dot_pos == 0 {
        return None;
    }
    let ext = &lower[dot_pos + 1..];
    let before_ext = &lower[..dot_pos];

    if let Some(part) = classify_numeric_split(file_name, dot_pos, before_ext, ext) {
        return Some(ArchiveFileClassification::MultiVolume(part));
    }

    // Legacy RAR split: `<stem>.r00`..`r99` / `.s00`..`s99`
    if ext.len() == 3
        && let Some(prefix_byte) = ext.as_bytes().first().copied()
        && (prefix_byte == b'r' || prefix_byte == b's')
        && ext[1..].bytes().all(|b| b.is_ascii_digit())
        && let Ok(num) = ext[1..].parse::<u32>()
    {
        let offset = if prefix_byte == b'r' { 1 } else { 101 };
        let stem = file_name[..dot_pos].to_string();
        return Some(ArchiveFileClassification::MultiVolume(MultiVolumePart {
            stem_lower: before_ext.to_string(),
            stem,
            kind: MultiVolumeKind::RarLegacy,
            index: offset + num,
        }));
    }

    // Split ZIP: `<stem>.z01`, `<stem>.z02`, ...
    if ext.len() >= 3
        && ext.starts_with('z')
        && ext[1..].bytes().all(|b| b.is_ascii_digit())
        && let Ok(part_num) = ext[1..].parse::<u32>()
        && part_num >= 1
    {
        let stem = file_name[..dot_pos].to_string();
        return Some(ArchiveFileClassification::MultiVolume(MultiVolumePart {
            stem_lower: before_ext.to_string(),
            stem,
            kind: MultiVolumeKind::ZipSplit,
            index: part_num,
        }));
    }

    if ext == "rar" {
        return Some(ArchiveFileClassification::StandaloneRar {
            stem: file_name[..dot_pos].to_string(),
            stem_lower: before_ext.to_string(),
        });
    }

    if ext == "zip" {
        return Some(ArchiveFileClassification::StandaloneZip {
            stem: file_name[..dot_pos].to_string(),
            stem_lower: before_ext.to_string(),
        });
    }

    None
}

/// Strips trailing split/part markers (e.g., `[part01-03]`, `(Part 1-3)`, `CD1`, `Disc 2`,
/// `Vol 1`, `(1/3)`, `[1-5]`) from a folder name, returning the remaining non-empty base name.
#[cfg(any(feature = "cli", feature = "tui", test))]
#[must_use]
pub fn normalize_split_folder_base_name(folder_name: &str) -> String {
    let mut current = folder_name.trim();
    while let Some(stripped) = strip_one_trailing_split_marker(current) {
        current = stripped;
    }
    current.to_string()
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn strip_one_trailing_split_marker(value: &str) -> Option<&str> {
    let trimmed = value.trim_end();

    for (open, close) in [('[', ']'), ('(', ')')] {
        if trimmed.ends_with(close)
            && let Some(open_idx) = trimmed.rfind(open)
        {
            let inner = &trimmed[open_idx + 1..trimmed.len() - close.len_utf8()];
            if !inner.contains(close) && is_split_marker_body(inner.trim(), false) {
                let prefix = trim_trailing_separators(&trimmed[..open_idx]);
                if !prefix.is_empty() {
                    return Some(prefix);
                }
            }
        }
    }

    for (sep_idx, sep) in trimmed.char_indices().rev() {
        if !is_marker_separator(sep) {
            continue;
        }
        let candidate = &trimmed[sep_idx + sep.len_utf8()..];
        if is_split_marker_body(candidate, true) {
            let prefix = trim_trailing_separators(&trimmed[..sep_idx]);
            if !prefix.is_empty() {
                return Some(prefix);
            }
        }
    }

    None
}

#[cfg(any(feature = "cli", feature = "tui", test))]
const fn is_marker_separator(ch: char) -> bool {
    ch == ' ' || ch == '.' || ch == '_' || ch == '-'
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn trim_trailing_separators(value: &str) -> &str {
    value.trim_end_matches(is_marker_separator)
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn is_split_marker_body(body: &str, require_keyword: bool) -> bool {
    const KEYWORDS: &[(&str, bool)] = &[
        ("volume", true),
        ("parts", false),
        ("part", false),
        ("disc", true),
        ("disk", true),
        ("vol", true),
        ("pt", false),
        ("cd", false),
    ];

    let lower = body.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }

    for &(keyword, allow_trailing_dot) in KEYWORDS {
        if let Some(after_kw) = lower.strip_prefix(keyword) {
            let after_dot = if allow_trailing_dot || keyword == "pt" {
                after_kw.strip_prefix('.').unwrap_or(after_kw)
            } else {
                after_kw
            };
            let rest = after_dot.trim_start_matches(is_marker_separator);
            if is_part_number_or_range(
                rest,
                keyword == "part" || keyword == "parts" || keyword == "pt",
            ) {
                return true;
            }
        }
    }

    if require_keyword {
        return false;
    }

    is_bracketed_numeric_range_or_fraction(&lower)
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn is_part_number_or_range(rest: &str, allow_zero: bool) -> bool {
    let rest = rest.trim();
    if rest.is_empty() {
        return false;
    }

    if let Some(n) = parse_small_digits(rest, 4) {
        return allow_zero || n >= 1;
    }

    if let Some((left, right)) = split_range_dash(rest)
        && let (Some(start), Some(end)) =
            (parse_small_digits(left, 4), parse_small_digits(right, 4))
    {
        return (allow_zero || start >= 1) && start <= end;
    }

    if let Some((left, right)) = split_fraction_or_of(rest)
        && let (Some(part), Some(total)) =
            (parse_small_digits(left, 4), parse_small_digits(right, 4))
    {
        return (allow_zero || part >= 1) && part <= total && total >= 2;
    }

    false
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn is_bracketed_numeric_range_or_fraction(lower: &str) -> bool {
    if let Some((left, right)) = split_fraction_or_of(lower)
        && let (Some(part), Some(total)) =
            (parse_small_digits(left, 3), parse_small_digits(right, 3))
    {
        return part >= 1 && part <= total && total >= 2;
    }

    // Keep numeric ranges inside brackets at 1..=3 digits per bound so 4-digit year ranges
    // like `[2020-2024]` are never treated as split markers.
    if let Some((left, right)) = split_range_dash(lower)
        && let (Some(start), Some(end)) =
            (parse_small_digits(left, 3), parse_small_digits(right, 3))
    {
        return start >= 1 && start <= end;
    }

    false
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn parse_small_digits(value: &str, max_len: usize) -> Option<u32> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > max_len || !trimmed.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    trimmed.parse::<u32>().ok()
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn split_range_dash(value: &str) -> Option<(&str, &str)> {
    for sep in ["-", "–"] {
        if let Some((left, right)) = value.split_once(sep) {
            return Some((left.trim(), right.trim()));
        }
    }
    split_word_operator(value, "to")
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn split_fraction_or_of(value: &str) -> Option<(&str, &str)> {
    if let Some((left, right)) = value.split_once('/') {
        return Some((left.trim(), right.trim()));
    }
    split_word_operator(value, "of")
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn split_word_operator<'a>(value: &'a str, word: &str) -> Option<(&'a str, &'a str)> {
    for (idx, _) in value.match_indices(word) {
        let before = &value[..idx];
        let after = &value[idx + word.len()..];
        let sep_before = before
            .chars()
            .next_back()
            .is_some_and(|ch| ch.is_ascii_whitespace() || ch == '.' || ch == '_');
        let sep_after = after
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_whitespace() || ch == '.' || ch == '_');
        if sep_before && sep_after {
            let left = before
                .trim_end_matches(|ch: char| ch.is_ascii_whitespace() || ch == '.' || ch == '_');
            let right = after
                .trim_start_matches(|ch: char| ch.is_ascii_whitespace() || ch == '.' || ch == '_');
            return Some((left, right));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_all_supported_multi_volume_formats() {
        assert_eq!(
            classify_archive_file_name(
                "Dracula.1958.Directors.Cut.2160p.UHD.Blu-Ray.Remux.DV.HDR.HEVC.FLAC.2.0-Th3Dud3.part04.rar"
            ),
            Some(ArchiveFileClassification::MultiVolume(MultiVolumePart {
                stem: "Dracula.1958.Directors.Cut.2160p.UHD.Blu-Ray.Remux.DV.HDR.HEVC.FLAC.2.0-Th3Dud3"
                    .to_string(),
                stem_lower:
                    "dracula.1958.directors.cut.2160p.uhd.blu-ray.remux.dv.hdr.hevc.flac.2.0-th3dud3"
                        .to_string(),
                kind: MultiVolumeKind::RarPart,
                index: 4,
            }))
        );
        assert_eq!(
            classify_archive_file_name("Movie.7z.002"),
            Some(ArchiveFileClassification::MultiVolume(MultiVolumePart {
                stem: "Movie".to_string(),
                stem_lower: "movie".to_string(),
                kind: MultiVolumeKind::SevenZipSplit,
                index: 2,
            }))
        );
        assert_eq!(
            classify_archive_file_name("Movie.zip.001"),
            Some(ArchiveFileClassification::MultiVolume(MultiVolumePart {
                stem: "Movie".to_string(),
                stem_lower: "movie".to_string(),
                kind: MultiVolumeKind::ZipNumericSplit,
                index: 1,
            }))
        );
        assert_eq!(
            classify_archive_file_name("Movie.r00"),
            Some(ArchiveFileClassification::MultiVolume(MultiVolumePart {
                stem: "Movie".to_string(),
                stem_lower: "movie".to_string(),
                kind: MultiVolumeKind::RarLegacy,
                index: 1,
            }))
        );
        assert_eq!(
            classify_archive_file_name("Movie.rar"),
            Some(ArchiveFileClassification::StandaloneRar {
                stem: "Movie".to_string(),
                stem_lower: "movie".to_string(),
            })
        );
        assert_eq!(
            classify_archive_file_name("Movie.z01"),
            Some(ArchiveFileClassification::MultiVolume(MultiVolumePart {
                stem: "Movie".to_string(),
                stem_lower: "movie".to_string(),
                kind: MultiVolumeKind::ZipSplit,
                index: 1,
            }))
        );
        assert_eq!(
            classify_archive_file_name("Movie.zip"),
            Some(ArchiveFileClassification::StandaloneZip {
                stem: "Movie".to_string(),
                stem_lower: "movie".to_string(),
            })
        );
        assert_eq!(
            classify_archive_file_name("Movie.mkv.001"),
            Some(ArchiveFileClassification::MultiVolume(MultiVolumePart {
                stem: "Movie.mkv".to_string(),
                stem_lower: "movie.mkv".to_string(),
                kind: MultiVolumeKind::GenericNumericSplit,
                index: 1,
            }))
        );
        assert_eq!(classify_archive_file_name("Movie.2024"), None);
        assert_eq!(classify_archive_file_name("foo.mkv"), None);
    }

    #[test]
    fn normalizes_split_folder_markers_and_preserves_meaningful_suffixes() {
        let base =
            "Dracula.1958.Directors.Cut.2160p.UHD.Blu-Ray.Remux.DV.HDR.HEVC.FLAC.2.0-Th3Dud3";
        for suffix in [
            " [part01-03]",
            " [part04-16]",
            " [part17-27]",
            " (Part 1-3)",
            " [parts 1-3]",
            " Part 1",
            ".Part.2",
            " - Part 1 of 3",
            " (1/3)",
            " [1-5]",
            " CD1",
            "_CD2",
            " Disc 1",
            ".Disc.2",
            " Disk 1",
            " Vol 1",
            " Vol. 2",
            " Volume 2",
        ] {
            assert_eq!(
                normalize_split_folder_base_name(&format!("{base}{suffix}")),
                base,
                "failed for suffix {suffix:?}"
            );
        }

        // Negative guards: seasons, years, episodes, sequels, and bare tags must stay distinct.
        for preserved in [
            "Movie.A.2024",
            "Movie.B.2024",
            "Movie.1958",
            "Movie.2024",
            "Movie [1958]",
            "Movie [2020-2024]",
            "Movie [1080p]",
            "Show.S01",
            "Show.S02",
            "Show.S01E01",
            "Show.S01E02",
            "Movie.v1",
            "Movie.v2",
            "Blade Runner 2049",
            "Part 1",
            "[1-5]",
        ] {
            assert_eq!(normalize_split_folder_base_name(preserved), preserved);
        }
    }
}
