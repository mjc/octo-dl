pub mod model;
pub mod progress;
pub mod reducer;
pub mod restart;
pub mod session;

pub use model::{
    DownloadState, FileAccounting, FileId, FileLifecycle, FileProgressState, FileState, PackageId,
    PackageKey, PackagePriority, PackageProgressState, PackageState, PackageStatus, SessionMeta,
    SessionRunStatus, TotalsState, UrlId, VerifyOrigin, visible_completed_bytes_for_display,
};
pub use progress::{ProgressDelta, RateEstimator};
#[cfg(test)]
pub use reducer::state_from_snapshot;
pub use reducer::{
    CoreEffect, CoreEffects, CoreEvent, ResolvedFile, ResolvedPackage, reduce, snapshot_from_state,
};
#[cfg(test)]
pub use restart::scan_filesystem;
pub use restart::{
    FilesystemFile, FilesystemSnapshot, PartialFileSnapshot, RestartSnapshot,
    build_restart_snapshot, reconcile_restart,
};
#[cfg(feature = "tui")]
pub(crate) use session::SessionCompletionFacts;
pub use session::{
    PackageSnapshot, SavedCredentials, SavedMegaSession, SessionId, SessionSnapshot,
    SessionUrlSnapshot, SnapshotValidationError, queued_file_snapshot, validate_snapshot,
};
