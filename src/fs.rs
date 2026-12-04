//! File system abstraction for testability.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn unique_sibling_temp_path(path: &Path, tag: &str) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("tmp");
    let sequence = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(
        ".{file_name}.{tag}.{}.{sequence}",
        std::process::id()
    ))
}

pub(crate) fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    let missing = path
        .ancestors()
        .take_while(|ancestor| !ancestor.as_os_str().is_empty() && !ancestor.exists())
        .collect::<Vec<_>>();
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    if !path.as_os_str().is_empty() && path != Path::new(".") {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    for created in missing.into_iter().rev() {
        let parent = parent_or_current_dir(created);
        if parent != created {
            sync_directory(parent)?;
        }
    }
    Ok(())
}

pub(crate) fn write_file_atomic(
    target: &Path,
    temp_path: &Path,
    contents: &[u8],
    description: &str,
    mode: DurableTempFileMode,
) -> std::io::Result<()> {
    let mut guard = TempFileGuard::new(temp_path);
    write_durable_temp_file(temp_path, contents, description, mode)?;
    std::fs::rename(temp_path, target)?;
    guard.disarm();
    sync_directory(parent_or_current_dir(target))
}
use std::time::UNIX_EPOCH;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

#[derive(Debug)]
struct IoContext {
    action: Cow<'static, str>,
    path: PathBuf,
    source: std::io::Error,
}

impl std::fmt::Display for IoContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} {}: {}",
            self.action,
            self.path.display(),
            self.source
        )
    }
}

impl std::error::Error for IoContext {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

pub(crate) fn contextualize_io_error(
    action: impl Into<Cow<'static, str>>,
    path: &Path,
    error: std::io::Error,
) -> std::io::Error {
    std::io::Error::new(
        error.kind(),
        IoContext {
            action: action.into(),
            path: path.to_path_buf(),
            source: error,
        },
    )
}

pub(crate) fn parent_or_current_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(crate) struct TempFileGuard<'a>(Option<&'a Path>);

impl<'a> TempFileGuard<'a> {
    pub(crate) const fn new(path: &'a Path) -> Self {
        Self(Some(path))
    }

    pub(crate) const fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg_attr(
    unix,
    expect(
        clippy::unused_async,
        reason = "Non-Unix platforms inspect symlink metadata asynchronously"
    )
)]
async fn configure_part_open_nofollow(
    options: &mut tokio::fs::OpenOptions,
    path: &Path,
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let _ = path;
        options.custom_flags(libc::O_NOFOLLOW);
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = options;
        if let Ok(metadata) = tokio::fs::symlink_metadata(path).await
            && metadata.file_type().is_symlink()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing to open symlink as part file: {}", path.display()),
            ));
        }
        Ok(())
    }
}

async fn open_part_file_inner(
    path: &Path,
    size: Option<u64>,
    preserve_existing: bool,
) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .truncate(!preserve_existing);
    configure_part_open_nofollow(&mut options, path).await?;

    let file = options.open(path).await?;
    if let Some(size) = size {
        file.set_len(size).await?;
    }
    Ok(file)
}

async fn open_existing_part_file_read_inner(
    path: &Path,
) -> std::io::Result<Option<tokio::fs::File>> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    configure_part_open_nofollow(&mut options, path).await?;
    match options.open(path).await {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DurableTempFileMode {
    CreateNew,
    Truncate,
}

pub(crate) fn write_durable_temp_file(
    path: &Path,
    contents: &[u8],
    description: &str,
    mode: DurableTempFileMode,
) -> std::io::Result<()> {
    use std::io::Write as _;

    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    match mode {
        DurableTempFileMode::CreateNew => {
            options.create_new(true);
        }
        DurableTempFileMode::Truncate => {
            options.create(true).truncate(true);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "refusing to follow symlink for {description}: {}",
                path.display()
            ),
        ));
    }
    let mut file = options
        .open(path)
        .map_err(|error| contextualize_io_error(format!("create {description}"), path, error))?;
    file.write_all(contents)
        .map_err(|error| contextualize_io_error(format!("write {description}"), path, error))?;
    file.flush()
        .map_err(|error| contextualize_io_error(format!("flush {description}"), path, error))?;
    file.sync_all()
        .map_err(|error| contextualize_io_error(format!("sync {description}"), path, error))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|error| {
                contextualize_io_error(format!("set {description} permissions"), path, error)
            })?;
    }

    Ok(())
}

/// Syncs directory-entry changes where the platform supports directory syncing.
///
/// On non-Unix platforms, returns success as a best-effort acknowledgement
/// because portable directory syncing is not available.
pub(crate) fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let directory = std::fs::File::open(path)?;
        directory.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFingerprint {
    pub len: u64,
    pub modified_ns: u128,
    #[serde(default)]
    pub allocated_bytes: Option<u64>,
    #[serde(default)]
    pub dev: Option<u64>,
    #[serde(default)]
    pub ino: Option<u64>,
}

impl FileFingerprint {
    #[must_use]
    pub fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        let modified_ns = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_nanos());

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                len: metadata.len(),
                modified_ns,
                allocated_bytes: Some(metadata.blocks().saturating_mul(512)),
                dev: Some(metadata.dev()),
                ino: Some(metadata.ino()),
            }
        }

        #[cfg(not(unix))]
        {
            Self {
                len: metadata.len(),
                modified_ns,
                allocated_bytes: None,
                dev: None,
                ino: None,
            }
        }
    }

    #[must_use]
    pub fn same_identity(self, other: Self) -> bool {
        #[cfg(unix)]
        {
            self.dev == other.dev && self.ino == other.ino
        }
        #[cfg(not(unix))]
        {
            self == other
        }
    }
}

/// Abstraction over file system operations for testability.
pub trait FileSystem: Send + Sync {
    /// Checks if a file exists at the given path.
    fn file_exists(&self, path: &Path) -> impl Future<Output = bool> + Send;

    /// Returns the size of a file if it exists.
    fn file_size(&self, path: &Path) -> impl Future<Output = Option<u64>> + Send;

    /// Returns a stable-enough fingerprint for detecting unchanged files.
    fn file_fingerprint(&self, path: &Path)
    -> impl Future<Output = Option<FileFingerprint>> + Send;

    /// Creates all directories in the given path.
    fn create_dir_all(&self, path: &Path) -> impl Future<Output = std::io::Result<()>> + Send;

    /// Creates a file at the given path and pre-allocates the specified size.
    fn create_file(
        &self,
        path: &Path,
        size: u64,
    ) -> impl Future<Output = std::io::Result<tokio::fs::File>> + Send;

    /// Opens a `.part` file and pre-allocates it to `size`.
    fn open_part_file(
        &self,
        path: &Path,
        size: u64,
        preserve_existing: bool,
    ) -> impl Future<Output = std::io::Result<tokio::fs::File>> + Send;

    /// Opens an existing `.part` file read-only without creating one.
    fn open_existing_part_file_read(
        &self,
        path: &Path,
    ) -> impl Future<Output = std::io::Result<Option<tokio::fs::File>>> + Send {
        open_existing_part_file_read_inner(path)
    }

    /// Opens a resumable part file without truncating or resizing it.
    fn open_part_file_for_resume(
        &self,
        path: &Path,
    ) -> impl Future<Output = std::io::Result<tokio::fs::File>> + Send {
        open_part_file_inner(path, None, true)
    }

    /// Reads from the already-open part file, so path replacement cannot
    /// redirect resume validation to a different file.
    fn read_exact_at_open_file(
        &self,
        file: &tokio::fs::File,
        offset: u64,
        buf: &mut [u8],
    ) -> impl Future<Output = std::io::Result<()>> + Send {
        async move {
            let mut file = file.try_clone().await?;
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            file.read_exact(buf).await?;
            Ok(())
        }
    }

    /// Returns metadata for the open part file rather than its current path.
    fn fingerprint_open_file(
        &self,
        file: &tokio::fs::File,
    ) -> impl Future<Output = Option<FileFingerprint>> + Send {
        async move {
            file.metadata()
                .await
                .ok()
                .map(|metadata| FileFingerprint::from_metadata(&metadata))
        }
    }

    /// Checks that a path still names the file held by an open handle.
    fn path_matches_open_file(
        &self,
        path: &Path,
        file: &tokio::fs::File,
    ) -> impl Future<Output = std::io::Result<bool>> + Send {
        async move {
            let Some(open_file) = self.fingerprint_open_file(file).await else {
                return Err(std::io::Error::other("could not inspect open part file"));
            };
            let Some(path_file) = self.file_fingerprint(path).await else {
                return Ok(false);
            };

            Ok(open_file.same_identity(path_file))
        }
    }

    /// Reads exactly `buf.len()` bytes at `offset` without trusting file cursor state.
    fn read_exact_at(
        &self,
        path: &Path,
        offset: u64,
        buf: &mut [u8],
    ) -> impl Future<Output = std::io::Result<()>> + Send;

    /// Makes a file visible at another path by renaming it.
    fn rename_file(
        &self,
        from: &Path,
        to: &Path,
    ) -> impl Future<Output = std::io::Result<()>> + Send;

    /// Acknowledges durability of directory-entry changes in this directory.
    fn sync_directory(&self, path: &Path) -> impl Future<Output = std::io::Result<()>> + Send {
        let path = path.to_path_buf();
        async move {
            tokio::task::spawn_blocking(move || crate::fs::sync_directory(&path))
                .await
                .map_err(std::io::Error::other)?
        }
    }

    /// Flushes a file's contents and metadata to stable storage.
    fn sync_file(&self, path: &Path) -> impl Future<Output = std::io::Result<()>> + Send;

    /// Flushes an already-open file handle's contents and metadata to stable storage.
    fn sync_open_file(
        &self,
        file: &tokio::fs::File,
    ) -> impl Future<Output = std::io::Result<()>> + Send {
        async move { file.sync_all().await }
    }

    /// Removes a file at the given path. Ignores `NotFound` errors.
    fn remove_file(&self, path: &Path) -> impl Future<Output = std::io::Result<()>> + Send;
}

/// Default file system implementation using `tokio::fs`.
#[derive(Debug, Clone, Default)]
pub struct TokioFileSystem {
    download_root: Option<Arc<Path>>,
}

pub(crate) fn canonicalize_allow_missing(path: &Path) -> std::io::Result<PathBuf> {
    let absolute;
    let path = if path.is_absolute() {
        path
    } else {
        absolute = std::env::current_dir()?.join(path);
        &absolute
    };
    let mut current = path;
    let mut missing = Vec::new();
    loop {
        match std::fs::symlink_metadata(current) {
            Ok(_) => {
                let mut resolved = std::fs::canonicalize(current)?;
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = current.file_name() else {
                    return Err(error);
                };
                missing.push(name);
                let Some(parent) = current.parent() else {
                    return Err(error);
                };
                current = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn resolve_within_root(root: &Path, candidate: &Path) -> std::io::Result<PathBuf> {
    let root = canonicalize_allow_missing(root)?;
    let resolved = canonicalize_allow_missing(candidate)?;
    if !resolved.starts_with(root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "path resolves outside configured download root",
        ));
    }
    Ok(resolved)
}

impl TokioFileSystem {
    /// Creates a new `TokioFileSystem` instance.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            download_root: None,
        }
    }

    pub(crate) fn with_download_root(mut self, root: Option<PathBuf>) -> Self {
        self.download_root = root.map(Arc::from);
        self
    }

    async fn resolve_with_root_async<'a>(
        &self,
        path: &'a Path,
        resolver: fn(&Path, &Path) -> std::io::Result<PathBuf>,
    ) -> std::io::Result<Cow<'a, Path>> {
        let Some(root) = &self.download_root else {
            return Ok(Cow::Borrowed(path));
        };
        let root = Arc::clone(root);
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || resolver(&root, &path))
            .await
            .map_err(std::io::Error::other)?
            .map(Cow::Owned)
    }

    async fn resolve_download_path_async<'a>(
        &self,
        path: &'a Path,
    ) -> std::io::Result<Cow<'a, Path>> {
        self.resolve_with_root_async(path, resolve_within_download_root)
            .await
    }

    async fn resolve_part_file_path_async<'a>(
        &self,
        path: &'a Path,
    ) -> std::io::Result<Cow<'a, Path>> {
        self.resolve_with_root_async(path, resolve_part_within_download_root)
            .await
    }
}

fn resolve_within_download_root(root: &Path, path: &Path) -> std::io::Result<PathBuf> {
    let candidate = if path.is_absolute() {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(root.join(path))
    };
    resolve_within_root(root, &candidate).map_err(|error| {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "download path resolves outside configured root: {}",
                    path.display()
                ),
            )
        } else {
            error
        }
    })
}

fn resolve_part_within_download_root(root: &Path, path: &Path) -> std::io::Result<PathBuf> {
    let root = canonicalize_allow_missing(root)?;
    let candidate = if path.is_absolute() {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(root.join(path))
    };
    let name = candidate.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "part path has no file name",
        )
    })?;
    let parent = candidate.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "part path has no parent")
    })?;
    let parent = canonicalize_allow_missing(parent)?;
    if !parent.starts_with(&root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "part file parent resolves outside configured download root",
        ));
    }
    Ok(parent.join(name))
}

fn sync_file_blocking(path: &Path) -> std::io::Result<()> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    file.sync_all()
}

impl FileSystem for TokioFileSystem {
    async fn file_exists(&self, path: &Path) -> bool {
        let Ok(path) = self.resolve_download_path_async(path).await else {
            return false;
        };
        tokio::fs::metadata(path).await.is_ok()
    }

    async fn file_size(&self, path: &Path) -> Option<u64> {
        let path = self.resolve_download_path_async(path).await.ok()?;
        tokio::fs::metadata(path).await.ok().map(|m| m.len())
    }

    async fn file_fingerprint(&self, path: &Path) -> Option<FileFingerprint> {
        let path = self.resolve_download_path_async(path).await.ok()?;
        tokio::fs::metadata(path)
            .await
            .ok()
            .map(|metadata| FileFingerprint::from_metadata(&metadata))
    }

    async fn path_matches_open_file(
        &self,
        path: &Path,
        file: &tokio::fs::File,
    ) -> std::io::Result<bool> {
        let path = self.resolve_part_file_path_async(path).await?;
        let open_file = file.metadata().await?;
        let path_file = match tokio::fs::symlink_metadata(path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if path_file.file_type().is_symlink() {
            return Ok(false);
        }
        let open_fingerprint = FileFingerprint::from_metadata(&open_file);
        let path_fingerprint = FileFingerprint::from_metadata(&path_file);
        Ok(open_fingerprint.same_identity(path_fingerprint))
    }

    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        let path = self.resolve_download_path_async(path).await?;
        tokio::fs::create_dir_all(path).await
    }

    async fn create_file(&self, path: &Path, size: u64) -> std::io::Result<tokio::fs::File> {
        let path = self.resolve_download_path_async(path).await?;
        let file = tokio::fs::File::create(path).await?;
        file.set_len(size).await?;
        Ok(file)
    }

    async fn open_part_file(
        &self,
        path: &Path,
        size: u64,
        preserve_existing: bool,
    ) -> std::io::Result<tokio::fs::File> {
        let path = self.resolve_part_file_path_async(path).await?;
        open_part_file_inner(&path, Some(size), preserve_existing).await
    }

    async fn open_existing_part_file_read(
        &self,
        path: &Path,
    ) -> std::io::Result<Option<tokio::fs::File>> {
        let path = self.resolve_part_file_path_async(path).await?;
        open_existing_part_file_read_inner(&path).await
    }

    async fn open_part_file_for_resume(&self, path: &Path) -> std::io::Result<tokio::fs::File> {
        let path = self.resolve_part_file_path_async(path).await?;
        open_part_file_inner(&path, None, true).await
    }

    async fn read_exact_at(&self, path: &Path, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let path = self.resolve_download_path_async(path).await?;
        let mut file = tokio::fs::File::open(path).await?;
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        file.read_exact(buf).await?;
        Ok(())
    }

    async fn rename_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        let from = self.resolve_download_path_async(from).await?;
        let to = self.resolve_download_path_async(to).await?;
        tokio::fs::rename(from, to).await
    }

    async fn sync_directory(&self, path: &Path) -> std::io::Result<()> {
        let path = self.resolve_download_path_async(path).await?.into_owned();
        tokio::task::spawn_blocking(move || crate::fs::sync_directory(&path))
            .await
            .map_err(std::io::Error::other)?
    }

    async fn sync_file(&self, path: &Path) -> std::io::Result<()> {
        let path = self.resolve_download_path_async(path).await?.into_owned();
        tokio::task::spawn_blocking(move || sync_file_blocking(&path))
            .await
            .map_err(std::io::Error::other)?
    }

    async fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        let path = self.resolve_part_file_path_async(path).await?;
        match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn durable_temp_file_error_keeps_the_underlying_io_source() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("missing").join("state.tmp");

        let error = write_durable_temp_file(
            &path,
            b"state",
            "state file",
            DurableTempFileMode::CreateNew,
        )
        .unwrap_err();

        let context = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<IoContext>())
            .expect("the displayed I/O error should retain its context");
        assert_eq!(context.action, "create state file");
        let source = std::error::Error::source(context)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .expect("the context should retain the original I/O failure");
        assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
    }

    #[cfg(not(unix))]
    #[test]
    fn sync_directory_is_best_effort_on_non_unix() {
        sync_directory(Path::new("."))
            .expect("non-Unix platforms acknowledge directory sync as best effort");
    }

    #[test]
    fn resolve_within_root_accepts_missing_descendants_and_rejects_sibling_prefixes() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("downloads");
        std::fs::create_dir_all(&root).unwrap();

        let inside = resolve_within_root(&root, &root.join("nested/file.bin")).unwrap();
        assert!(inside.starts_with(std::fs::canonicalize(&root).unwrap()));

        let outside = resolve_within_root(&root, &dir.path().join("downloads-other/file.bin"))
            .expect_err("a sibling prefix must not satisfy containment");
        assert_eq!(outside.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[tokio::test]
    async fn tokio_fs_file_exists() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.txt");
        std::fs::File::create(&path).unwrap();

        let fs = TokioFileSystem::new();
        assert!(fs.file_exists(&path).await);
        assert!(!fs.file_exists(&dir.path().join("nonexistent.txt")).await);
    }

    #[tokio::test]
    async fn tokio_fs_file_size() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.txt");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"hello").unwrap();

        let fs = TokioFileSystem::new();
        assert_eq!(fs.file_size(&path).await, Some(5));
        assert_eq!(
            fs.file_size(&dir.path().join("nonexistent.txt")).await,
            None
        );
    }

    #[tokio::test]
    async fn tokio_fs_create_dir_all() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("a/b/c");

        let fs = TokioFileSystem::new();
        fs.create_dir_all(&nested).await.unwrap();
        assert!(nested.exists());
    }

    #[tokio::test]
    async fn tokio_fs_create_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.txt");

        let fs = TokioFileSystem::new();
        let _file = fs.create_file(&path, 1024).await.unwrap();

        // File should exist with pre-allocated size
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(metadata.len(), 1024);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tokio_fs_fingerprint_reports_sparse_allocation() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("sparse.bin");
        let file = tokio::fs::File::create(&path).await.unwrap();
        file.set_len(1024 * 1024).await.unwrap();
        drop(file);

        let fs = TokioFileSystem::new();
        let fingerprint = fs.file_fingerprint(&path).await.unwrap();

        assert_eq!(fingerprint.len, 1024 * 1024);
        assert!(fingerprint.allocated_bytes.unwrap() < fingerprint.len);
    }

    #[tokio::test]
    async fn tokio_fs_rename_file() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("source.txt");
        let dst = dir.path().join("dest.txt");
        std::fs::File::create(&src).unwrap();

        let fs = TokioFileSystem::new();
        fs.rename_file(&src, &dst).await.unwrap();
        assert!(!src.exists());
        assert!(dst.exists());
    }

    #[tokio::test]
    async fn tokio_fs_remove_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.txt");
        std::fs::File::create(&path).unwrap();

        let fs = TokioFileSystem::new();
        fs.remove_file(&path).await.unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn tokio_fs_remove_file_not_found_is_ok() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nonexistent.txt");

        let fs = TokioFileSystem::new();
        // Should not error on missing file
        fs.remove_file(&path).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tokio_fs_open_part_file_rejects_preexisting_symlink() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let target = dir.path().join("target.part");
        let link = dir.path().join("download.part");
        std::fs::write(&target, b"keep target").unwrap();
        symlink(&target, &link).unwrap();

        let error = TokioFileSystem::new()
            .open_part_file(&link, 32, false)
            .await
            .expect_err("a pre-existing part symlink must be rejected");

        assert!(error.raw_os_error().is_some());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep target");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rooted_tokio_fs_rejects_symlinked_ancestor_at_write() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let root = dir.path().join("downloads");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("linked")).unwrap();
        let path = root.join("linked/payload.part");

        let error = TokioFileSystem::new()
            .with_download_root(Some(root))
            .open_part_file(&path, 32, false)
            .await
            .expect_err("write through symlinked parent must remain inside download root");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(!outside.join("payload.part").exists());
    }

    #[tokio::test]
    async fn tokio_fs_sync_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.txt");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"hello").unwrap();
        file.flush().unwrap();
        drop(file);

        let fs = TokioFileSystem::new();
        fs.sync_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn rooted_tokio_fs_rejects_sync_outside_download_root() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("downloads");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let fs = TokioFileSystem::new().with_download_root(Some(root.clone()));
        fs.sync_directory(&root).await.unwrap();
        let error = fs
            .sync_directory(&outside)
            .await
            .expect_err("directory sync must remain inside the configured root");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rooted_tokio_fs_does_not_follow_leaf_symlinks_on_remove_or_match() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("downloads");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let outside_file = outside.join("target.bin");
        std::fs::write(&outside_file, b"keep outside file").unwrap();
        let inside_file = root.join("real.part");
        std::fs::write(&inside_file, b"open handle").unwrap();
        let open = tokio::fs::File::open(&inside_file).await.unwrap();

        let link_to_inside = root.join("link_inside.part");
        std::os::unix::fs::symlink(&inside_file, &link_to_inside).unwrap();
        let link_to_outside = root.join("link_outside.part");
        std::os::unix::fs::symlink(&outside_file, &link_to_outside).unwrap();

        let fs = TokioFileSystem::new().with_download_root(Some(root.clone()));

        assert!(
            !fs.path_matches_open_file(Path::new("link_inside.part"), &open)
                .await
                .unwrap(),
            "leaf symlink must never match an open file handle"
        );

        fs.remove_file(Path::new("link_outside.part"))
            .await
            .expect("removing a leaf symlink inside download_root should unlink the symlink");
        assert!(!link_to_outside.exists() && std::fs::symlink_metadata(&link_to_outside).is_err());
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"keep outside file");
    }

    mod property_tests {
        use super::*;
        use proptest::prelude::*;

        fn block_on_test<T>(future: impl std::future::Future<Output = T>) -> T {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(future)
        }

        fn read_window_case() -> impl Strategy<Value = (Vec<u8>, usize, usize)> {
            proptest::collection::vec(any::<u8>(), 0..4097).prop_flat_map(|data| {
                let len = data.len();
                (Just(data), 0usize..=len, 0usize..=len).prop_filter(
                    "offset + read_len must stay within the file",
                    move |(_, offset, read_len)| offset.saturating_add(*read_len) <= len,
                )
            })
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(24))]

            #[test]
            fn create_file_sets_requested_length(
                size in 0u64..131_073,
            ) {
                let actual_len = block_on_test(async {
                    let dir = tempfile::tempdir().unwrap();
                    let path = dir.path().join("create.bin");
                    let fs = TokioFileSystem::new();
                    let file = fs.create_file(&path, size).await.unwrap();
                    drop(file);
                    tokio::fs::metadata(&path).await.unwrap().len()
                });

                prop_assert_eq!(actual_len, size);
            }

            #[test]
            fn read_exact_at_returns_requested_window(
                (data, offset, read_len) in read_window_case(),
            ) {
                let actual = block_on_test(async {
                    let dir = tempfile::tempdir().unwrap();
                    let path = dir.path().join("window.bin");
                    tokio::fs::write(&path, &data).await.unwrap();
                    let fs = TokioFileSystem::new();
                    let mut buf = vec![0u8; read_len];
                    fs.read_exact_at(&path, offset as u64, &mut buf).await.unwrap();
                    buf
                });

                prop_assert_eq!(actual, data[offset..offset + read_len].to_vec());
            }

            #[test]
            fn open_part_file_preserve_existing_matches_contract(
                original in proptest::collection::vec(any::<u8>(), 0..4097),
                target_size in 0usize..4097,
                preserve_existing in any::<bool>(),
            ) {
                let actual = block_on_test(async {
                    let dir = tempfile::tempdir().unwrap();
                    let path = dir.path().join("part.bin");
                    tokio::fs::write(&path, &original).await.unwrap();
                    let fs = TokioFileSystem::new();
                    let file = fs
                        .open_part_file(&path, target_size as u64, preserve_existing)
                        .await
                        .unwrap();
                    drop(file);
                    tokio::fs::read(&path).await.unwrap()
                });

                let expected = if preserve_existing {
                    let mut expected = original[..original.len().min(target_size)].to_vec();
                    expected.resize(target_size, 0);
                    expected
                } else {
                    vec![0u8; target_size]
                };
                prop_assert_eq!(actual, expected);
            }
        }
    }
}
