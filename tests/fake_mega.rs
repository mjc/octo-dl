#![cfg(feature = "fake-mega")]

use std::num::NonZeroUsize;
use std::sync::Arc;

use octo_dl::fake_mega::{BenchOptions, FakeMegaServer, create_fake_mega_fixture, run_bench};
use octo_dl::{DownloadConfig, DownloadProgress, Downloader, NoProgress};
use tempfile::tempdir;

async fn spawn_public_fixture_client(
    file_name: &str,
    size_bytes: u64,
    seed: u64,
) -> (FakeMegaServer, mega::Client, mega::Nodes) {
    let fixture = create_fake_mega_fixture(file_name, size_bytes, seed).unwrap();
    let server = FakeMegaServer::spawn(fixture, 1).unwrap();
    let client = mega::Client::builder()
        .origin(server.origin().clone())
        .build(mega::http_client_builder().unwrap().build().unwrap())
        .unwrap();
    let nodes = client
        .fetch_public_nodes(&server.fixture().public_url())
        .await
        .unwrap();
    (server, client, nodes)
}

#[tokio::test]
async fn public_link_round_trips_through_fake_server() {
    let (server, _client, nodes) = spawn_public_fixture_client("sample.bin", 131_231, 7).await;
    let fixture = server.fixture();
    let node = nodes.get_node_by_handle(fixture.handle()).unwrap();

    assert_eq!(nodes.len(), 1);
    assert_eq!(node.name(), fixture.file_name());
    assert_eq!(node.size(), fixture.size());
    assert_eq!(node.download_id(), Some(fixture.handle()));
    assert!(node.aes_iv().is_some());
    assert!(node.condensed_mac().is_some());

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn downloader_fetches_and_decrypts_fake_public_file() {
    let temp = tempdir().unwrap();
    let output_dir = temp.path().join("output");
    let (server, client, nodes) = spawn_public_fixture_client("payload.bin", 262_219, 19).await;
    let node = nodes.get_node_by_handle(server.fixture().handle()).unwrap();
    tokio::fs::create_dir_all(&output_dir).await.unwrap();
    let downloader = Downloader::new(
        client,
        DownloadConfig::default()
            .with_chunks_per_file(NonZeroUsize::new(1).unwrap())
            .with_concurrent_files(NonZeroUsize::new(1).unwrap())
            .with_force_overwrite(true),
    );
    let progress: Arc<dyn DownloadProgress> = Arc::new(NoProgress);
    let output_path = output_dir.join(server.fixture().file_name());

    downloader
        .download_file(node, &output_path.to_string_lossy(), &progress, None)
        .await
        .unwrap();

    let actual = tokio::fs::read(&output_path).await.unwrap();
    let mut expected = vec![0u8; actual.len()];
    server.fixture().fill_plaintext(0, &mut expected);
    assert_eq!(actual, expected);

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn bench_run_verifies_condensed_mac() {
    let result = run_bench(&BenchOptions {
        file_name: "bench.bin".to_string(),
        size_bytes: 1_572_864,
        seed: 23,
        chunks_per_file: NonZeroUsize::new(2).unwrap(),
        server_worker_threads: NonZeroUsize::new(2).unwrap(),
        mega_chunks_per_request: NonZeroUsize::new(4).unwrap(),
    })
    .await
    .unwrap();

    assert_eq!(result.bytes, 1_572_864);
    assert!(result.public_url.starts_with("https://mega.nz/file/"));
}
