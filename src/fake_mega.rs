use std::collections::HashMap;
use std::io;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle as ThreadJoinHandle;

use aes::Aes128;
use aes::cipher::{
    BlockEncrypt, BlockEncryptMut, KeyInit, KeyIvInit, StreamCipher, StreamCipherSeek,
};
use axum::extract::{Path as AxumPath, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router, http::StatusCode};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use bytes::Bytes;
use cbc::Encryptor;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::{Error, Result};
use reqwest::Url;

type Aes128Ctr = ctr::Ctr128BE<Aes128>;

const FIXTURE_BUFFER_BYTES: usize = 1024 * 1024;
const DEFAULT_FILE_NAME: &str = "bench.bin";

#[derive(Debug, Clone)]
pub struct FakeMegaFixture {
    ciphertext: Bytes,
    file_name: String,
    handle: String,
    public_key: String,
    size: u64,
    seed: u64,
    attr: String,
}

impl FakeMegaFixture {
    #[must_use]
    pub fn file_name(&self) -> &str {
        &self.file_name
    }

    #[must_use]
    pub fn handle(&self) -> &str {
        &self.handle
    }

    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    #[must_use]
    pub fn public_url(&self) -> String {
        format!("https://mega.nz/file/{}#{}", self.handle, self.public_key)
    }

    pub fn fill_plaintext(&self, offset: u64, buf: &mut [u8]) {
        fill_deterministic_plaintext(self.seed, offset, buf);
    }
}

#[derive(Debug)]
pub struct FakeMegaServer {
    origin: Url,
    fixture: FakeMegaFixture,
    download_failures: Arc<AtomicUsize>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_thread: Option<ThreadJoinHandle<io::Result<()>>>,
}

impl FakeMegaServer {
    /// Starts a local fake MEGA HTTP server for the supplied fixture.
    ///
    /// # Errors
    ///
    /// Returns an error when the listener cannot be bound or configured, or
    /// when the server runtime cannot be created.
    pub fn spawn(fixture: FakeMegaFixture, worker_threads: usize) -> Result<Self> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let origin = Url::parse(&format!("http://{addr}/"))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let download_failures = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(FakeMegaState {
            handle: fixture.handle.clone(),
            attr: fixture.attr.clone(),
            size: fixture.size,
            ciphertext: fixture.ciphertext.clone(),
            download_base_url: format!("http://{addr}/download/{}", fixture.handle),
            download_failures: Arc::clone(&download_failures),
        });
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_thread = std::thread::spawn(move || -> io::Result<()> {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(worker_threads.max(1))
                .enable_all()
                .build()
                .map_err(io::Error::other)?;

            runtime.block_on(async move {
                let listener = TcpListener::from_std(listener)?;
                let app = Router::new()
                    .route("/cs", post(handle_command_batch))
                    .route("/download/{handle}/{range}", get(handle_download_range))
                    .with_state(state);
                tokio::select! {
                    result = axum::serve(listener, app) => result,
                    _ = shutdown_rx => Ok(()),
                }
            })
        });

        Ok(Self {
            origin,
            fixture,
            download_failures,
            shutdown_tx: Some(shutdown_tx),
            server_thread: Some(server_thread),
        })
    }

    #[must_use]
    pub const fn origin(&self) -> &Url {
        &self.origin
    }

    #[must_use]
    pub const fn fixture(&self) -> &FakeMegaFixture {
        &self.fixture
    }

    /// Causes the next download range request to return an HTTP failure.
    pub fn fail_next_download_request(&self) {
        self.download_failures.fetch_add(1, Ordering::Release);
    }

    /// Stops the fake server and joins its worker thread.
    ///
    /// # Errors
    ///
    /// Returns an error when the server thread cannot be joined, panicked, or
    /// returned an I/O error while shutting down.
    pub async fn shutdown(mut self) -> Result<()> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(thread) = self.server_thread.take() {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::task::spawn_blocking(move || thread.join()),
            )
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "fake MEGA server shutdown timed out after 5s",
                )
            })?
            .map_err(|error| io::Error::other(format!("fake MEGA server join failed: {error}")))?
            .map_err(|_| io::Error::other("fake MEGA server thread panicked"))?;
            result?;
        }
        Ok(())
    }
}

impl Drop for FakeMegaServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

#[derive(Debug, Clone)]
pub struct BenchOptions {
    pub file_name: String,
    pub size_bytes: u64,
    pub seed: u64,
    pub chunks_per_file: NonZeroUsize,
    pub server_worker_threads: NonZeroUsize,
    pub mega_chunks_per_request: NonZeroUsize,
}

impl Default for BenchOptions {
    fn default() -> Self {
        Self {
            file_name: DEFAULT_FILE_NAME.to_string(),
            size_bytes: 256 * 1024 * 1024,
            seed: 0x000c_70d1_5eed,
            chunks_per_file: NonZeroUsize::new(1).expect("one is non-zero"),
            server_worker_threads: NonZeroUsize::new(1).expect("one is non-zero"),
            mega_chunks_per_request: NonZeroUsize::new(2).expect("two is non-zero"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BenchResult {
    pub public_url: String,
    pub bytes: u64,
    pub elapsed: std::time::Duration,
}

/// Runs the parallel in-memory fake MEGA download benchmark.
///
/// # Errors
///
/// Returns an error when fixture creation, server startup, metadata fetching,
/// downloading, integrity verification, or server shutdown fails.
pub async fn run_bench(options: &BenchOptions) -> Result<BenchResult> {
    let fixture = create_fake_mega_fixture(&options.file_name, options.size_bytes, options.seed)?;
    let public_url = fixture.public_url();
    let handle = fixture.handle().to_string();
    let size = fixture.size();
    let server = FakeMegaServer::spawn(fixture, options.server_worker_threads.get())?;

    let http = mega::http_client_builder()?.build()?;
    let bench_http = http.clone();
    let client = mega::Client::builder()
        .origin(server.origin().clone())
        .build(http)
        .map_err(Error::Mega)?;
    let nodes = client
        .fetch_public_nodes(&public_url)
        .await
        .map_err(Error::Mega)?;
    let node = nodes.get_node_by_handle(&handle).ok_or_else(|| {
        Error::Download("fake MEGA node missing from fetched metadata".to_string())
    })?;
    let download_base_url = format!("{}download/{handle}", server.origin());

    let start = std::time::Instant::now();
    benchmark_parallel_memory_download(
        &bench_http,
        &download_base_url,
        node,
        options.chunks_per_file,
        options.mega_chunks_per_request,
    )
    .await?;
    let elapsed = start.elapsed();
    drop(client);
    server.shutdown().await?;

    Ok(BenchResult {
        public_url,
        bytes: size,
        elapsed,
    })
}

/// Creates an encrypted in-memory fake MEGA fixture.
///
/// # Errors
///
/// Returns an error when the encrypted fixture cannot be generated.
pub fn create_fake_mega_fixture(file_name: &str, size: u64, seed: u64) -> Result<FakeMegaFixture> {
    let handle = BASE64_URL_SAFE_NO_PAD.encode(&Uuid::new_v4().as_bytes()[..8]);
    let aes_key = derive_bytes::<16>(seed, 0xA5A5_A5A5_A5A5_A5A5);
    let aes_iv = derive_bytes::<8>(seed, 0x5A5A_5A5A_5A5A_5A5A);
    let (ciphertext, condensed_mac) =
        build_ciphertext_fixture(size, seed, &aes_key, aes_iv).map_err(io::Error::other)?;
    let attr = pack_public_attributes(file_name, &aes_key)?;

    let mut public_key = [0u8; 32];
    public_key[..16].copy_from_slice(&aes_key);
    public_key[16..24].copy_from_slice(&aes_iv);
    public_key[24..].copy_from_slice(&condensed_mac);
    merge_public_key(&mut public_key);

    Ok(FakeMegaFixture {
        ciphertext,
        file_name: file_name.to_string(),
        handle,
        public_key: BASE64_URL_SAFE_NO_PAD.encode(public_key),
        size,
        seed,
        attr,
    })
}

struct FakeMegaState {
    handle: String,
    attr: String,
    size: u64,
    ciphertext: Bytes,
    download_base_url: String,
    download_failures: Arc<AtomicUsize>,
}

#[derive(Debug, Deserialize)]
struct ApiRequest {
    #[serde(rename = "a")]
    action: String,
    #[serde(default)]
    p: Option<String>,
    #[serde(default)]
    n: Option<String>,
}

#[derive(Debug, Serialize)]
struct ApiDownloadResponse {
    #[serde(rename = "g")]
    download_url: String,
    #[serde(rename = "s")]
    size: u64,
    #[serde(rename = "at")]
    attr: String,
}

#[derive(Debug, Serialize)]
struct PublicNodeAttributes<'a> {
    #[serde(rename = "n")]
    name: &'a str,
}

async fn handle_command_batch(
    State(state): State<Arc<FakeMegaState>>,
    Json(requests): Json<Vec<ApiRequest>>,
) -> Response {
    let Some(request) = requests.first() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let requested_handle = request.p.as_deref().or(request.n.as_deref());
    if request.action != "g" || requested_handle != Some(state.handle.as_str()) {
        return StatusCode::BAD_REQUEST.into_response();
    }

    Json(vec![ApiDownloadResponse {
        download_url: state.download_base_url.clone(),
        size: state.size,
        attr: state.attr.clone(),
    }])
    .into_response()
}

async fn handle_download_range(
    State(state): State<Arc<FakeMegaState>>,
    AxumPath((handle, range)): AxumPath<(String, String)>,
) -> Response {
    if handle != state.handle {
        return StatusCode::NOT_FOUND.into_response();
    }
    if state
        .download_failures
        .try_update(Ordering::Acquire, Ordering::Relaxed, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let Some((offset, length)) = parse_inclusive_range(&range, state.size) else {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    };

    state
        .ciphertext
        .slice(offset..offset + length)
        .into_response()
}

fn parse_inclusive_range(spec: &str, size: u64) -> Option<(usize, usize)> {
    let (start, end) = spec.split_once('-')?;
    let start = start.parse::<u64>().ok()?;
    let end = end.parse::<u64>().ok()?;
    if end < start || end >= size {
        return None;
    }
    let start = usize::try_from(start).ok()?;
    let end = usize::try_from(end).ok()?;
    Some((start, end.checked_sub(start)?.checked_add(1)?))
}

fn build_ciphertext_fixture(
    size: u64,
    seed: u64,
    aes_key: &[u8; 16],
    aes_iv: [u8; 8],
) -> Result<(Bytes, [u8; 8])> {
    let mut buffer = vec![0u8; FIXTURE_BUFFER_BYTES];
    let ciphertext_capacity = usize::try_from(size)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "fixture size exceeds usize"))?;
    let mut ciphertext = Vec::with_capacity(ciphertext_capacity);
    let mut ctr_iv = [0u8; 16];
    ctr_iv[..8].copy_from_slice(&aes_iv);
    let mut ctr = Aes128Ctr::new(aes_key.into(), (&ctr_iv).into());
    let mut condensed = mega::MegaCondensedMac::new(aes_key);
    let mut offset = 0u64;

    for chunk in mega::mega_chunk_boundaries(size) {
        let mut chunk_mac = mega::MegaChunkMac::new(aes_key, &aes_iv);
        let mut remaining = chunk.length;
        while remaining > 0 {
            let step = usize::try_from(remaining.min(FIXTURE_BUFFER_BYTES as u64))
                .map_err(io::Error::other)?;
            let slice = &mut buffer[..step];
            fill_deterministic_plaintext(seed, offset, slice);
            chunk_mac.update(slice);
            ctr.apply_keystream(slice);
            ciphertext.extend_from_slice(slice);

            offset += step as u64;
            remaining -= step as u64;
        }
        condensed.update_chunk_mac(&chunk_mac.finalize());
    }

    Ok((Bytes::from(ciphertext), condensed.finalize()))
}

fn build_ciphertext_from_bytes(
    plaintext: &[u8],
    aes_key: &[u8; 16],
    aes_iv: [u8; 8],
) -> Result<(Bytes, [u8; 8])> {
    let size = u64::try_from(plaintext.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "fixture size exceeds u64"))?;
    let mut ciphertext = Vec::with_capacity(plaintext.len());
    let mut ctr_iv = [0u8; 16];
    ctr_iv[..8].copy_from_slice(&aes_iv);
    let mut ctr = Aes128Ctr::new(aes_key.into(), (&ctr_iv).into());
    let mut condensed = mega::MegaCondensedMac::new(aes_key);

    for chunk in mega::mega_chunk_boundaries(size) {
        let mut chunk_mac = mega::MegaChunkMac::new(aes_key, &aes_iv);
        let start = usize::try_from(chunk.offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset exceeds usize"))?;
        let length = usize::try_from(chunk.length)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "length exceeds usize"))?;
        let mut block = plaintext[start..start + length].to_vec();
        chunk_mac.update(&block);
        ctr.apply_keystream(&mut block);
        ciphertext.extend_from_slice(&block);
        condensed.update_chunk_mac(&chunk_mac.finalize());
    }

    Ok((Bytes::from(ciphertext), condensed.finalize()))
}

/// Specification of one file inside a fake MEGA public folder.
#[derive(Debug, Clone)]
pub struct FakeMegaFolderFile {
    pub relative_path: String,
    pub seed: u64,
    pub size: u64,
    pub custom_plaintext: Option<Bytes>,
}

impl FakeMegaFolderFile {
    /// Creates a deterministic pseudo-random file inside a fake MEGA folder.
    #[must_use]
    pub fn deterministic(relative_path: impl Into<String>, size: u64, seed: u64) -> Self {
        Self {
            relative_path: relative_path.into(),
            seed,
            size,
            custom_plaintext: None,
        }
    }

    /// Creates a fake MEGA folder file backed by explicit plaintext bytes.
    #[must_use]
    pub fn from_bytes(
        relative_path: impl Into<String>,
        bytes: impl Into<Bytes>,
        seed: u64,
    ) -> Self {
        let bytes = bytes.into();
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        Self {
            relative_path: relative_path.into(),
            seed,
            size,
            custom_plaintext: Some(bytes),
        }
    }
}

/// Multi-file and public-folder in-memory fake MEGA server for integration tests.
#[derive(Debug)]
pub struct FakeMegaMultiServer {
    origin: Url,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_thread: Option<ThreadJoinHandle<io::Result<()>>>,
}

#[derive(Debug, Default)]
struct FakeMegaMultiBuilder {
    files: HashMap<String, MultiFileEntry>,
    folders: HashMap<String, Vec<FetchNodeEntry>>,
    failing_handles: HashMap<String, StatusCode>,
}

#[derive(Debug, Clone)]
struct MultiFileEntry {
    attr: String,
    size: u64,
    ciphertext: Bytes,
}

#[derive(Debug, Clone, Serialize)]
struct FetchNodeEntry {
    #[serde(rename = "t")]
    kind: u8,
    #[serde(rename = "a")]
    attr: String,
    #[serde(rename = "h")]
    handle: String,
    #[serde(rename = "p")]
    parent: String,
    #[serde(rename = "ts")]
    timestamp: i64,
    #[serde(rename = "u")]
    user: String,
    #[serde(rename = "k")]
    key: Option<String>,
    #[serde(rename = "s", skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
}

#[derive(Debug, Serialize)]
struct FetchNodesPayload {
    #[serde(rename = "f")]
    files: Vec<FetchNodeEntry>,
    sn: String,
}

struct MultiServerState {
    origin_base: String,
    files: HashMap<String, MultiFileEntry>,
    folders: HashMap<String, Vec<FetchNodeEntry>>,
    failing_handles: HashMap<String, StatusCode>,
}

#[derive(Debug, Deserialize)]
struct MultiFolderQuery {
    #[serde(default)]
    n: Option<String>,
}

/// Builder for [`FakeMegaMultiServer`] registering standalone files, public folders, and fault handles.
#[derive(Debug, Default)]
pub struct FakeMegaMultiServerBuilder {
    inner: FakeMegaMultiBuilder,
}

impl FakeMegaMultiServerBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a single standalone file fixture and returns its public MEGA file URL.
    ///
    /// # Errors
    ///
    /// Returns an error when ciphertext generation fails.
    pub fn add_file_bytes(&mut self, file_name: &str, bytes: &[u8], seed: u64) -> Result<String> {
        let fixture = create_fake_mega_fixture_from_bytes(file_name, bytes, seed)?;
        let public_url = fixture.public_url();
        self.inner.files.insert(
            fixture.handle.clone(),
            MultiFileEntry {
                attr: fixture.attr,
                size: fixture.size,
                ciphertext: fixture.ciphertext,
            },
        );
        Ok(public_url)
    }

    /// Registers a single deterministic standalone file fixture and returns its public MEGA file URL.
    ///
    /// # Errors
    ///
    /// Returns an error when ciphertext generation fails.
    pub fn add_file(&mut self, file_name: &str, size: u64, seed: u64) -> Result<String> {
        let fixture = create_fake_mega_fixture(file_name, size, seed)?;
        let public_url = fixture.public_url();
        self.inner.files.insert(
            fixture.handle.clone(),
            MultiFileEntry {
                attr: fixture.attr,
                size: fixture.size,
                ciphertext: fixture.ciphertext,
            },
        );
        Ok(public_url)
    }

    /// Registers a public folder tree and returns its public MEGA folder URL.
    ///
    /// # Errors
    ///
    /// Returns an error when node encryption or ciphertext generation fails.
    pub fn add_folder(
        &mut self,
        root_name: &str,
        files: &[FakeMegaFolderFile],
        seed: u64,
    ) -> Result<String> {
        let folder_handle = new_handle();
        let folder_key = derive_bytes::<16>(seed, 0xF01D_E200_0000_0001);
        let root_aes_key = derive_bytes::<16>(seed, 0xF01D_E200_0000_0002);
        let root_attr = pack_public_attributes(root_name, &root_aes_key)?;
        let root_enc_key = encrypt_ecb_16(&folder_key, &root_aes_key);
        let owner = "fakeowner".to_string();

        let mut nodes = vec![FetchNodeEntry {
            kind: 1,
            attr: root_attr,
            handle: folder_handle.clone(),
            parent: "root-drive".to_string(),
            timestamp: 1_700_000_000,
            user: owner.clone(),
            key: Some(format!(
                "{owner}:{}",
                BASE64_URL_SAFE_NO_PAD.encode(root_enc_key)
            )),
            size: None,
        }];

        let mut dir_handles: HashMap<String, String> = HashMap::new();
        for (idx, spec) in files.iter().enumerate() {
            let trimmed = spec.relative_path.trim_matches('/');
            let mut segments = trimmed
                .split('/')
                .filter(|seg| !seg.is_empty())
                .collect::<Vec<_>>();
            let Some(file_name) = segments.pop() else {
                continue;
            };

            let parent_handle = ensure_folder_parent(
                &segments,
                &folder_handle,
                &folder_key,
                &owner,
                seed,
                idx,
                &mut dir_handles,
                &mut nodes,
            )?;

            let file_handle = new_handle();
            let file_aes_key = derive_bytes::<16>(spec.seed, 0xA5A5_A5A5_A5A5_A5A5);
            let file_aes_iv = derive_bytes::<8>(spec.seed, 0x5A5A_5A5A_5A5A_5A5A);
            let (ciphertext, condensed_mac, size) = if let Some(bytes) = &spec.custom_plaintext {
                let (ct, mac) = build_ciphertext_from_bytes(bytes, &file_aes_key, file_aes_iv)
                    .map_err(io::Error::other)?;
                let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                (ct, mac, len)
            } else {
                let (ct, mac) =
                    build_ciphertext_fixture(spec.size, spec.seed, &file_aes_key, file_aes_iv)
                        .map_err(io::Error::other)?;
                (ct, mac, spec.size)
            };
            let attr = pack_public_attributes(file_name, &file_aes_key)?;

            let mut public_key = [0u8; 32];
            public_key[..16].copy_from_slice(&file_aes_key);
            public_key[16..24].copy_from_slice(&file_aes_iv);
            public_key[24..].copy_from_slice(&condensed_mac);
            merge_public_key(&mut public_key);
            let enc_file_key = encrypt_ecb_32(&folder_key, &public_key);

            self.inner.files.insert(
                file_handle.clone(),
                MultiFileEntry {
                    attr: attr.clone(),
                    size,
                    ciphertext,
                },
            );
            nodes.push(FetchNodeEntry {
                kind: 0,
                attr,
                handle: file_handle,
                parent: parent_handle,
                timestamp: 1_700_000_000,
                user: owner.clone(),
                key: Some(format!(
                    "{owner}:{}",
                    BASE64_URL_SAFE_NO_PAD.encode(enc_file_key)
                )),
                size: Some(size),
            });
        }

        self.inner.folders.insert(folder_handle.clone(), nodes);
        let folder_key_b64 = BASE64_URL_SAFE_NO_PAD.encode(folder_key);
        Ok(format!(
            "https://mega.nz/folder/{folder_handle}#{folder_key_b64}"
        ))
    }

    /// Registers a synthetic public folder URL whose API fetch fails immediately with MEGA ENOENT (-9).
    #[must_use]
    pub fn add_failing_folder(&mut self, seed: u64) -> String {
        let handle = new_handle();
        let key = derive_bytes::<16>(seed, 0xDEAD_BEEF_0000_0001);
        self.inner
            .failing_handles
            .insert(handle.clone(), StatusCode::NOT_FOUND);
        format!(
            "https://mega.nz/folder/{handle}#{}",
            BASE64_URL_SAFE_NO_PAD.encode(key)
        )
    }

    /// Spawns the fake MEGA multi-server on localhost.
    ///
    /// # Errors
    ///
    /// Returns an error when the listener cannot bind or the Tokio runtime fails to start.
    pub fn spawn(self, worker_threads: usize) -> Result<FakeMegaMultiServer> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let origin = Url::parse(&format!("http://{addr}/"))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let state = Arc::new(MultiServerState {
            origin_base: format!("http://{addr}/"),
            files: self.inner.files,
            folders: self.inner.folders,
            failing_handles: self.inner.failing_handles,
        });
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_thread = std::thread::spawn(move || -> io::Result<()> {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(worker_threads.max(1))
                .enable_all()
                .build()
                .map_err(io::Error::other)?;

            runtime.block_on(async move {
                let listener = TcpListener::from_std(listener)?;
                let app = Router::new()
                    .route("/cs", post(handle_multi_command_batch))
                    .route(
                        "/download/{handle}/{range}",
                        get(handle_multi_download_range),
                    )
                    .with_state(state);
                tokio::select! {
                    result = axum::serve(listener, app) => result,
                    _ = shutdown_rx => Ok(()),
                }
            })
        });

        Ok(FakeMegaMultiServer {
            origin,
            shutdown_tx: Some(shutdown_tx),
            server_thread: Some(server_thread),
        })
    }
}

impl FakeMegaMultiServer {
    #[must_use]
    pub const fn origin(&self) -> &Url {
        &self.origin
    }

    /// Stops the multi-server and joins its worker thread.
    ///
    /// # Errors
    ///
    /// Returns an error when the server thread fails to join cleanly.
    pub async fn shutdown(mut self) -> Result<()> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(thread) = self.server_thread.take() {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::task::spawn_blocking(move || thread.join()),
            )
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "fake MEGA server shutdown timed out after 5s",
                )
            })?
            .map_err(|error| io::Error::other(format!("fake MEGA server join failed: {error}")))?
            .map_err(|_| io::Error::other("fake MEGA server thread panicked"))?;
            result?;
        }
        Ok(())
    }
}

impl Drop for FakeMegaMultiServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Creates an encrypted in-memory fake MEGA fixture from explicit plaintext bytes.
///
/// # Errors
///
/// Returns an error when attribute encryption or ciphertext generation fails.
pub fn create_fake_mega_fixture_from_bytes(
    file_name: &str,
    plaintext: &[u8],
    seed: u64,
) -> Result<FakeMegaFixture> {
    let handle = new_handle();
    let aes_key = derive_bytes::<16>(seed, 0xA5A5_A5A5_A5A5_A5A5);
    let aes_iv = derive_bytes::<8>(seed, 0x5A5A_5A5A_5A5A_5A5A);
    let (ciphertext, condensed_mac) =
        build_ciphertext_from_bytes(plaintext, &aes_key, aes_iv).map_err(io::Error::other)?;
    let attr = pack_public_attributes(file_name, &aes_key)?;
    let size = u64::try_from(plaintext.len()).unwrap_or(u64::MAX);

    let mut public_key = [0u8; 32];
    public_key[..16].copy_from_slice(&aes_key);
    public_key[16..24].copy_from_slice(&aes_iv);
    public_key[24..].copy_from_slice(&condensed_mac);
    merge_public_key(&mut public_key);

    Ok(FakeMegaFixture {
        ciphertext,
        file_name: file_name.to_string(),
        handle,
        public_key: BASE64_URL_SAFE_NO_PAD.encode(public_key),
        size,
        seed,
        attr,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Helper populates nested fake folder nodes from shared add_folder state"
)]
fn ensure_folder_parent(
    segments: &[&str],
    folder_handle: &str,
    folder_key: &[u8; 16],
    owner: &str,
    seed: u64,
    file_idx: usize,
    dir_handles: &mut HashMap<String, String>,
    nodes: &mut Vec<FetchNodeEntry>,
) -> Result<String> {
    let mut parent_handle = folder_handle.to_string();
    let mut dir_key_path = String::new();
    for (seg_idx, segment) in segments.iter().enumerate() {
        if !dir_key_path.is_empty() {
            dir_key_path.push('/');
        }
        dir_key_path.push_str(segment);
        if let Some(existing) = dir_handles.get(&dir_key_path) {
            parent_handle.clone_from(existing);
        } else {
            let sub_handle = new_handle();
            let sub_seed = seed
                .wrapping_add((file_idx as u64 + 1) * 1_000)
                .wrapping_add(seg_idx as u64 + 1);
            let sub_aes_key = derive_bytes::<16>(sub_seed, 0xD120_0000_0000_0001);
            let sub_attr = pack_public_attributes(segment, &sub_aes_key)?;
            let sub_enc_key = encrypt_ecb_16(folder_key, &sub_aes_key);
            nodes.push(FetchNodeEntry {
                kind: 1,
                attr: sub_attr,
                handle: sub_handle.clone(),
                parent: parent_handle.clone(),
                timestamp: 1_700_000_000,
                user: owner.to_string(),
                key: Some(format!(
                    "{owner}:{}",
                    BASE64_URL_SAFE_NO_PAD.encode(sub_enc_key)
                )),
                size: None,
            });
            dir_handles.insert(dir_key_path.clone(), sub_handle.clone());
            parent_handle = sub_handle;
        }
    }
    Ok(parent_handle)
}

fn new_handle() -> String {
    BASE64_URL_SAFE_NO_PAD.encode(&Uuid::new_v4().as_bytes()[..8])
}

fn encrypt_ecb_16(key: &[u8; 16], input: &[u8; 16]) -> [u8; 16] {
    let cipher = Aes128::new(key.into());
    let mut out = *input;
    cipher.encrypt_block((&mut out).into());
    out
}

fn encrypt_ecb_32(key: &[u8; 16], input: &[u8; 32]) -> [u8; 32] {
    let cipher = Aes128::new(key.into());
    let mut out = *input;
    let (first, second) = out.split_at_mut(16);
    cipher.encrypt_block(first.into());
    cipher.encrypt_block(second.into());
    out
}

async fn handle_multi_command_batch(
    State(state): State<Arc<MultiServerState>>,
    Query(query): Query<MultiFolderQuery>,
    Json(requests): Json<Vec<ApiRequest>>,
) -> Response {
    let Some(request) = requests.first() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if request.action == "f" {
        let Some(folder_handle) = query.n.as_deref() else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if state.failing_handles.contains_key(folder_handle) {
            // Return MEGA's permanent ENOENT (-9) error so mega-rs fails immediately without retry backoff.
            return Json(vec![-9_i32]).into_response();
        }
        let Some(nodes) = state.folders.get(folder_handle) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        return Json(vec![FetchNodesPayload {
            files: nodes.clone(),
            sn: "sn0".to_string(),
        }])
        .into_response();
    }
    if request.action == "g" {
        let Some(handle) = request.p.as_deref().or(request.n.as_deref()) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if state.failing_handles.contains_key(handle) {
            return Json(vec![-9_i32]).into_response();
        }
        let Some(entry) = state.files.get(handle) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        return Json(vec![ApiDownloadResponse {
            download_url: format!("{}download/{handle}", state.origin_base),
            size: entry.size,
            attr: entry.attr.clone(),
        }])
        .into_response();
    }
    StatusCode::BAD_REQUEST.into_response()
}

async fn handle_multi_download_range(
    State(state): State<Arc<MultiServerState>>,
    AxumPath((handle, range)): AxumPath<(String, String)>,
) -> Response {
    if let Some(&status) = state.failing_handles.get(&handle) {
        return status.into_response();
    }
    let Some(entry) = state.files.get(&handle) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some((offset, length)) = parse_inclusive_range(&range, entry.size) else {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    };
    entry
        .ciphertext
        .slice(offset..offset + length)
        .into_response()
}

#[derive(Default)]
struct ChunkClaimCursor {
    next: AtomicUsize,
}

impl ChunkClaimCursor {
    fn claim<'a>(
        &self,
        chunks: &'a [mega::MegaChunk],
        max_chunks_per_request: NonZeroUsize,
    ) -> Option<&'a [mega::MegaChunk]> {
        let step = max_chunks_per_request.get();
        let start = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                (next < chunks.len()).then(|| chunks.len().min(next.saturating_add(step)))
            })
            .ok()?;
        let end = chunks.len().min(start.saturating_add(step));
        Some(&chunks[start..end])
    }
}

async fn benchmark_parallel_memory_download(
    http: &reqwest::Client,
    base_url: &str,
    node: &mega::Node,
    worker_count: NonZeroUsize,
    max_chunks_per_request: NonZeroUsize,
) -> Result<()> {
    if !node.kind().is_file() {
        return Err(Error::Mega(mega::Error::NotAFileNode));
    }

    let aes_key = *node.aes_key();
    let aes_iv_8 = node
        .aes_iv()
        .copied()
        .ok_or(mega::Error::MissingNodeAesIv)
        .map_err(Error::Mega)?;
    let expected_mac = node
        .condensed_mac()
        .copied()
        .ok_or(mega::Error::MissingCondensedMac)
        .map_err(Error::Mega)?;
    let mut aes_iv_16 = [0u8; 16];
    aes_iv_16[..8].copy_from_slice(&aes_iv_8);

    let chunks = Arc::<[mega::MegaChunk]>::from(mega::mega_chunk_boundaries(node.size()));
    let worker_count = worker_count.get().min(chunks.len().max(1));
    let claim_cursor = Arc::new(ChunkClaimCursor::default());
    let mac = Arc::new(mega::ParallelMacProcessor::new(
        node.size(),
        &aes_key,
        &aes_iv_8,
    ));
    let base_url: Arc<str> = Arc::from(base_url);

    let workers = (0..worker_count)
        .map(|_| {
            let http = http.clone();
            let chunks = Arc::clone(&chunks);
            let claim_cursor = Arc::clone(&claim_cursor);
            let mac = Arc::clone(&mac);
            let base_url = Arc::clone(&base_url);

            tokio::spawn(async move {
                let mut url = String::with_capacity(base_url.len() + 48);

                while let Some(run) = claim_cursor.claim(&chunks, max_chunks_per_request) {
                    use std::fmt::Write as _;

                    let first = run[0];
                    let last = run[run.len() - 1];
                    let total_length = last.offset + last.length - first.offset;
                    url.clear();
                    let _ = write!(
                        &mut url,
                        "{base_url}/{}-{}",
                        first.offset,
                        last.offset + last.length - 1
                    );

                    let body = http
                        .get(url.as_str())
                        .send()
                        .await?
                        .error_for_status()?
                        .bytes()
                        .await?;
                    let mut body = Vec::from(body);
                    let expected_len = usize::try_from(total_length).map_err(io::Error::other)?;
                    if body.len() != expected_len {
                        return Err(Error::Io(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!(
                                "unexpected range size for {}: expected {} bytes, got {}",
                                url,
                                expected_len,
                                body.len()
                            ),
                        )));
                    }
                    for chunk in run {
                        let start = usize::try_from(chunk.offset - first.offset)
                            .map_err(io::Error::other)?;
                        let end = start
                            .checked_add(usize::try_from(chunk.length).map_err(io::Error::other)?)
                            .ok_or_else(|| io::Error::other("chunk range overflow"))?;
                        decrypt_range(&aes_key, &aes_iv_16, chunk.offset, &mut body[start..end]);
                        let chunk_mac =
                            mega::compute_mega_chunk_mac(&body[start..end], &aes_key, &aes_iv_8);
                        mac.set_chunk_mac(chunk.index as usize, chunk_mac);
                    }
                }

                Ok::<(), Error>(())
            })
        })
        .collect::<Vec<_>>();

    for worker in workers {
        worker.await.map_err(|error| {
            Error::Io(io::Error::other(format!(
                "benchmark worker failed: {error}"
            )))
        })??;
    }

    let actual_mac = mac
        .finalize()
        .ok_or(mega::Error::CondensedMacMismatch)
        .map_err(Error::Mega)?;
    if actual_mac != expected_mac {
        return Err(Error::Mega(mega::Error::CondensedMacMismatch));
    }

    Ok(())
}

fn decrypt_range(key: &[u8; 16], iv: &[u8; 16], offset: u64, data: &mut [u8]) {
    let mut cipher = Aes128Ctr::new(key.into(), iv.into());
    cipher.seek(offset);
    cipher.apply_keystream(data);
}

fn pack_public_attributes(file_name: &str, aes_key: &[u8; 16]) -> Result<String> {
    let mut buffer = b"MEGA".to_vec();
    serde_json::to_writer(&mut buffer, &PublicNodeAttributes { name: file_name })
        .map_err(io::Error::other)?;
    let padding_len = (16 - buffer.len() % 16) % 16;
    buffer.extend(std::iter::repeat_n(0, padding_len));

    let iv = [0u8; 16];
    let mut cbc = Encryptor::<Aes128>::new(aes_key.into(), (&iv).into());
    for chunk in buffer.as_chunks_mut::<16>().0 {
        cbc.encrypt_block_mut(chunk.into());
    }

    Ok(BASE64_URL_SAFE_NO_PAD.encode(buffer))
}

fn merge_public_key(key: &mut [u8; 32]) {
    let (first, second) = key.split_at_mut(16);
    for (dst, src) in first.iter_mut().zip(second.iter()) {
        *dst ^= *src;
    }
}

fn fill_deterministic_plaintext(seed: u64, offset: u64, buf: &mut [u8]) {
    let mut cursor = 0usize;
    let mut absolute = offset;
    while cursor < buf.len() {
        let block_index = absolute / 8;
        let block = splitmix64(seed ^ block_index).to_le_bytes();
        let skip = (absolute % 8) as usize;
        let take = (8 - skip).min(buf.len() - cursor);
        buf[cursor..cursor + take].copy_from_slice(&block[skip..skip + take]);
        absolute += take as u64;
        cursor += take;
    }
}

fn derive_bytes<const N: usize>(seed: u64, domain: u64) -> [u8; N] {
    let mut out = [0u8; N];
    let mut counter = 0u64;
    let mut cursor = 0usize;
    while cursor < N {
        let bytes = splitmix64(seed ^ domain ^ counter).to_le_bytes();
        let take = (N - cursor).min(bytes.len());
        out[cursor..cursor + take].copy_from_slice(&bytes[..take]);
        cursor += take;
        counter += 1;
    }
    out
}

const fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}
