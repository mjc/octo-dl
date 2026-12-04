use std::num::NonZeroUsize;

use octo_dl::fake_mega::{BenchOptions, run_bench};

const SIZE_MIB_ENV: &str = "OCTO_FAKE_MEGA_SIZE_MIB";
const SEED_ENV: &str = "OCTO_FAKE_MEGA_SEED";
const CHUNKS_PER_FILE_ENV: &str = "OCTO_FAKE_MEGA_CHUNKS_PER_FILE";
const SERVER_WORKERS_ENV: &str = "OCTO_FAKE_MEGA_SERVER_WORKER_THREADS";
const MEGA_CHUNKS_ENV: &str = "OCTO_FAKE_MEGA_MEGA_CHUNKS_PER_REQUEST";

fn bench_options_from_env() -> Result<BenchOptions, String> {
    let defaults = BenchOptions::default();
    let size_mib: u64 =
        parse_env::<u64>(SIZE_MIB_ENV)?.unwrap_or(defaults.size_bytes / (1024 * 1024));
    let size_bytes = size_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| format!("{SIZE_MIB_ENV} is too large"))?;
    Ok(BenchOptions {
        file_name: defaults.file_name,
        size_bytes,
        seed: parse_env::<u64>(SEED_ENV)?.unwrap_or(defaults.seed),
        chunks_per_file: parse_env::<NonZeroUsize>(CHUNKS_PER_FILE_ENV)?
            .unwrap_or(defaults.chunks_per_file),
        server_worker_threads: parse_env::<NonZeroUsize>(SERVER_WORKERS_ENV)?
            .unwrap_or(defaults.server_worker_threads),
        mega_chunks_per_request: parse_env::<NonZeroUsize>(MEGA_CHUNKS_ENV)?
            .unwrap_or(defaults.mega_chunks_per_request),
    })
}

fn parse_env<T: std::str::FromStr>(name: &str) -> Result<Option<T>, String> {
    match std::env::var(name) {
        Ok(value) => value
            .parse::<T>()
            .map(Some)
            .map_err(|_| format!("invalid {name} value: {value}")),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} is not valid unicode")),
    }
}

fn main() {
    divan::main();
}

#[divan::bench]
fn fake_mega_memory_path() {
    let bench_options = bench_options_from_env().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = runtime
        .block_on(async { run_bench(&bench_options).await.unwrap() })
        .bytes;
    divan::black_box(result);
}
