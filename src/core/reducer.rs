#[cfg(debug_assertions)]
use std::collections::HashMap;

use crate::core::model::{
    DownloadState, FileAccounting, FileId, FileLifecycle, FileProgressState, FileState,
    FileStateIndex, PackageId, PackageKey, PackageProgressState, PackageState, PackageStatus,
    SessionRunStatus, UrlId,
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
#[cfg(all(test, feature = "tui"))]
pub(crate) use snapshot_persist::{
    reset_snapshot_from_state_call_count, snapshot_from_state_call_count,
};
pub use snapshot_persist::{snapshot_from_state, state_from_snapshot};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFile {
    pub file_id: FileId,
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageCollision {
    pub file_id: FileId,
    pub existing_package_id: PackageId,
    pub incoming_package_id: PackageId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPackage {
    pub id: PackageId,
    pub key: PackageKey,
    pub source_url: UrlId,
    pub display_name: String,
    pub files: Vec<ResolvedFile>,
    pub collision: Option<PackageCollision>,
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
        reused_chunks: usize,
    },
    FileResumeReverified {
        file_id: FileId,
        verified_bytes: u64,
        verified_chunks: usize,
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
    FileMoveRequested {
        file_id: FileId,
        delta: isize,
    },
    RestartReconciled {
        snapshot: RestartSnapshot,
    },
    Tick,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEffect {
    PersistSession(SessionSnapshot),
    EnqueueUrlResolution { url: UrlId },
    EnqueueFileDownload { file_id: FileId },
    DeleteOutputArtifacts { path: String },
    DeleteResumeArtifacts { path: String },
    PublishStatusMessage(String),
    PublishViewSnapshot,
}

pub type CoreEffects = SmallVec<[CoreEffect; 2]>;

fn remove_unreferenced_source_url(state: &mut DownloadState, source_url: &UrlId) {
    if !state
        .files
        .values()
        .any(|file| file.source_url == *source_url)
    {
        state.remove_url(source_url);
    }
}

#[cfg(any(test, debug_assertions))]
fn package_status_from_files(state: &DownloadState, package_id: PackageId) -> PackageStatus {
    let Some(package) = state.packages.get(&package_id) else {
        return PackageStatus::Pending;
    };

    let mut has_downloading = false;
    let mut has_failed = false;
    let mut has_queued = false;
    let mut has_complete = false;
    let mut file_count = 0_usize;

    for file in state.package_files(&package_id) {
        file_count = file_count.saturating_add(1);
        match file.lifecycle {
            FileLifecycle::Downloading => has_downloading = true,
            FileLifecycle::Failed { .. } => has_failed = true,
            FileLifecycle::Queued | FileLifecycle::Planned | FileLifecycle::Verifying { .. } => {
                has_queued = true;
            }
            FileLifecycle::Complete => has_complete = true,
        }
    }

    if package.error.is_some() || has_failed {
        PackageStatus::Failed
    } else if has_downloading {
        PackageStatus::Downloading
    } else if has_complete && (has_queued || has_downloading) {
        PackageStatus::Partial
    } else if has_complete && file_count > 0 {
        PackageStatus::Complete
    } else if has_queued {
        PackageStatus::Queued
    } else {
        PackageStatus::Pending
    }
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
) where
    F: FnOnce(&mut FileState),
{
    let delta = state.files.get_mut(file_id).map(|file| {
        let before = FileDerivedState::from(&*file);
        mutation(file);
        let after = FileDerivedState::from(&*file);
        (before, after)
    });
    if let Some((before, after)) = delta {
        derived::apply_file_change(state, file_id, before, after, recompute_session);
    }
}

fn mutate_file<F>(state: &mut DownloadState, file_id: &FileId, mutation: F)
where
    F: FnOnce(&mut FileState),
{
    mutate_file_with_session_recompute(state, file_id, true, mutation);
}

fn complete_file(state: &mut DownloadState, file_id: &FileId) {
    if state
        .files
        .get(file_id)
        .is_some_and(|file| !file.lifecycle.is_terminal())
    {
        mutate_file(state, file_id, |file| {
            let restore_network_bytes = match file.lifecycle {
                FileLifecycle::Verifying {
                    origin_complete: true,
                    restore_downloaded_network_bytes,
                } => Some(restore_downloaded_network_bytes),
                _ => None,
            };
            file.lifecycle = FileLifecycle::Complete;
            normalize_completed_file_progress(&mut file.progress, restore_network_bytes, file.size);
        });
    }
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
            state.track_url(package.source_url.clone());
            if package.files.is_empty() {
                handle_empty_package_resolution(state, &package, &mut effects, persist_session);
                return effects;
            }
            let incoming_package_id = package.id;
            let mut reassigned_progress = Vec::new();
            let mut reordered_files = false;
            let previous_package = state
                .packages
                .iter()
                .find(|(_, existing)| existing.key == package.key)
                .map(|(id, existing)| (*id, existing.clone()));

            if let Some((previous_package_id, _)) = previous_package.as_ref()
                && previous_package_id != &incoming_package_id
                && let Some(previous_state) = state.packages.shift_remove(previous_package_id)
            {
                reordered_files = previous_state.progress.file_count() > 0;
                for file in state.files.values_mut() {
                    if file.package_id == *previous_package_id {
                        reassigned_progress
                            .push(PackageProgressBucket::from_lifecycle(&file.lifecycle));
                        file.package_id = incoming_package_id;
                    }
                }
            }

            let preserve_display_name = previous_package
                .as_ref()
                .map(|(_, existing)| existing)
                .is_some_and(|existing| {
                    existing.display_name != existing.key.as_str()
                        && package.display_name == package.source_url
                });
            let package_display_name = if preserve_display_name {
                previous_package.as_ref().map_or_else(
                    || package.display_name.clone(),
                    |(_, existing)| existing.display_name.clone(),
                )
            } else {
                package.display_name.clone()
            };

            let mut package_error = package
                .collision
                .as_ref()
                .map(|collision| format!("path collision on {}", collision.file_id));
            {
                let package_entry =
                    state
                        .packages
                        .entry(incoming_package_id)
                        .or_insert_with(|| PackageState {
                            id: incoming_package_id,
                            key: package.key.clone(),
                            display_name: package_display_name.clone(),
                            progress: PackageProgressState::default(),
                            error: None,
                        });
                package_entry.key = package.key.clone();
                if !preserve_display_name {
                    package_entry.display_name = package_display_name;
                }
            }
            for lifecycle_bucket in reassigned_progress {
                add_package_progress(state, incoming_package_id, lifecycle_bucket);
            }

            if let Some(collision) = package.collision {
                effects.push(CoreEffect::PublishStatusMessage(format!(
                    "Package {} rejected file {} because it collides with {}",
                    collision.incoming_package_id, collision.file_id, collision.existing_package_id
                )));
            }

            for resolved in package.files {
                let existing_package_id = state
                    .files
                    .get(&resolved.file_id)
                    .map(|existing| existing.package_id);
                match existing_package_id {
                    Some(existing_package_id) if existing_package_id != incoming_package_id => {
                        package_error = Some(format!(
                            "path collision on {} with package {}",
                            resolved.file_id, existing_package_id
                        ));
                    }
                    Some(_) => {
                        if state.files.contains_key(&resolved.file_id) {
                            mutate_file_with_session_recompute(
                                state,
                                &resolved.file_id,
                                false,
                                |file| {
                                    file.source_url.clone_from(&package.source_url);
                                    file.path.clone_from(&resolved.path);
                                    file.size = resolved.size;
                                },
                            );
                        }
                    }
                    None => {
                        let file = FileState {
                            id: resolved.file_id.clone(),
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
            }
            if let Some(package_entry) = state.packages.get_mut(&incoming_package_id) {
                package_entry.error = package_error;
            }
            if reordered_files {
                state.reorder_files_by_package_order();
            }
            recompute_session_status(state);
        }
        CoreEvent::FileQueued { file_id } => {
            if state
                .files
                .get(&file_id)
                .is_some_and(|file| !file.lifecycle.is_terminal())
            {
                mutate_file(state, &file_id, |file| {
                    file.lifecycle = FileLifecycle::Queued;
                });
            }
        }
        CoreEvent::FileStarted { file_id, size } => {
            if state
                .files
                .get(&file_id)
                .is_some_and(|file| !file.lifecycle.is_terminal())
            {
                mutate_file(state, &file_id, |file| {
                    file.size = size;
                    file.lifecycle = FileLifecycle::Downloading;
                    file.progress = FileProgressState::default();
                    file.accounting = FileAccounting::CurrentRun;
                });
            }
        }
        CoreEvent::FileResumeStarted { file_id, size } => {
            if state
                .files
                .get(&file_id)
                .is_some_and(|file| !file.lifecycle.is_terminal())
            {
                mutate_file(state, &file_id, |file| {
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
                });
            }
        }
        CoreEvent::FileProgress {
            file_id,
            total_bytes_delta,
            network_bytes_delta,
        } => {
            if state.files.contains_key(&file_id) {
                mutate_file(state, &file_id, |file| {
                    if match file.lifecycle {
                        FileLifecycle::Downloading
                        | FileLifecycle::Queued
                        | FileLifecycle::Verifying {
                            origin_complete: false,
                            ..
                        } => true,
                        FileLifecycle::Planned
                        | FileLifecycle::Complete
                        | FileLifecycle::Failed { .. }
                        | FileLifecycle::Verifying {
                            origin_complete: true,
                            ..
                        } => false,
                    } {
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
                        if match file.lifecycle {
                            FileLifecycle::Queued
                            | FileLifecycle::Verifying {
                                origin_complete: false,
                                ..
                            } => true,
                            FileLifecycle::Planned
                            | FileLifecycle::Downloading
                            | FileLifecycle::Complete
                            | FileLifecycle::Failed { .. }
                            | FileLifecycle::Verifying {
                                origin_complete: true,
                                ..
                            } => false,
                        } {
                            file.lifecycle = FileLifecycle::Downloading;
                        }
                    }
                });
            }
        }
        CoreEvent::FileVerificationStarted { file_id } => {
            if state.files.contains_key(&file_id) {
                mutate_file(state, &file_id, |file| {
                    let (verified_existing_bytes, origin_complete, restore_network_bytes) =
                        match file.lifecycle {
                            FileLifecycle::Complete => (
                                file.size,
                                true,
                                file.progress.downloaded_network_bytes.min(file.size),
                            ),
                            FileLifecycle::Queued => (
                                file.progress.verified_existing_bytes.min(file.size),
                                false,
                                0,
                            ),
                            _ => (0, false, 0),
                        };
                    file.lifecycle = FileLifecycle::Verifying {
                        origin_complete,
                        restore_downloaded_network_bytes: restore_network_bytes,
                    };
                    file.progress = FileProgressState {
                        verified_existing_bytes,
                        downloaded_network_bytes: 0,
                        visible_completed_bytes: 0,
                    };
                });
            }
        }
        CoreEvent::FileVerificationProgress {
            file_id,
            bytes_delta,
        } => {
            if state
                .files
                .get(&file_id)
                .is_some_and(|file| file.lifecycle.is_verifying())
            {
                mutate_file(state, &file_id, |file| {
                    file.progress.visible_completed_bytes = file
                        .progress
                        .visible_completed_bytes
                        .saturating_add(bytes_delta)
                        .min(file.size);
                });
            }
        }
        CoreEvent::FileReuseDetected {
            file_id,
            reused_bytes,
            reused_chunks: _,
        } => {
            if state
                .files
                .get(&file_id)
                .is_some_and(|file| !file.lifecycle.is_terminal())
            {
                mutate_file(state, &file_id, |file| {
                    file.progress.verified_existing_bytes = file
                        .progress
                        .verified_existing_bytes
                        .saturating_add(reused_bytes)
                        .min(file.size);
                    file.progress.visible_completed_bytes =
                        file.progress.visible_completed_bytes.max(
                            file.progress
                                .verified_existing_bytes
                                .saturating_add(file.progress.downloaded_network_bytes)
                                .min(file.size),
                        );
                });
            }
        }
        CoreEvent::FileResumeReverified {
            file_id,
            verified_bytes,
            verified_chunks: _,
        } => {
            if state
                .files
                .get(&file_id)
                .is_some_and(|file| !file.lifecycle.is_terminal())
            {
                mutate_file(state, &file_id, |file| {
                    let verified = verified_bytes.min(file.size);
                    file.progress.verified_existing_bytes = verified;
                    file.progress.visible_completed_bytes = verified;
                    file.progress.downloaded_network_bytes = 0;
                });
            }
        }
        CoreEvent::FileCompleted { file_id } | CoreEvent::FileVerificationCompleted { file_id } => {
            complete_file(state, &file_id);
        }
        CoreEvent::FileFailed { file_id, message } => {
            if state.files.contains_key(&file_id) {
                mutate_file(state, &file_id, |file| {
                    if !file.lifecycle.is_terminal() {
                        file.lifecycle = FileLifecycle::Failed { message };
                    }
                });
            }
        }
        CoreEvent::FileCancelled { file_id } => {
            if state.files.contains_key(&file_id) {
                mutate_file(state, &file_id, |file| match file.lifecycle {
                    FileLifecycle::Complete | FileLifecycle::Failed { .. } => {}
                    FileLifecycle::Verifying {
                        origin_complete: true,
                        restore_downloaded_network_bytes,
                    } => {
                        file.lifecycle = FileLifecycle::Complete;
                        normalize_completed_file_progress(
                            &mut file.progress,
                            Some(restore_downloaded_network_bytes),
                            file.size,
                        );
                    }
                    FileLifecycle::Verifying {
                        origin_complete: false,
                        ..
                    } => {
                        file.lifecycle = FileLifecycle::Queued;
                        if file.progress.visible_completed_bytes == 0 {
                            file.progress.visible_completed_bytes =
                                file.progress.verified_existing_bytes.min(file.size);
                            file.progress.downloaded_network_bytes = 0;
                        }
                    }
                    FileLifecycle::Planned | FileLifecycle::Queued | FileLifecycle::Downloading => {
                        let was_downloading = file.lifecycle.is_downloading();
                        file.lifecycle = FileLifecycle::Queued;
                        if !was_downloading && file.progress.visible_completed_bytes == 0 {
                            file.progress.visible_completed_bytes =
                                file.progress.verified_existing_bytes.min(file.size);
                            file.progress.downloaded_network_bytes = 0;
                        }
                    }
                });
            }
        }
        CoreEvent::FileDeleted { file_id } => {
            if let Some(file) = state.files.shift_remove(&file_id) {
                if state.selection.as_ref() == Some(&file_id) {
                    state.selection = None;
                }
                let before = FileDerivedState::from(&file);
                let source_url = file.source_url.clone();
                let resume_path = (!file.lifecycle.is_complete()).then(|| file.path.clone());
                remove_totals_contribution(&mut state.totals, before);
                remove_package_progress(state, before.package_id, before.lifecycle_bucket);
                if !state.package_has_files(&before.package_id) {
                    state.packages.shift_remove(&before.package_id);
                }
                remove_unreferenced_source_url(state, &source_url);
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
                        if state.selection.as_ref() == Some(&file_id) {
                            state.selection = None;
                        }
                        let before = FileDerivedState::from(&file);
                        removed_source_urls.insert(file.source_url.clone());
                        if !file.lifecycle.is_complete() {
                            resume_paths.push(file.path.clone());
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
            if state
                .files
                .get(&file_id)
                .is_some_and(|file| file.lifecycle.is_failed())
            {
                mutate_file(state, &file_id, |file| {
                    file.lifecycle = FileLifecycle::Queued;
                    file.accounting = FileAccounting::CurrentRun;
                    file.progress.visible_completed_bytes = 0;
                    file.progress.downloaded_network_bytes = 0;
                    file.progress.verified_existing_bytes = 0;
                    effects.push(CoreEffect::DeleteResumeArtifacts {
                        path: file.path.clone(),
                    });
                    effects.push(CoreEffect::EnqueueFileDownload {
                        file_id: file_id.clone(),
                    });
                });
            }
        }
        CoreEvent::FileResetRequested { file_id } => {
            if state.files.contains_key(&file_id) {
                mutate_file(state, &file_id, |file| {
                    file.lifecycle = FileLifecycle::Queued;
                    file.accounting = FileAccounting::CurrentRun;
                    file.progress = FileProgressState::default();
                    effects.push(CoreEffect::DeleteOutputArtifacts {
                        path: file.path.clone(),
                    });
                    effects.push(CoreEffect::DeleteResumeArtifacts {
                        path: file.path.clone(),
                    });
                    effects.push(CoreEffect::EnqueueFileDownload {
                        file_id: file_id.clone(),
                    });
                });
            }
        }
        CoreEvent::PackageMoveRequested { package_id, delta } => {
            let _ = state.move_package_by(&package_id, delta);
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
        CoreEvent::Tick => {}
    }

    if full_refresh {
        recompute_derived(state);
    }
    if persist_session {
        effects.push(CoreEffect::PersistSession(snapshot_from_state(state)));
    }
    effects.push(CoreEffect::PublishViewSnapshot);
    maybe_debug_assert_invariants(state);
    effects
}

fn handle_empty_package_resolution(
    state: &mut DownloadState,
    package: &ResolvedPackage,
    effects: &mut SmallVec<[CoreEffect; 2]>,
    persist_session: bool,
) {
    if let Some(collision) = package.collision.as_ref() {
        effects.push(CoreEffect::PublishStatusMessage(format!(
            "Package {} rejected file {} because it collides with {}",
            collision.incoming_package_id, collision.file_id, collision.existing_package_id
        )));
    }
    let removed_package_ids: Vec<_> = state
        .packages
        .iter()
        .filter_map(|(id, existing)| (existing.key == package.key).then_some(*id))
        .collect();
    if !removed_package_ids.is_empty() {
        state
            .packages
            .retain(|_, existing| existing.key != package.key);
        let mut removed_source_urls = std::collections::HashSet::new();
        state.files.retain(|file_id, file| {
            if removed_package_ids.contains(&file.package_id) {
                if state.selection.as_ref() == Some(file_id) {
                    state.selection = None;
                }
                removed_source_urls.insert(file.source_url.clone());
                false
            } else {
                true
            }
        });
        for source_url in removed_source_urls {
            remove_unreferenced_source_url(state, &source_url);
        }
        recompute_derived(state);
    }
    remove_unreferenced_source_url(state, &package.source_url);
    recompute_session_status(state);
    if persist_session {
        effects.push(CoreEffect::PersistSession(snapshot_from_state(state)));
    }
    effects.push(CoreEffect::PublishViewSnapshot);
    maybe_debug_assert_invariants(state);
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

pub(crate) fn rebuild_derived_state(state: &mut DownloadState) {
    recompute_derived(state);
}

#[cfg(debug_assertions)]
fn debug_assert_invariants(state: &DownloadState) {
    let mut package_keys = std::collections::HashSet::new();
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
        let package_key_is_unique = package_keys.insert(package.key.clone());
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
