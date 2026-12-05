#[cfg(debug_assertions)]
use std::collections::HashMap;

use crate::core::model::{
    DownloadState, FileAccounting, FileId, FileLifecycle, FileProgressState, FileState,
    FileStateIndex, PackageId, PackageKey, PackagePriority, PackageProgressState, PackageState,
    PackageStatus, SessionRunStatus, UrlId, VerifyOrigin,
};
use crate::core::restart::RestartSnapshot;
use crate::core::session::{SessionCompletionFacts, SessionSnapshot};
use smallvec::SmallVec;

mod derived;
mod snapshot_persist;

use derived::{
    FileDerivedState, PackageProgressBucket, add_package_progress, add_totals_contribution,
    normalize_completed_file_progress, recompute_derived, remove_package_progress,
    remove_totals_contribution,
};
pub(crate) use snapshot_persist::should_persist_session;
pub use snapshot_persist::snapshot_from_state;
#[cfg(test)]
pub use snapshot_persist::state_from_snapshot;
#[cfg(all(test, feature = "tui"))]
pub(crate) use snapshot_persist::{
    reset_snapshot_from_state_call_count, snapshot_from_state_call_count,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFile {
    pub file_id: FileId,
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPackage {
    pub id: PackageId,
    pub key: PackageKey,
    pub source_url: UrlId,
    pub display_name: String,
    pub files: Vec<ResolvedFile>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "Core events carry snapshots by value to preserve reducer event ownership"
)]
#[derive(Debug, Clone)]
pub enum CoreEvent {
    UrlSubmitted {
        url: UrlId,
    },
    UrlResolved {
        url: UrlId,
    },
    UrlFailed {
        url: UrlId,
        message: String,
    },
    PackageResolved {
        package: ResolvedPackage,
    },
    FileQueued {
        file_id: FileId,
        accounting: FileAccounting,
    },
    FileStaged {
        file_id: FileId,
        accounting: FileAccounting,
    },
    FileUnstaged {
        file_id: FileId,
    },
    PackageUnstaged {
        package_id: PackageId,
    },
    FileStarted {
        file_id: FileId,
        size: u64,
    },
    FileResumeStarted {
        file_id: FileId,
        size: u64,
    },
    FileProgress {
        file_id: FileId,
        total_bytes_delta: u64,
        network_bytes_delta: u64,
    },
    FileVerificationStarted {
        file_id: FileId,
    },
    FileVerificationProgress {
        file_id: FileId,
        bytes_delta: u64,
    },
    FileVerificationCompleted {
        file_id: FileId,
    },
    FileReuseDetected {
        file_id: FileId,
        reused_bytes: u64,
    },
    FileResumeReverified {
        file_id: FileId,
        verified_bytes: u64,
    },
    FileCompleted {
        file_id: FileId,
    },
    FileFailed {
        file_id: FileId,
        message: String,
    },
    FileCancelled {
        file_id: FileId,
    },
    FileDeleted {
        file_id: FileId,
    },
    PackageDeleted {
        package_id: PackageId,
    },
    FileRetryRequested {
        file_id: FileId,
    },
    FileResetRequested {
        file_id: FileId,
    },
    PackageMoveRequested {
        package_id: PackageId,
        delta: isize,
    },
    PackagePriorityUpdated {
        package_id: PackageId,
        priority: PackagePriority,
    },
    FileMoveRequested {
        file_id: FileId,
        delta: isize,
    },
    RestartReconciled {
        snapshot: RestartSnapshot,
    },
}

#[expect(
    clippy::large_enum_variant,
    reason = "Core effects carry snapshots by value to preserve reducer effect ownership"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEffect {
    PersistSession(SessionSnapshot),
    EnqueueUrlResolution { url: UrlId },
    EnqueueFileDownload { file_id: FileId },
    DeleteOutputArtifacts { path: String },
    DeleteResumeArtifacts { path: String },
}

pub type CoreEffects = SmallVec<[CoreEffect; 2]>;

fn remove_unreferenced_source_url(state: &mut DownloadState, source_url: &str) {
    if !state
        .files
        .values()
        .any(|file| file.source_url == source_url)
    {
        state.remove_url(source_url);
    }
}

#[cfg(any(test, debug_assertions))]
fn package_status_from_files(state: &DownloadState, package_id: PackageId) -> PackageStatus {
    let Some(package) = state.packages.get(&package_id) else {
        return PackageStatus::Pending;
    };

    let mut progress = PackageProgressState::default();
    for file in state.package_files(&package_id) {
        PackageProgressBucket::from_lifecycle(&file.lifecycle).add_to(&mut progress);
    }
    progress.status(package.error.is_some())
}

fn recompute_session_status(state: &mut DownloadState) {
    let facts = SessionCompletionFacts::from_parts(
        state
            .files
            .values()
            .map(|file| (file.source_url.as_str(), file.lifecycle.is_complete())),
        state
            .urls
            .iter()
            .map(|(url, state)| (url.as_str(), state.error.is_some())),
    );
    state.session_meta.status = if facts.is_complete() {
        SessionRunStatus::Completed
    } else {
        SessionRunStatus::InProgress
    };
}

fn mutate_file_with_session_recompute<F>(
    state: &mut DownloadState,
    file_id: &FileId,
    recompute_session: bool,
    mutation: F,
) -> bool
where
    F: FnOnce(&mut FileState) -> bool,
{
    let delta = state.files.get_mut(file_id).and_then(|file| {
        let before = FileDerivedState::from(&*file);
        if !mutation(file) {
            return None;
        }
        let after = FileDerivedState::from(&*file);
        Some((before, after))
    });
    let Some((before, after)) = delta else {
        return false;
    };
    derived::apply_file_change(state, before, after, recompute_session);
    true
}

fn mutate_file<F>(state: &mut DownloadState, file_id: &FileId, mutation: F) -> bool
where
    F: FnOnce(&mut FileState) -> bool,
{
    mutate_file_with_session_recompute(state, file_id, true, mutation)
}

fn complete_file(state: &mut DownloadState, file_id: &FileId) {
    mutate_file(state, file_id, |file| {
        if file.lifecycle.is_terminal() {
            return false;
        }
        let restore_network_bytes = match file.lifecycle {
            FileLifecycle::Verifying(VerifyOrigin::Complete {
                downloaded_network_bytes,
            }) => Some(downloaded_network_bytes),
            _ => None,
        };
        file.lifecycle = FileLifecycle::Complete;
        normalize_completed_file_progress(&mut file.progress, restore_network_bytes, file.size);
        true
    });
}

fn insert_file_state_with_session_recompute(
    state: &mut DownloadState,
    file: FileState,
    recompute_session: bool,
) {
    let derived = FileDerivedState::from(&file);
    add_package_progress(state, file.package_id, derived.lifecycle_bucket);
    add_totals_contribution(&mut state.totals, derived);
    let insert_index = state.package_insert_index(&file.package_id);
    state
        .files
        .shift_insert(insert_index, file.id.clone(), file);
    if recompute_session {
        recompute_session_status(state);
    }
}

#[cfg(test)]
fn insert_file_state(state: &mut DownloadState, file: FileState) {
    insert_file_state_with_session_recompute(state, file, true);
}

#[cfg(debug_assertions)]
fn maybe_debug_assert_invariants(state: &DownloadState) {
    debug_assert_invariants(state);
}

#[cfg(not(debug_assertions))]
fn maybe_debug_assert_invariants(_state: &DownloadState) {}

#[expect(
    clippy::too_many_lines,
    reason = "The reducer keeps event-specific state transitions in one exhaustive match"
)]
fn reduce_impl(
    state: &mut DownloadState,
    event: CoreEvent,
    emit_persist_session: bool,
) -> CoreEffects {
    let mut effects = CoreEffects::new();
    let persist_session = emit_persist_session && should_persist_session(&event);
    let mut full_refresh = false;
    match event {
        CoreEvent::UrlSubmitted { url } => {
            state.track_url(url.clone());
            state.clear_url_error(&url);
            effects.push(CoreEffect::EnqueueUrlResolution { url });
            recompute_session_status(state);
        }
        CoreEvent::UrlResolved { url } => {
            state.clear_url_error(&url);
            remove_unreferenced_source_url(state, &url);
            recompute_session_status(state);
        }
        CoreEvent::UrlFailed { url, message } => {
            state.set_url_error(url, message);
            recompute_session_status(state);
        }
        CoreEvent::PackageResolved { package } => {
            if !state.has_url(&package.source_url) {
                state.track_url(package.source_url.clone());
            }
            if package.files.is_empty() {
                handle_empty_package_resolution(state, &package);
            } else {
                let incoming_package_id = package.id;
                let mut reassigned_progress = PackageProgressState::default();
                let mut reordered_files = false;
                let previous_package = state
                    .packages
                    .iter()
                    .find(|(_, existing)| existing.key == package.key)
                    .map(|(id, existing)| {
                        let preserve_display_name = existing.display_name != existing.key.as_str()
                            && package.display_name == package.source_url;
                        (*id, preserve_display_name)
                    });

                let mut preserved_display_name = None;
                let mut preserved_priority = None;
                if let Some((previous_package_id, preserve_display_name)) = previous_package
                    && previous_package_id != incoming_package_id
                    && let Some(previous_state) = state.packages.shift_remove(&previous_package_id)
                {
                    reordered_files = previous_state.progress.file_count() > 0;
                    preserved_priority = Some(previous_state.priority);
                    if preserve_display_name {
                        preserved_display_name = Some(previous_state.display_name);
                    }
                    for file in state.files.values_mut() {
                        if file.package_id == previous_package_id {
                            PackageProgressBucket::from_lifecycle(&file.lifecycle)
                                .add_to(&mut reassigned_progress);
                            file.package_id = incoming_package_id;
                        }
                    }
                }

                let keep_existing_name = previous_package.is_some_and(|(_, preserve)| preserve);
                let package_display_name = preserved_display_name.unwrap_or(package.display_name);

                let mut package_error = None;
                match state.packages.entry(incoming_package_id) {
                    indexmap::map::Entry::Occupied(mut entry) => {
                        let package_entry = entry.get_mut();
                        package_entry.key = package.key;
                        if !keep_existing_name {
                            package_entry.display_name = package_display_name;
                        }
                        if let Some(priority) = preserved_priority {
                            package_entry.priority = priority;
                        }
                        package_entry.progress.merge(reassigned_progress);
                    }
                    indexmap::map::Entry::Vacant(entry) => {
                        entry.insert(PackageState {
                            id: incoming_package_id,
                            key: package.key,
                            display_name: package_display_name,
                            progress: reassigned_progress,
                            error: None,
                            priority: preserved_priority.unwrap_or_default(),
                        });
                    }
                }

                for resolved in package.files {
                    let mut collided_package_id = None;
                    let found_existing = mutate_file_with_session_recompute(
                        state,
                        &resolved.file_id,
                        false,
                        |file| {
                            if file.package_id != incoming_package_id {
                                collided_package_id = Some(file.package_id);
                                return false;
                            }
                            file.source_url.clone_from(&package.source_url);
                            file.path.clone_from(&resolved.path);
                            file.size = resolved.size;
                            true
                        },
                    );
                    if let Some(existing_package_id) = collided_package_id {
                        package_error = Some(format!(
                            "path collision on {} with package {}",
                            resolved.file_id, existing_package_id
                        ));
                    } else if !found_existing {
                        let file = FileState {
                            id: resolved.file_id,
                            package_id: incoming_package_id,
                            source_url: package.source_url.clone(),
                            path: resolved.path,
                            size: resolved.size,
                            lifecycle: FileLifecycle::Planned,
                            progress: FileProgressState::default(),
                            accounting: FileAccounting::CurrentRun,
                        };
                        insert_file_state_with_session_recompute(state, file, false);
                    }
                }
                if let Some(package_entry) = state.packages.get_mut(&incoming_package_id) {
                    package_entry.error = package_error;
                }
                if reordered_files {
                    state.reorder_files_by_package_order();
                }
                recompute_session_status(state);
            }
        }
        CoreEvent::FileQueued {
            file_id,
            accounting,
        } => {
            mutate_file(state, &file_id, |file| {
                if file.lifecycle.is_terminal() {
                    return false;
                }
                file.lifecycle = FileLifecycle::Queued;
                file.accounting = accounting;
                true
            });
        }
        CoreEvent::FileStaged {
            file_id,
            accounting,
        } => {
            mutate_file(state, &file_id, |file| {
                if file.lifecycle.is_terminal() {
                    return false;
                }
                file.lifecycle = FileLifecycle::Staged;
                file.accounting = accounting;
                true
            });
        }
        CoreEvent::FileUnstaged { file_id } => {
            if mutate_file(state, &file_id, |file| {
                if !file.lifecycle.is_staged() {
                    return false;
                }
                file.lifecycle = FileLifecycle::Queued;
                true
            }) {
                effects.push(CoreEffect::EnqueueFileDownload { file_id });
            }
        }
        CoreEvent::PackageUnstaged { package_id } => {
            let staged_ids: Vec<FileId> = state
                .package_files(&package_id)
                .filter(|file| file.lifecycle.is_staged())
                .map(|file| file.id.clone())
                .collect();
            for file_id in staged_ids {
                if mutate_file(state, &file_id, |file| {
                    if !file.lifecycle.is_staged() {
                        return false;
                    }
                    file.lifecycle = FileLifecycle::Queued;
                    true
                }) {
                    effects.push(CoreEffect::EnqueueFileDownload { file_id });
                }
            }
        }
        CoreEvent::FileStarted { file_id, size } => {
            mutate_file(state, &file_id, |file| {
                if file.lifecycle.is_terminal() {
                    return false;
                }
                file.size = size;
                file.lifecycle = FileLifecycle::Downloading;
                file.progress = FileProgressState::default();
                file.accounting = FileAccounting::CurrentRun;
                true
            });
        }
        CoreEvent::FileResumeStarted { file_id, size } => {
            mutate_file(state, &file_id, |file| {
                if file.lifecycle.is_terminal() {
                    return false;
                }
                let preserved_verified = file.progress.verified_existing_bytes.min(size);
                let preserved_visible = file.progress.visible_completed_bytes.min(size);
                file.size = size;
                file.lifecycle = FileLifecycle::Downloading;
                file.progress = FileProgressState {
                    verified_existing_bytes: preserved_verified,
                    downloaded_network_bytes: 0,
                    visible_completed_bytes: preserved_visible,
                };
                file.accounting = FileAccounting::CurrentRun;
                true
            });
        }
        CoreEvent::FileProgress {
            file_id,
            total_bytes_delta,
            network_bytes_delta,
        } => {
            mutate_file(state, &file_id, |file| {
                if !file.lifecycle.accepts_progress_update() {
                    return false;
                }
                file.progress.visible_completed_bytes = file
                    .progress
                    .visible_completed_bytes
                    .saturating_add(total_bytes_delta)
                    .min(file.size);
                file.progress.downloaded_network_bytes = file
                    .progress
                    .downloaded_network_bytes
                    .saturating_add(network_bytes_delta)
                    .min(file.size);
                file.lifecycle = FileLifecycle::Downloading;
                true
            });
        }
        CoreEvent::FileVerificationStarted { file_id } => {
            mutate_file(state, &file_id, |file| {
                let (verified_existing_bytes, origin) = match file.lifecycle {
                    FileLifecycle::Complete => (
                        file.size,
                        VerifyOrigin::Complete {
                            downloaded_network_bytes: file
                                .progress
                                .downloaded_network_bytes
                                .min(file.size),
                        },
                    ),
                    FileLifecycle::Queued => (
                        file.progress.verified_existing_bytes.min(file.size),
                        VerifyOrigin::Partial,
                    ),
                    _ => (0, VerifyOrigin::Partial),
                };
                file.lifecycle = FileLifecycle::Verifying(origin);
                file.progress = FileProgressState {
                    verified_existing_bytes,
                    downloaded_network_bytes: 0,
                    visible_completed_bytes: 0,
                };
                true
            });
        }
        CoreEvent::FileVerificationProgress {
            file_id,
            bytes_delta,
        } => {
            mutate_file(state, &file_id, |file| {
                if !file.lifecycle.is_verifying() {
                    return false;
                }
                file.progress.visible_completed_bytes = file
                    .progress
                    .visible_completed_bytes
                    .saturating_add(bytes_delta)
                    .min(file.size);
                true
            });
        }
        CoreEvent::FileReuseDetected {
            file_id,
            reused_bytes,
        } => {
            mutate_file(state, &file_id, |file| {
                if file.lifecycle.is_terminal() {
                    return false;
                }
                file.progress.verified_existing_bytes = file
                    .progress
                    .verified_existing_bytes
                    .saturating_add(reused_bytes)
                    .min(file.size);
                file.progress.visible_completed_bytes = file.progress.visible_completed_bytes.max(
                    file.progress
                        .verified_existing_bytes
                        .saturating_add(file.progress.downloaded_network_bytes)
                        .min(file.size),
                );
                true
            });
        }
        CoreEvent::FileResumeReverified {
            file_id,
            verified_bytes,
        } => {
            mutate_file(state, &file_id, |file| {
                if file.lifecycle.is_terminal() {
                    return false;
                }
                let verified = verified_bytes.min(file.size);
                file.progress.verified_existing_bytes = verified;
                file.progress.visible_completed_bytes = verified;
                file.progress.downloaded_network_bytes = 0;
                true
            });
        }
        CoreEvent::FileCompleted { file_id } | CoreEvent::FileVerificationCompleted { file_id } => {
            complete_file(state, &file_id);
        }
        CoreEvent::FileFailed { file_id, message } => {
            mutate_file(state, &file_id, |file| {
                if file.lifecycle.is_terminal() {
                    return false;
                }
                file.lifecycle = FileLifecycle::Failed { message };
                true
            });
        }
        CoreEvent::FileCancelled { file_id } => {
            mutate_file(state, &file_id, |file| match file.lifecycle {
                FileLifecycle::Complete | FileLifecycle::Failed { .. } | FileLifecycle::Staged => {
                    false
                }
                FileLifecycle::Verifying(VerifyOrigin::Complete {
                    downloaded_network_bytes,
                }) => {
                    file.lifecycle = FileLifecycle::Complete;
                    normalize_completed_file_progress(
                        &mut file.progress,
                        Some(downloaded_network_bytes),
                        file.size,
                    );
                    true
                }
                FileLifecycle::Verifying(VerifyOrigin::Partial)
                | FileLifecycle::Planned
                | FileLifecycle::Queued
                | FileLifecycle::Downloading => {
                    let was_downloading = file.lifecycle.is_downloading();
                    file.lifecycle = FileLifecycle::Queued;
                    if !was_downloading && file.progress.visible_completed_bytes == 0 {
                        file.progress.visible_completed_bytes =
                            file.progress.verified_existing_bytes.min(file.size);
                        file.progress.downloaded_network_bytes = 0;
                    }
                    true
                }
            });
        }
        CoreEvent::FileDeleted { file_id } => {
            if let Some(file) = state.files.shift_remove(&file_id) {
                let before = FileDerivedState::from(&file);
                let resume_path = (!file.lifecycle.is_complete()).then_some(file.path);
                remove_totals_contribution(&mut state.totals, before);
                remove_package_progress(state, before.package_id, before.lifecycle_bucket);
                if !state.package_has_files(&before.package_id) {
                    state.packages.shift_remove(&before.package_id);
                }
                remove_unreferenced_source_url(state, &file.source_url);
                recompute_session_status(state);
                if let Some(path) = resume_path {
                    effects.push(CoreEffect::DeleteResumeArtifacts { path });
                }
            }
        }
        CoreEvent::PackageDeleted { package_id } => {
            if state.packages.shift_remove(&package_id).is_some() {
                let mut removed_source_urls = std::collections::HashSet::new();
                let mut resume_paths = Vec::new();
                let mut remaining_files = FileStateIndex::default();
                for (file_id, file) in std::mem::take(&mut state.files) {
                    if file.package_id == package_id {
                        let before = FileDerivedState::from(&file);
                        let is_complete = file.lifecycle.is_complete();
                        removed_source_urls.insert(file.source_url);
                        if !is_complete {
                            resume_paths.push(file.path);
                        }
                        remove_totals_contribution(&mut state.totals, before);
                    } else {
                        remaining_files.insert(file_id, file);
                    }
                }
                state.files = remaining_files;
                for source_url in removed_source_urls {
                    remove_unreferenced_source_url(state, &source_url);
                }
                recompute_session_status(state);
                effects.extend(
                    resume_paths
                        .into_iter()
                        .map(|path| CoreEffect::DeleteResumeArtifacts { path }),
                );
            }
        }
        CoreEvent::FileRetryRequested { file_id } => {
            let mut delete_path = None;
            if mutate_file(state, &file_id, |file| {
                if !file.lifecycle.is_failed() {
                    return false;
                }
                file.lifecycle = FileLifecycle::Queued;
                file.accounting = FileAccounting::CurrentRun;
                file.progress = FileProgressState::default();
                delete_path = Some(file.path.clone());
                true
            }) {
                if let Some(path) = delete_path {
                    effects.push(CoreEffect::DeleteResumeArtifacts { path });
                }
                effects.push(CoreEffect::EnqueueFileDownload { file_id });
            }
        }
        CoreEvent::FileResetRequested { file_id } => {
            let mut delete_path = None;
            if mutate_file(state, &file_id, |file| {
                file.lifecycle = FileLifecycle::Queued;
                file.accounting = FileAccounting::CurrentRun;
                file.progress = FileProgressState::default();
                delete_path = Some(file.path.clone());
                true
            }) {
                if let Some(path) = delete_path {
                    effects.push(CoreEffect::DeleteOutputArtifacts { path: path.clone() });
                    effects.push(CoreEffect::DeleteResumeArtifacts { path });
                }
                effects.push(CoreEffect::EnqueueFileDownload { file_id });
            }
        }
        CoreEvent::PackageMoveRequested { package_id, delta } => {
            let _ = state.move_package_by(&package_id, delta);
        }
        CoreEvent::PackagePriorityUpdated {
            package_id,
            priority,
        } => {
            if let Some(package) = state.packages.get_mut(&package_id) {
                package.priority = priority;
            }
        }
        CoreEvent::FileMoveRequested { file_id, delta } => {
            let _ = state.move_file_within_package_by(&file_id, delta);
        }
        CoreEvent::RestartReconciled { snapshot } => {
            *state = snapshot.state;
            full_refresh = true;
            for file_id in snapshot.resume_file_ids {
                effects.push(CoreEffect::EnqueueFileDownload { file_id });
            }
        }
    }

    if full_refresh {
        recompute_derived(state);
    }
    if persist_session {
        effects.push(CoreEffect::PersistSession(snapshot_from_state(state)));
    }
    maybe_debug_assert_invariants(state);
    effects
}

fn handle_empty_package_resolution(state: &mut DownloadState, package: &ResolvedPackage) {
    let removed_package_ids: Vec<_> = state
        .packages
        .iter()
        .filter_map(|(id, existing)| (existing.key == package.key).then_some(*id))
        .collect();
    if removed_package_ids.is_empty() {
        remove_unreferenced_source_url(state, &package.source_url);
        recompute_session_status(state);
    } else {
        state
            .packages
            .retain(|_, existing| existing.key != package.key);
        let mut removed_source_urls = std::collections::HashSet::new();
        let mut remaining_files = FileStateIndex::default();
        for (file_id, file) in std::mem::take(&mut state.files) {
            if removed_package_ids.contains(&file.package_id) {
                removed_source_urls.insert(file.source_url);
            } else {
                remaining_files.insert(file_id, file);
            }
        }
        state.files = remaining_files;
        for source_url in removed_source_urls {
            remove_unreferenced_source_url(state, &source_url);
        }
        remove_unreferenced_source_url(state, &package.source_url);
        recompute_derived(state);
    }
}

pub fn reduce(state: &mut DownloadState, event: CoreEvent) -> CoreEffects {
    reduce_impl(state, event, true)
}

#[cfg(any(feature = "tui", test))]
pub(crate) fn reduce_without_session_persist(
    state: &mut DownloadState,
    event: CoreEvent,
) -> CoreEffects {
    reduce_impl(state, event, false)
}

pub(crate) use derived::recompute_derived as rebuild_derived_state;

#[cfg(debug_assertions)]
fn debug_assert_invariants(state: &DownloadState) {
    let mut package_keys = std::collections::HashSet::<
        &crate::core::model::PackageKey,
        rustc_hash::FxBuildHasher,
    >::with_hasher(rustc_hash::FxBuildHasher);
    let package_positions = state
        .packages
        .keys()
        .enumerate()
        .map(|(index, package_id)| (*package_id, index))
        .collect::<HashMap<_, _, rustc_hash::FxBuildHasher>>();
    let mut file_counts = HashMap::<PackageId, usize, rustc_hash::FxBuildHasher>::with_hasher(
        rustc_hash::FxBuildHasher,
    );
    for (package_id, package) in &state.packages {
        debug_assert_eq!(
            package_id, &package.id,
            "package map key must equal package.id"
        );
        let package_key_is_unique = package_keys.insert(&package.key);
        debug_assert!(
            package_key_is_unique,
            "only one package may exist per package key"
        );
        debug_assert_eq!(
            package.status(),
            package_status_from_files(state, package.id),
            "package progress cache must match fresh file scan"
        );
    }
    let mut last_package_position = None::<usize>;
    for (file_id, file) in &state.files {
        debug_assert_eq!(file_id, &file.id, "file map key must equal file.id");
        debug_assert!(
            state.packages.contains_key(&file.package_id),
            "every file must belong to a known package"
        );
        let package_position = *package_positions
            .get(&file.package_id)
            .expect("files must belong to known package positions");
        debug_assert!(
            last_package_position.is_none_or(|last| package_position >= last),
            "files must stay grouped in package order"
        );
        last_package_position = Some(package_position);
        *file_counts.entry(file.package_id).or_default() += 1;
        debug_assert!(
            state.totals.displayed_network_bytes <= state.totals.run_completed_bytes,
            "network bytes cannot exceed visible completed bytes"
        );
    }
    for package in state.packages.values() {
        debug_assert_eq!(
            package.progress.file_count(),
            file_counts.get(&package.id).copied().unwrap_or(0),
            "package progress count must match files in canonical order"
        );
    }
}

#[cfg(test)]
mod tests;
