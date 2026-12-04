//! Core download logic and abstractions.

#[cfg(any(feature = "cli", feature = "tui", test))]
use std::time::Duration;

mod callbacks;
mod collect;
mod downloader;
mod finalize;
mod inspect;
mod path;
mod resume_reverify;
mod resume_tracker;
mod resume_validation;
mod revalidate;
mod revalidate_part;
mod session;
mod sidecar;
mod sidecar_store;
mod sidecar_writer;
#[cfg(test)]
mod test_support;
mod transfer;
mod transfer_prepare;
mod verify;

pub(crate) use path::resolve_output_path_under_root;

#[cfg(any(feature = "cli", feature = "tui", test))]
pub(crate) fn build_http_client() -> mega::Result<reqwest::Client> {
    Ok(mega::http_client_builder()?
        .pool_idle_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(8)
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
#[cfg(any(feature = "cli", test))]
pub(crate) use self::collect::InspectedSource;
#[cfg(test)]
pub(crate) use self::collect::validate_distinct_output_owners;
pub use self::collect::{
    CollectedFiles, DownloadItem, OwnedDownloadItem, infer_package_display_name, infer_package_id,
};
#[cfg(any(feature = "cli", feature = "tui", test))]
pub(crate) use self::collect::{CollisionPolicy, OutputPathCollision, collect_pure_source};
#[cfg(any(feature = "tui", test))]
pub(crate) use self::collect::{
    InspectedCandidate, PureCollectedCandidate, PureCollectedSource, ResolvedCollectedSource,
    resolve_source_collisions,
};
pub use self::downloader::{Downloader, fetch_public_nodes};
pub use self::inspect::FileStatus;
pub(crate) use self::inspect::{
    InspectedLocalFile, ObservedLocalFile, classify_observed_local_file,
};
#[cfg(feature = "cli")]
pub(crate) use self::resume_validation::resume_validation_percent;
pub use self::resume_validation::{ResumeReuseSource, ResumeReverify};
#[cfg(test)]
pub(crate) use self::sidecar::sidecar_path;
pub use self::sidecar::{delete_download_artifacts, delete_resume_artifacts};
#[cfg(any(feature = "tui", test))]
pub(crate) use self::sidecar::{delete_output_artifact_sync, delete_resume_artifacts_sync};
pub(crate) use self::sidecar::{has_resume_sidecar, part_path, resume_sidecar_verified_bytes};
pub use self::verify::CompletedFileVerify;

#[cfg(test)]
mod tests {
    use super::build_http_client;

    #[test]
    fn shared_http_client_constructor_builds() {
        assert!(build_http_client().is_ok());
    }
}
