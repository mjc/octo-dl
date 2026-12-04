use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tokio_util::sync::CancellationToken;

use crate::config::DownloadConfig;
use crate::core::ProgressDelta;
use crate::fake_mega::{FakeMegaFixture, FakeMegaServer, create_fake_mega_fixture};
use crate::fs::{FileFingerprint, FileSystem, TokioFileSystem};

use super::resume_validation::{CURRENT_RESUME_SIDECAR_VERSION, SidecarValidationInput};
use super::sidecar_store::{ResumeSidecar, VerifiedChunkRecord, VerifiedChunks};
use super::*;

pub(super) static TEST_AES_KEY: [u8; 16] = [7u8; 16];
pub(super) static TEST_AES_IV: [u8; 8] = [3u8; 8];

pub(super) struct MockFileSystem {
    files: Mutex<HashMap<PathBuf, u64>>,
    file_bytes: Mutex<HashMap<PathBuf, Vec<u8>>>,
    fingerprints: Mutex<HashMap<PathBuf, FileFingerprint>>,
    exists_calls: Mutex<Vec<PathBuf>>,
    size_calls: Mutex<Vec<PathBuf>>,
    fingerprint_calls: Mutex<Vec<PathBuf>>,
    directory_sync_error: Mutex<Option<String>>,
    open_file_sync_error: Mutex<Option<String>>,
    open_file_sync_calls: std::sync::atomic::AtomicUsize,
    path_sync_calls: std::sync::atomic::AtomicUsize,
    rename_calls: std::sync::atomic::AtomicUsize,
}

impl MockFileSystem {
    pub(super) fn new() -> Self {
        Self {
            files: Mutex::new(HashMap::new()),
            file_bytes: Mutex::new(HashMap::new()),
            fingerprints: Mutex::new(HashMap::new()),
            exists_calls: Mutex::new(Vec::new()),
            size_calls: Mutex::new(Vec::new()),
            fingerprint_calls: Mutex::new(Vec::new()),
            directory_sync_error: Mutex::new(None),
            open_file_sync_error: Mutex::new(None),
            open_file_sync_calls: std::sync::atomic::AtomicUsize::new(0),
            path_sync_calls: std::sync::atomic::AtomicUsize::new(0),
            rename_calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub(super) fn add_file(&self, path: impl Into<PathBuf>, size: u64) {
        self.files.lock().unwrap().insert(path.into(), size);
    }

    pub(super) fn add_bytes(&self, path: impl Into<PathBuf>, bytes: Vec<u8>) {
        let path = path.into();
        self.files
            .lock()
            .unwrap()
            .insert(path.clone(), u64::try_from(bytes.len()).unwrap());
        self.file_bytes.lock().unwrap().insert(path, bytes);
    }

    pub(super) fn add_fingerprint(&self, path: impl Into<PathBuf>, fingerprint: FileFingerprint) {
        self.fingerprints
            .lock()
            .unwrap()
            .insert(path.into(), fingerprint);
    }

    pub(super) fn fail_directory_sync(&self, message: impl Into<String>) {
        *self.directory_sync_error.lock().unwrap() = Some(message.into());
    }

    pub(super) fn fail_open_file_sync(&self, message: impl Into<String>) {
        *self.open_file_sync_error.lock().unwrap() = Some(message.into());
    }

    pub(super) fn exists_calls(&self) -> Vec<PathBuf> {
        self.exists_calls.lock().unwrap().clone()
    }

    pub(super) fn size_calls(&self) -> Vec<PathBuf> {
        self.size_calls.lock().unwrap().clone()
    }

    pub(super) fn fingerprint_calls(&self) -> Vec<PathBuf> {
        self.fingerprint_calls.lock().unwrap().clone()
    }

    pub(super) fn total_probe_count(&self) -> usize {
        self.exists_calls.lock().unwrap().len()
            + self.size_calls.lock().unwrap().len()
            + self.fingerprint_calls.lock().unwrap().len()
    }

    pub(super) fn has_size_probe(&self, path: &Path) -> bool {
        self.size_calls.lock().unwrap().iter().any(|p| p == path)
    }

    pub(super) fn open_file_sync_call_count(&self) -> usize {
        self.open_file_sync_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(super) fn path_sync_call_count(&self) -> usize {
        self.path_sync_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(super) fn rename_call_count(&self) -> usize {
        self.rename_calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl FileSystem for MockFileSystem {
    fn file_exists(&self, path: &Path) -> impl Future<Output = bool> + Send {
        self.exists_calls.lock().unwrap().push(path.to_path_buf());
        std::future::ready(self.files.lock().unwrap().contains_key(path))
    }

    fn file_size(&self, path: &Path) -> impl Future<Output = Option<u64>> + Send {
        self.size_calls.lock().unwrap().push(path.to_path_buf());
        std::future::ready(self.files.lock().unwrap().get(path).copied())
    }

    fn file_fingerprint(
        &self,
        path: &Path,
    ) -> impl Future<Output = Option<FileFingerprint>> + Send {
        self.fingerprint_calls
            .lock()
            .unwrap()
            .push(path.to_path_buf());
        std::future::ready(self.fingerprints.lock().unwrap().get(path).copied())
    }

    fn path_matches_open_file(
        &self,
        _path: &Path,
        _file: &tokio::fs::File,
    ) -> impl Future<Output = io::Result<bool>> + Send {
        std::future::ready(Ok(true))
    }

    fn create_dir_all(&self, _path: &Path) -> impl Future<Output = io::Result<()>> + Send {
        std::future::ready(Ok(()))
    }

    fn create_file(
        &self,
        _path: &Path,
        _size: u64,
    ) -> impl Future<Output = io::Result<tokio::fs::File>> + Send {
        std::future::ready(Err(io::Error::new(io::ErrorKind::Unsupported, "mock")))
    }

    fn open_part_file(
        &self,
        _path: &Path,
        _size: u64,
        _preserve_existing: bool,
    ) -> impl Future<Output = io::Result<tokio::fs::File>> + Send {
        std::future::ready(Err(io::Error::new(io::ErrorKind::Unsupported, "mock")))
    }

    fn read_exact_at(
        &self,
        path: &Path,
        offset: u64,
        buf: &mut [u8],
    ) -> impl Future<Output = io::Result<()>> + Send {
        let result = (|| {
            let Some(bytes) = self.file_bytes.lock().unwrap().get(path).cloned() else {
                return Err(io::Error::new(io::ErrorKind::NotFound, "mock"));
            };
            let start = usize::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "mock"))?;
            let end = start
                .checked_add(buf.len())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "mock"))?;
            let Some(slice) = bytes.get(start..end) else {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "mock"));
            };
            buf.copy_from_slice(slice);
            Ok(())
        })();
        std::future::ready(result)
    }

    fn rename_file(&self, _from: &Path, _to: &Path) -> impl Future<Output = io::Result<()>> + Send {
        self.rename_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::future::ready(Ok(()))
    }

    fn sync_directory(&self, _path: &Path) -> impl Future<Output = io::Result<()>> + Send {
        std::future::ready(
            self.directory_sync_error
                .lock()
                .unwrap()
                .as_ref()
                .map_or(Ok(()), |message| Err(io::Error::other(message.clone()))),
        )
    }

    fn sync_file(&self, _path: &Path) -> impl Future<Output = io::Result<()>> + Send {
        self.path_sync_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::future::ready(Ok(()))
    }

    fn sync_open_file(
        &self,
        _file: &tokio::fs::File,
    ) -> impl Future<Output = io::Result<()>> + Send {
        self.open_file_sync_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::future::ready(
            self.open_file_sync_error
                .lock()
                .unwrap()
                .as_ref()
                .map_or(Ok(()), |message| Err(io::Error::other(message.clone()))),
        )
    }

    fn remove_file(&self, _path: &Path) -> impl Future<Output = io::Result<()>> + Send {
        std::future::ready(Ok(()))
    }
}

pub(super) fn mock_downloader(fs: MockFileSystem) -> Downloader<MockFileSystem> {
    let http = mega::http_client_builder().unwrap().build().unwrap();
    let client = mega::Client::builder().build(http).unwrap();
    Downloader::with_fs(client, DownloadConfig::default(), fs)
}

pub(super) fn mock_downloader_force(fs: MockFileSystem) -> Downloader<MockFileSystem> {
    let http = mega::http_client_builder().unwrap().build().unwrap();
    let client = mega::Client::builder().build(http).unwrap();
    let config = DownloadConfig {
        force_overwrite: true,
        ..DownloadConfig::default()
    };
    Downloader::with_fs(client, config, fs)
}

pub(super) fn tokio_downloader() -> Downloader<TokioFileSystem> {
    let http = mega::http_client_builder().unwrap().build().unwrap();
    let client = mega::Client::builder().build(http).unwrap();
    Downloader::new(client, DownloadConfig::default())
}

pub(super) fn sidecar_validation_input<'a>(
    boundaries: &'a [mega::MegaChunk],
    part_path: &'a Path,
    sidecar: &'a ResumeSidecar,
    progress: Option<(&'a str, &'a dyn DownloadProgress)>,
) -> SidecarValidationInput<'a> {
    sidecar_validation_input_with_expected(
        boundaries,
        part_path,
        sidecar,
        sidecar.expected_condensed_mac,
        progress,
    )
}

pub(super) fn sidecar_validation_input_with_expected<'a>(
    boundaries: &'a [mega::MegaChunk],
    part_path: &'a Path,
    sidecar: &'a ResumeSidecar,
    expected_condensed_mac: [u8; 8],
    progress: Option<(&'a str, &'a dyn DownloadProgress)>,
) -> SidecarValidationInput<'a> {
    SidecarValidationInput {
        boundaries,
        part_path,
        part_file: None,
        sidecar,
        file_size: sidecar.file_size,
        expected_condensed_mac,
        aes_key: &TEST_AES_KEY,
        aes_iv: &TEST_AES_IV,
        progress,
    }
}

pub(super) struct TestDownloadPaths {
    _temp: tempfile::TempDir,
    pub(super) file: PathBuf,
    pub(super) file_string: String,
    pub(super) part: PathBuf,
    pub(super) sidecar: PathBuf,
}

impl TestDownloadPaths {
    pub(super) fn new(file_name: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join(file_name);
        let file_string = file.to_string_lossy().into_owned();
        Self {
            _temp: temp,
            part: part_path(&file_string),
            sidecar: sidecar_path(&file_string),
            file,
            file_string,
        }
    }
}

pub(super) struct FakeMegaDownloadHarness {
    _temp: tempfile::TempDir,
    pub(super) server: FakeMegaServer,
    pub(super) downloader: Downloader<TokioFileSystem>,
    pub(super) nodes: mega::Nodes,
    pub(super) output_dir: PathBuf,
}

impl FakeMegaDownloadHarness {
    pub(super) async fn new(seed: u64, file_size: u64, config: DownloadConfig) -> Self {
        Self::build(seed, file_size, config, false).await
    }

    pub(super) async fn new_with_download_root(
        seed: u64,
        file_size: u64,
        config: DownloadConfig,
    ) -> Self {
        Self::build(seed, file_size, config, true).await
    }

    async fn build(
        seed: u64,
        file_size: u64,
        mut config: DownloadConfig,
        use_output_dir_as_root: bool,
    ) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let fixture_dir = temp.path().join("fixture");
        let output_dir = temp.path().join("output");
        if use_output_dir_as_root {
            config.path = Some(crate::NonEmptyPath::new(output_dir.to_string_lossy()).unwrap());
        }
        let fixture = create_fake_mega_fixture(&fixture_dir, "payload.bin", file_size, seed)
            .await
            .unwrap();
        let server = FakeMegaServer::spawn(fixture, 1).unwrap();
        let client = mega::Client::builder()
            .origin(server.origin().clone())
            .build(mega::http_client_builder().unwrap().build().unwrap())
            .unwrap();
        let nodes = client
            .fetch_public_nodes(&server.fixture().public_url())
            .await
            .unwrap();
        let downloader = Downloader::new(client, config);
        Self {
            _temp: temp,
            server,
            downloader,
            nodes,
            output_dir,
        }
    }

    pub(super) fn fixture(&self) -> &FakeMegaFixture {
        self.server.fixture()
    }

    pub(super) fn node(&self) -> &mega::Node {
        self.nodes
            .get_node_by_handle(self.fixture().handle())
            .unwrap()
    }

    pub(super) fn output_path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.output_dir.join(relative)
    }

    pub(super) async fn shutdown(self) {
        self.server.shutdown().await.unwrap();
    }
}

pub(super) struct SeededVerifiedChunk {
    pub(super) boundary: mega::MegaChunk,
    pub(super) plaintext: Vec<u8>,
    pub(super) fingerprint: FileFingerprint,
    pub(super) sidecar: ResumeSidecar,
}

pub(super) async fn seed_first_verified_chunk(
    harness: &FakeMegaDownloadHarness,
    part_path: &Path,
) -> SeededVerifiedChunk {
    let node = harness.node();
    let boundary = mega::mega_chunk_boundaries(node.size())[0];
    let mut plaintext = vec![0u8; usize_from_u64(boundary.length)];
    harness
        .fixture()
        .fill_plaintext(boundary.offset, &mut plaintext);
    tokio::fs::write(part_path, &plaintext).await.unwrap();

    let fingerprint = TokioFileSystem::new()
        .file_fingerprint(part_path)
        .await
        .unwrap();
    let sidecar = sidecar_for_chunk(
        node.size(),
        *node.condensed_mac().unwrap(),
        boundary.index,
        mega::compute_mega_chunk_mac(&plaintext, node.aes_key(), node.aes_iv().unwrap()),
    );

    SeededVerifiedChunk {
        boundary,
        plaintext,
        fingerprint,
        sidecar,
    }
}

pub(super) fn run_with_large_stack_current_thread_runtime<F, Fut>(name: &str, run: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + 'static,
{
    std::thread::Builder::new()
        .name(name.to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(run());
        })
        .unwrap()
        .join()
        .unwrap();
}

pub(super) fn test_plaintext(size: usize) -> Vec<u8> {
    (0..size).map(|i| u8::try_from(i % 251).unwrap()).collect()
}

pub(super) fn test_incompressible_plaintext(size: usize) -> Vec<u8> {
    let mut state = 0x1234_5678_9abc_def0_u64;
    (0..size)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

pub(super) fn usize_from_u64(value: u64) -> usize {
    usize::try_from(value).unwrap()
}

pub(super) fn usize_from_u32(value: u32) -> usize {
    usize::try_from(value).unwrap()
}

pub(super) fn chunk_data<'a>(data: &'a [u8], chunk: &mega::MegaChunk) -> &'a [u8] {
    &data[usize_from_u64(chunk.offset)..usize_from_u64(chunk.offset + chunk.length)]
}

pub(super) fn fingerprint_with_allocated_bytes(
    len: u64,
    allocated_bytes: Option<u64>,
) -> FileFingerprint {
    FileFingerprint {
        len,
        modified_ns: 42,
        allocated_bytes,
        dev: Some(7),
        ino: Some(9),
    }
}

pub(super) fn sidecar_for_chunk(
    file_size: u64,
    expected_condensed_mac: [u8; 8],
    index: u32,
    mac: [u8; 16],
) -> ResumeSidecar {
    ResumeSidecar {
        version: CURRENT_RESUME_SIDECAR_VERSION,
        file_size,
        expected_condensed_mac,
        verified_chunks: VerifiedChunks::try_from(vec![VerifiedChunkRecord { index, mac }])
            .unwrap(),
        part_fingerprint: None,
    }
}

#[derive(Default)]
pub(super) struct RecordingProgress {
    pub(super) total: std::sync::atomic::AtomicU64,
    pub(super) network: std::sync::atomic::AtomicU64,
    pub(super) max_delta: std::sync::atomic::AtomicU64,
    pub(super) calls: std::sync::atomic::AtomicUsize,
    pub(super) validation_starts: std::sync::atomic::AtomicUsize,
    pub(super) validation_calls: std::sync::atomic::AtomicUsize,
    pub(super) validation_checked: std::sync::atomic::AtomicU64,
    pub(super) validation_total: std::sync::atomic::AtomicU64,
    pub(super) completed: std::sync::atomic::AtomicUsize,
}

impl DownloadProgress for RecordingProgress {
    fn on_file_complete(&self, _name: &str, _stats: &crate::stats::FileStats) {
        self.completed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn on_resume_validation_start(&self, _name: &str) {
        self.validation_starts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn on_resume_validation_progress(&self, _name: &str, checked_bytes: u64, total_bytes: u64) {
        self.validation_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.validation_checked
            .store(checked_bytes, std::sync::atomic::Ordering::SeqCst);
        self.validation_total
            .store(total_bytes, std::sync::atomic::Ordering::SeqCst);
    }

    fn on_progress(&self, _name: &str, delta: ProgressDelta) {
        self.total.fetch_add(
            delta.total_bytes_delta(),
            std::sync::atomic::Ordering::SeqCst,
        );
        self.network.fetch_add(
            delta.network_bytes_delta,
            std::sync::atomic::Ordering::SeqCst,
        );
        self.max_delta.fetch_max(
            delta.total_bytes_delta(),
            std::sync::atomic::Ordering::SeqCst,
        );
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(super) struct CancelOnProgress {
    pub(super) token: CancellationToken,
    pub(super) calls: std::sync::atomic::AtomicUsize,
}

impl DownloadProgress for CancelOnProgress {
    fn on_progress(&self, _name: &str, _delta: ProgressDelta) {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.token.cancel();
    }
}
