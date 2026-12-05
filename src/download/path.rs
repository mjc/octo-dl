use sha2::Digest as _;
use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use crate::fs::resolve_within_root;

pub(super) const ARTIFACT_PREFIX: &str = ".octo-dl-artifact-";

pub(super) fn has_reserved_artifact_prefix(name: &str) -> bool {
    name.get(..ARTIFACT_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(ARTIFACT_PREFIX))
}

pub(super) fn has_reserved_artifact_name(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| has_reserved_artifact_prefix(&name.to_string_lossy()))
}

/// A trusted base directory for downloaded output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DownloadRoot<'a>(&'a Path);

impl<'a> DownloadRoot<'a> {
    pub(super) fn new(path: &'a Path) -> Result<Self, &'static str> {
        if path.as_os_str().is_empty() {
            return Err("download root must not be empty");
        }
        Ok(Self(path))
    }

    pub(super) fn resolve_absolute(
        &self,
        output: &RelativeOutputPath<'_>,
    ) -> std::io::Result<PathBuf> {
        let root = if self.0.is_absolute() {
            Cow::Borrowed(self.0)
        } else {
            Cow::Owned(std::env::current_dir()?.join(self.0))
        };
        let candidate = root.join(output.as_path());
        resolve_within_root(&root, &candidate)
    }
}

/// A download output path that cannot escape its configured [`DownloadRoot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RelativeOutputPath<'a>(&'a Path);

impl<'a> RelativeOutputPath<'a> {
    pub(super) fn new(path: &'a Path) -> Result<Self, &'static str> {
        if path.as_os_str().is_empty() {
            return Err("relative output path must not be empty");
        }
        if path.is_absolute() {
            return Err("relative output path must not be absolute");
        }

        // A backslash is a separator on Windows but a valid filename character
        // on Unix. Rejecting it at this boundary keeps the persisted/downloaded
        // path contract portable and prevents platform-dependent traversal.
        if path.to_string_lossy().contains('\\') {
            return Err("relative output path must not contain backslashes");
        }

        for component in path.components() {
            match component {
                Component::CurDir
                | Component::ParentDir
                | Component::RootDir
                | Component::Prefix(_) => {
                    return Err("relative output path contains an unsafe component");
                }
                Component::Normal(_) => {}
            }
        }

        if has_reserved_artifact_name(path) {
            return Err("relative output path uses a reserved download artifact name");
        }

        Ok(Self(path))
    }

    pub(super) const fn as_path(&self) -> &'a Path {
        self.0
    }
}

/// Derives a collision-avoiding relative path candidate such as `dir/file (1).ext`.
#[must_use]
pub(super) fn renamed_collision_candidate(path: &str, attempt: usize) -> String {
    let p = Path::new(path);
    let parent = p.parent().filter(|parent| !parent.as_os_str().is_empty());
    let stem = p
        .file_stem()
        .map_or_else(|| "file".to_string(), |s| s.to_string_lossy().into_owned());
    let renamed = match p.extension() {
        Some(ext) if !ext.is_empty() => {
            format!("{stem} ({attempt}).{}", ext.to_string_lossy())
        }
        _ => format!("{stem} ({attempt})"),
    };
    match parent {
        Some(dir) => format!("{}/{renamed}", dir.to_string_lossy()),
        None => renamed,
    }
}

/// Derived `.part` and resume sidecar artifact paths for a direct output path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactPaths {
    pub part: PathBuf,
    pub sidecar: PathBuf,
}

impl ArtifactPaths {
    #[must_use]
    pub fn for_output(direct_path: &Path) -> Self {
        let part = artifact_path_with_suffix(direct_path, ".part");
        let sidecar = part.with_added_extension("postcard");
        Self { part, sidecar }
    }
}

/// Validated output path paired with its resolved direct filesystem target and
/// derived `.part` and resume sidecar artifact paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedOutputTarget<'a> {
    logical: Cow<'a, str>,
    direct: Cow<'a, Path>,
    artifacts: ArtifactPaths,
}

impl<'a> ResolvedOutputTarget<'a> {
    pub(super) fn from_direct_path(logical_path: &'a str, direct_path: Cow<'a, Path>) -> Self {
        let artifacts = ArtifactPaths::for_output(&direct_path);
        Self {
            logical: Cow::Borrowed(logical_path),
            direct: direct_path,
            artifacts,
        }
    }

    pub(super) fn into_owned(self) -> ResolvedOutputTarget<'static> {
        ResolvedOutputTarget {
            logical: Cow::Owned(self.logical.into_owned()),
            direct: Cow::Owned(self.direct.into_owned()),
            artifacts: self.artifacts,
        }
    }

    #[cfg(test)]
    pub(super) fn direct(logical_path: &'a str) -> Self {
        Self::from_direct_path(logical_path, Cow::Borrowed(Path::new(logical_path)))
    }

    pub(super) fn logical_path(&self) -> &str {
        self.logical.as_ref()
    }

    pub(super) fn direct_path(&self) -> &Path {
        &self.direct
    }

    pub(super) fn part_path(&self) -> &Path {
        &self.artifacts.part
    }

    pub(super) fn sidecar_path(&self) -> &Path {
        &self.artifacts.sidecar
    }
}

pub fn resolve_output_path_under_root(root: &Path, path: &str) -> std::io::Result<PathBuf> {
    let root = DownloadRoot::new(root)
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
    let output = RelativeOutputPath::new(Path::new(path))
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
    root.resolve_absolute(&output)
}

pub(super) fn artifact_path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let digest = sha2::Sha256::digest(path.as_os_str().as_encoded_bytes());
    let mut name = String::with_capacity(ARTIFACT_PREFIX.len() + digest.len() * 2 + suffix.len());
    name.push_str(ARTIFACT_PREFIX);
    for byte in digest {
        let _ = write!(name, "{byte:02x}");
    }
    name.push_str(suffix);
    path.parent().unwrap_or_else(|| Path::new("")).join(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_output_path_rejects_root_and_traversal() {
        for path in [
            "/outside/file.bin",
            "../outside/file.bin",
            "nested/../../file.bin",
        ] {
            assert!(
                RelativeOutputPath::new(Path::new(path)).is_err(),
                "accepted {path:?}"
            );
        }
    }

    #[test]
    fn download_root_resolves_only_valid_relative_output() {
        let root = DownloadRoot::new(Path::new("/downloads")).unwrap();
        let output = RelativeOutputPath::new(Path::new("package/file.bin")).unwrap();

        assert_eq!(
            root.resolve_absolute(&output).unwrap(),
            PathBuf::from("/downloads/package/file.bin")
        );
    }

    #[test]
    fn empty_roots_and_outputs_are_rejected() {
        assert!(DownloadRoot::new(Path::new("")).is_err());
        assert!(RelativeOutputPath::new(Path::new("")).is_err());
    }

    #[test]
    fn output_rejects_reserved_artifact_filename_prefix() {
        assert!(RelativeOutputPath::new(Path::new(".octo-dl-artifact-abc")).is_err());
        assert!(RelativeOutputPath::new(Path::new(".OCTO-DL-ARTIFACT-abc")).is_err());
    }
}
