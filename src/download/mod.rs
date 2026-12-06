//! Core download logic and abstractions.

#[cfg(any(feature = "cli", feature = "tui", test))]
use std::time::Duration;

mod callbacks;
#[cfg(any(feature = "cli", feature = "tui", test))]
mod collect;
pub mod disk;
mod downloader;
mod inspect;
mod path;
mod revalidate;
mod sidecar;
mod sidecar_writer;
#[cfg(test)]
mod test_support;
pub mod throttle;
mod transfer;
mod verify;
#[cfg(any(feature = "archives", feature = "cli", feature = "tui", test))]
pub(crate) mod volumes;

pub(crate) use path::{ArtifactPaths, resolve_output_path_under_root};

#[cfg(any(feature = "cli", feature = "tui", test))]
pub(crate) fn build_http_client() -> mega::Result<reqwest::Client> {
    Ok(mega::http_client_builder()?
        .pool_idle_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(32)
        .tcp_keepalive(Duration::from_secs(30))
        .build()?)
}

/// Returns unused glibc heap pages to the OS after a large transfer.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) fn trim_allocator() {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }

    // SAFETY: `malloc_trim` is thread-safe and only releases unused allocator pages.
    unsafe {
        let _ = malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub(crate) const fn trim_allocator() {}

pub use self::callbacks::{DownloadProgress, NoProgress};
#[cfg(test)]
pub(crate) use self::collect::validate_distinct_output_owners;
#[cfg(any(feature = "cli", test))]
pub(crate) use self::collect::validate_sources_distinct_output_owners;
#[cfg(any(feature = "tui", test))]
pub(crate) use self::collect::{CollectedCandidate, PureCollectedSource};
#[cfg(any(feature = "cli", feature = "tui", test))]
pub use self::collect::{DownloadItem, OwnedDownloadItem};
#[cfg(any(feature = "cli", feature = "tui", test))]
pub(crate) use self::collect::{
    collect_pure_source, deduplicate_and_rename_sources, merge_batch_sources,
};
pub use self::disk::{DiskSpaceStatus, available_disk_bytes, ensure_disk_space};
pub use self::downloader::{Downloader, fetch_public_nodes};
pub(crate) use self::inspect::{
    InspectedLocalFile, ObservedLocalFile, classify_observed_local_file,
};
pub use self::revalidate::ResumeReverify;
#[cfg(feature = "cli")]
pub(crate) use self::revalidate::resume_validation_percent;
pub(crate) use self::sidecar::resume_sidecar_verified_bytes_for_path;
#[cfg(any(feature = "tui", test))]
pub(crate) use self::sidecar::{delete_output_artifact_sync, delete_resume_artifacts_sync};
#[cfg(test)]
pub(crate) use self::sidecar::{part_path, sidecar_path};
pub use self::throttle::{
    BandwidthLimiter, PerHostConcurrencyGuard, RateLimitOverride, ScheduleWeekday,
    SpeedScheduleRule, effective_rate_at, parse_rate_limit,
};

#[cfg(test)]
mod tests {
    use super::build_http_client;

    #[test]
    fn shared_http_client_constructor_builds() {
        assert!(build_http_client().is_ok());
    }
}
