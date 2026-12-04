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
mod tests {
    #![allow(clippy::redundant_clone, clippy::redundant_closure_for_method_calls)]
    use super::*;

    fn package_id(raw: &str, source_url: &str) -> PackageId {
        PackageId::parse_or_key(raw, &crate::core::PackageKey::new(source_url))
    }

    fn insert_package(
        state: &mut DownloadState,
        package_id: PackageId,
        source_url: &str,
        files: &[(&str, u64)],
    ) {
        state.packages.insert(
            package_id,
            PackageState {
                id: package_id,
                key: crate::core::PackageKey::new(source_url.to_string()),
                display_name: source_url.to_string(),
                progress: PackageProgressState {
                    queued: files.len(),
                    ..PackageProgressState::default()
                },
                error: None,
            },
        );
        for (file_id, size) in files {
            state.files.insert(
                (*file_id).to_string().into(),
                FileState {
                    id: (*file_id).to_string().into(),
                    package_id,
                    source_url: source_url.to_string(),
                    path: (*file_id).to_string(),
                    size: *size,
                    lifecycle: FileLifecycle::Queued,
                    progress: FileProgressState::default(),
                    accounting: FileAccounting::CurrentRun,
                },
            );
        }
    }

    fn sample_state() -> DownloadState {
        let pkg_id = package_id("pkg", "pkg");
        let mut state = DownloadState::new(crate::core::SessionMeta::new());
        state.packages.insert(
            pkg_id,
            PackageState {
                id: pkg_id,
                key: crate::core::PackageKey::new("pkg".to_string().clone()),
                display_name: "pkg".to_string(),
                progress: PackageProgressState {
                    queued: 1,
                    ..PackageProgressState::default()
                },
                error: None,
            },
        );
        state.files.insert(
            "file.bin".to_string().into(),
            FileState {
                id: "file.bin".to_string().into(),
                package_id: pkg_id,
                source_url: "pkg".to_string(),
                path: "file.bin".to_string(),
                size: 100,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );
        state
    }

    #[test]
    fn file_cannot_be_duplicated_by_repeated_events() {
        let mut state = DownloadState::default();
        reduce(
            &mut state,
            CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id("pkg", "pkg"),
                    source_url: "pkg".to_string(),
                    key: crate::core::PackageKey::new("pkg".to_string().clone()),
                    display_name: "pkg".to_string(),
                    files: vec![
                        ResolvedFile {
                            file_id: "a.bin".to_string().into(),
                            path: "a.bin".to_string(),
                            size: 10,
                        },
                        ResolvedFile {
                            file_id: "a.bin".to_string().into(),
                            path: "a.bin".to_string(),
                            size: 10,
                        },
                    ],
                    collision: None,
                },
            },
        );
        assert_eq!(state.files.len(), 1);
        assert_eq!(
            state.package_file_ids(&package_id("pkg", "pkg")),
            vec!["a.bin".to_string()]
        );
    }

    #[test]
    fn package_resolved_creates_only_resolved_package_for_submitted_url() {
        let mut state = DownloadState::default();
        reduce(
            &mut state,
            CoreEvent::UrlSubmitted {
                url: "https://mega.nz/folder/test".to_string(),
            },
        );

        reduce(
            &mut state,
            CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id("resolved-folder", "https://mega.nz/folder/test"),
                    source_url: "https://mega.nz/folder/test".to_string(),
                    key: crate::core::PackageKey::new(
                        "https://mega.nz/folder/test".to_string().clone(),
                    ),
                    display_name: "Resolved Folder".to_string(),
                    files: vec![ResolvedFile {
                        file_id: "a.bin".to_string().into(),
                        path: "a.bin".to_string(),
                        size: 10,
                    }],
                    collision: None,
                },
            },
        );

        assert!(!state.packages.contains_key(&package_id(
            "https://mega.nz/folder/test",
            "https://mega.nz/folder/test"
        )));
        assert_eq!(state.packages.len(), 1);
        let resolved_id = package_id("resolved-folder", "https://mega.nz/folder/test");
        assert_eq!(
            state.packages[&resolved_id].key.as_str(),
            "https://mega.nz/folder/test"
        );
        assert_eq!(
            state.package_file_ids(&resolved_id),
            vec!["a.bin".to_string()]
        );
        assert_eq!(
            state.urls.keys().cloned().collect::<Vec<_>>(),
            vec!["https://mega.nz/folder/test".to_string()]
        );
    }

    #[test]
    fn package_resolved_tracks_source_url_without_prior_submit() {
        let mut state = DownloadState::default();

        reduce(
            &mut state,
            CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id("pkg", "https://mega.nz/folder/persist"),
                    source_url: "https://mega.nz/folder/persist".to_string(),
                    key: crate::core::PackageKey::new(
                        "https://mega.nz/folder/persist".to_string().clone(),
                    ),
                    display_name: "Persist".to_string(),
                    files: vec![ResolvedFile {
                        file_id: "episode-1.mkv".to_string().into(),
                        path: "episode-1.mkv".to_string(),
                        size: 128,
                    }],
                    collision: None,
                },
            },
        );

        assert_eq!(
            state.urls.keys().cloned().collect::<Vec<_>>(),
            vec!["https://mega.nz/folder/persist".to_string()]
        );
    }

    #[test]
    fn submitting_url_after_all_files_complete_reopens_session() {
        let mut state = sample_state();
        let file_id = FileId::from("file.bin");
        state.files.get_mut(&file_id).unwrap().lifecycle = FileLifecycle::Complete;
        state
            .packages
            .get_mut(&package_id("pkg", "pkg"))
            .unwrap()
            .progress = PackageProgressState {
            complete: 1,
            ..PackageProgressState::default()
        };
        state.session_meta.status = SessionRunStatus::Completed;

        reduce(
            &mut state,
            CoreEvent::UrlSubmitted {
                url: "https://mega.nz/file/pending".to_string(),
            },
        );

        assert_eq!(state.session_meta.status, SessionRunStatus::InProgress);
    }

    #[test]
    fn empty_session_stays_in_progress_after_empty_url_resolution() {
        let mut state = DownloadState::default();
        let url = "https://mega.nz/file/empty".to_string();

        reduce(&mut state, CoreEvent::UrlSubmitted { url: url.clone() });
        reduce(&mut state, CoreEvent::UrlResolved { url });

        assert_eq!(state.session_meta.status, SessionRunStatus::InProgress);
    }

    #[test]
    fn package_resolved_with_no_files_does_not_leave_resume_url_state() {
        let mut state = DownloadState::default();
        let effects = reduce(
            &mut state,
            CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id("failed-pkg", "https://mega.nz/folder/failed"),
                    source_url: "https://mega.nz/folder/failed".to_string(),
                    key: crate::core::PackageKey::new(
                        "https://mega.nz/folder/failed".to_string().clone(),
                    ),
                    display_name: "Failed package".to_string(),
                    files: Vec::new(),
                    collision: Some(PackageCollision {
                        file_id: "duplicate.bin".to_string().into(),
                        existing_package_id: package_id(
                            "existing",
                            "https://mega.nz/folder/failed",
                        ),
                        incoming_package_id: package_id(
                            "failed-pkg",
                            "https://mega.nz/folder/failed",
                        ),
                    }),
                },
            },
        );

        assert!(state.packages.is_empty());
        assert!(state.files.is_empty());
        assert!(state.urls.is_empty());
        assert!(effects.iter().any(|effect| matches!(
            effect,
            CoreEffect::PersistSession(snapshot)
                if snapshot.urls.is_empty() && snapshot.packages.is_empty()
        )));
        assert!(effects.iter().any(|effect| matches!(
            effect,
            CoreEffect::PublishStatusMessage(message)
                if message.contains("duplicate.bin")
        )));
    }

    #[test]
    fn package_resolved_emits_persist_effect_by_default() {
        let mut state = DownloadState::default();
        let effects = reduce(
            &mut state,
            CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id("pkg", "https://mega.nz/folder/persist"),
                    source_url: "https://mega.nz/folder/persist".to_string(),
                    key: crate::core::PackageKey::new(
                        "https://mega.nz/folder/persist".to_string().clone(),
                    ),
                    display_name: "Persist".to_string(),
                    files: vec![ResolvedFile {
                        file_id: "episode-1.mkv".to_string().into(),
                        path: "episode-1.mkv".to_string(),
                        size: 128,
                    }],
                    collision: None,
                },
            },
        );

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, CoreEffect::PersistSession(_)))
        );
    }

    #[test]
    fn package_resolved_can_suppress_persist_effect() {
        let mut state = DownloadState::default();
        let effects = reduce_without_session_persist(
            &mut state,
            CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id("pkg", "https://mega.nz/folder/persist"),
                    source_url: "https://mega.nz/folder/persist".to_string(),
                    key: crate::core::PackageKey::new(
                        "https://mega.nz/folder/persist".to_string().clone(),
                    ),
                    display_name: "Persist".to_string(),
                    files: vec![ResolvedFile {
                        file_id: "episode-1.mkv".to_string().into(),
                        path: "episode-1.mkv".to_string(),
                        size: 128,
                    }],
                    collision: None,
                },
            },
        );

        assert!(
            effects
                .iter()
                .all(|effect| !matches!(effect, CoreEffect::PersistSession(_)))
        );
        assert_eq!(
            state.urls.keys().cloned().collect::<Vec<_>>(),
            vec!["https://mega.nz/folder/persist".to_string()]
        );
        assert_eq!(state.files.len(), 1);
    }

    #[test]
    fn empty_package_resolution_can_suppress_early_persist_effect() {
        let mut state = DownloadState::default();
        let effects = reduce_without_session_persist(
            &mut state,
            CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id("failed-pkg", "https://mega.nz/folder/failed"),
                    source_url: "https://mega.nz/folder/failed".to_string(),
                    key: crate::core::PackageKey::new(
                        "https://mega.nz/folder/failed".to_string().clone(),
                    ),
                    display_name: "Failed package".to_string(),
                    files: Vec::new(),
                    collision: Some(PackageCollision {
                        file_id: "duplicate.bin".to_string().into(),
                        existing_package_id: package_id(
                            "existing",
                            "https://mega.nz/folder/failed",
                        ),
                        incoming_package_id: package_id(
                            "failed-pkg",
                            "https://mega.nz/folder/failed",
                        ),
                    }),
                },
            },
        );

        assert!(
            effects
                .iter()
                .all(|effect| !matches!(effect, CoreEffect::PersistSession(_)))
        );
        assert!(effects.iter().any(|effect| matches!(
            effect,
            CoreEffect::PublishStatusMessage(message)
                if message.contains("duplicate.bin")
        )));
    }

    #[test]
    fn package_resolved_reuses_existing_nonempty_package_for_same_source_url() {
        let mut state = DownloadState::default();
        let existing_id = package_id("batch-existing", "https://mega.nz/folder/test");
        state.packages.insert(
            existing_id,
            PackageState {
                id: existing_id,
                key: crate::core::PackageKey::new(
                    "https://mega.nz/folder/test".to_string().clone(),
                ),
                display_name: "Folder".to_string(),
                progress: PackageProgressState {
                    queued: 1,
                    ..PackageProgressState::default()
                },
                error: None,
            },
        );
        state.files.insert(
            "a.bin".to_string().into(),
            FileState {
                id: "a.bin".to_string().into(),
                package_id: existing_id,
                source_url: "https://mega.nz/folder/test".to_string(),
                path: "folder/a.bin".to_string(),
                size: 10,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );

        reduce(
            &mut state,
            CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id("https://mega.nz/folder/test", "https://mega.nz/folder/test"),
                    source_url: "https://mega.nz/folder/test".to_string(),
                    key: crate::core::PackageKey::new(
                        "https://mega.nz/folder/test".to_string().clone(),
                    ),
                    display_name: "Folder".to_string(),
                    files: vec![ResolvedFile {
                        file_id: "b.bin".to_string().into(),
                        path: "folder/b.bin".to_string(),
                        size: 20,
                    }],
                    collision: None,
                },
            },
        );

        assert_eq!(state.packages.len(), 1);
        let canonical_id = package_id("https://mega.nz/folder/test", "https://mega.nz/folder/test");
        let package = &state.packages[&canonical_id];
        assert_eq!(package.key.as_str(), "https://mega.nz/folder/test");
        assert_eq!(
            state.package_file_ids(&canonical_id),
            vec!["a.bin".to_string(), "b.bin".to_string()]
        );
        assert_eq!(package.display_name, "Folder");
        assert_eq!(state.files["a.bin"].package_id, canonical_id);
        assert_eq!(state.files["b.bin"].package_id, canonical_id);
    }

    #[test]
    fn package_resolved_placeholder_refresh_does_not_clobber_resolved_display_name() {
        let mut state = DownloadState::default();
        let existing_id = package_id("pkg-a", "https://mega.nz/folder/pkg-a");
        state.packages.insert(
            existing_id,
            PackageState {
                id: existing_id,
                key: crate::core::PackageKey::new(
                    "https://mega.nz/folder/pkg-a".to_string().clone(),
                ),
                display_name: "Package A".to_string(),
                progress: PackageProgressState {
                    queued: 1,
                    ..PackageProgressState::default()
                },
                error: None,
            },
        );
        state.files.insert(
            "a.bin".to_string().into(),
            FileState {
                id: "a.bin".to_string().into(),
                package_id: existing_id,
                source_url: "https://mega.nz/folder/pkg-a".to_string(),
                path: "a.bin".to_string(),
                size: 10,
                lifecycle: FileLifecycle::Failed {
                    message: "boom".to_string(),
                },
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );

        reduce(
            &mut state,
            CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id(
                        "https://mega.nz/folder/pkg-a",
                        "https://mega.nz/folder/pkg-a",
                    ),
                    source_url: "https://mega.nz/folder/pkg-a".to_string(),
                    key: crate::core::PackageKey::new(
                        "https://mega.nz/folder/pkg-a".to_string().clone(),
                    ),
                    display_name: "https://mega.nz/folder/pkg-a".to_string(),
                    files: vec![ResolvedFile {
                        file_id: "a.bin".to_string().into(),
                        path: "a.bin".to_string(),
                        size: 10,
                    }],
                    collision: None,
                },
            },
        );

        assert_eq!(state.packages.len(), 1);
        let canonical_id = package_id(
            "https://mega.nz/folder/pkg-a",
            "https://mega.nz/folder/pkg-a",
        );
        let package = &state.packages[&canonical_id];
        assert_eq!(package.key.as_str(), "https://mega.nz/folder/pkg-a");
        assert_eq!(package.display_name, "Package A");
        assert_eq!(
            state.package_file_ids(&canonical_id),
            vec!["a.bin".to_string()]
        );
    }

    #[test]
    fn package_resolved_reassigns_existing_files_to_new_package_id_for_same_url() {
        let mut state = DownloadState::default();
        let old_id = package_id("https://mega.nz/folder/test", "https://mega.nz/folder/test");
        state.packages.insert(
            old_id,
            PackageState {
                id: old_id,
                key: crate::core::PackageKey::new(
                    "https://mega.nz/folder/test".to_string().clone(),
                ),
                display_name: "https://mega.nz/folder/test".to_string(),
                progress: PackageProgressState {
                    queued: 1,
                    ..PackageProgressState::default()
                },
                error: None,
            },
        );
        state.files.insert(
            "a.bin".to_string().into(),
            FileState {
                id: "a.bin".to_string().into(),
                package_id: old_id,
                source_url: "https://mega.nz/folder/test".to_string(),
                path: "folder/a.bin".to_string(),
                size: 10,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );

        reduce(
            &mut state,
            CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id("batch-folder", "https://mega.nz/folder/test"),
                    source_url: "https://mega.nz/folder/test".to_string(),
                    key: crate::core::PackageKey::new(
                        "https://mega.nz/folder/test".to_string().clone(),
                    ),
                    display_name: "Folder".to_string(),
                    files: vec![ResolvedFile {
                        file_id: "b.bin".to_string().into(),
                        path: "folder/b.bin".to_string(),
                        size: 20,
                    }],
                    collision: None,
                },
            },
        );

        assert_eq!(state.packages.len(), 1);
        assert!(!state.packages.contains_key(&old_id));
        let batch_id = package_id("batch-folder", "https://mega.nz/folder/test");
        let package = &state.packages[&batch_id];
        assert_eq!(package.key.as_str(), "https://mega.nz/folder/test");
        assert_eq!(package.display_name, "Folder");
        assert_eq!(
            state.package_file_ids(&batch_id),
            vec!["a.bin".to_string(), "b.bin".to_string()]
        );
        assert_eq!(state.files["a.bin"].package_id, batch_id);
        assert_eq!(state.files["b.bin"].package_id, batch_id);
    }

    #[test]
    fn deleted_file_is_removed_from_core_state() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileDeleted {
                file_id: "file.bin".to_string().into(),
            },
        );
        assert!(!state.files.contains_key("file.bin"));
        assert!(state.packages.is_empty());
    }

    #[test]
    fn deleting_last_file_removes_source_url_from_resume_state() {
        let mut state = sample_state();
        state.track_url("pkg".to_string());

        let effects = reduce(
            &mut state,
            CoreEvent::FileDeleted {
                file_id: "file.bin".to_string().into(),
            },
        );

        assert!(state.urls.is_empty());
        let saved = effects.iter().find_map(|effect| match effect {
            CoreEffect::PersistSession(snapshot) => Some(snapshot),
            _ => None,
        });
        assert!(saved.is_some_and(|snapshot| snapshot.urls.is_empty()));
    }

    #[test]
    fn deleting_middle_source_url_preserves_other_resume_urls_in_order() {
        let pkg_a = package_id("pkg-a", "url-a");
        let pkg_b = package_id("pkg-b", "url-b");
        let pkg_c = package_id("pkg-c", "url-c");
        let mut state = DownloadState::new(crate::core::SessionMeta::new());
        for url in [
            "url-a".to_string(),
            "url-b".to_string(),
            "url-c".to_string(),
        ] {
            state.track_url(url);
        }
        for (pkg_id, url, file_id) in [
            (pkg_a, "url-a", "a.bin"),
            (pkg_b, "url-b", "b.bin"),
            (pkg_c, "url-c", "c.bin"),
        ] {
            state.packages.insert(
                pkg_id,
                PackageState {
                    id: pkg_id,
                    key: crate::core::PackageKey::new(url.to_string()),
                    display_name: url.to_string(),
                    progress: PackageProgressState {
                        queued: 1,
                        ..PackageProgressState::default()
                    },
                    error: None,
                },
            );
            state.files.insert(
                file_id.to_string().into(),
                FileState {
                    id: file_id.to_string().into(),
                    package_id: pkg_id,
                    source_url: url.to_string(),
                    path: file_id.to_string(),
                    size: 1,
                    lifecycle: FileLifecycle::Queued,
                    progress: FileProgressState::default(),
                    accounting: FileAccounting::CurrentRun,
                },
            );
        }

        let effects = reduce(
            &mut state,
            CoreEvent::FileDeleted {
                file_id: "b.bin".to_string().into(),
            },
        );

        assert_eq!(
            state.urls.keys().cloned().collect::<Vec<_>>(),
            vec!["url-a".to_string(), "url-c".to_string()]
        );
        let saved = effects.iter().find_map(|effect| match effect {
            CoreEffect::PersistSession(snapshot) => Some(snapshot),
            _ => None,
        });
        assert_eq!(
            saved
                .expect("delete should persist session")
                .urls
                .iter()
                .map(|url| url.url.as_str())
                .collect::<Vec<_>>(),
            vec!["url-a", "url-c"]
        );
    }

    #[test]
    fn insert_file_state_places_files_into_package_group_order() {
        let pkg_a = package_id("pkg-a", "url-a");
        let pkg_b = package_id("pkg-b", "url-b");
        let pkg_c = package_id("pkg-c", "url-c");
        let mut state = DownloadState::new(crate::core::SessionMeta::new());
        for (pkg_id, label) in [(pkg_a, "url-a"), (pkg_b, "url-b"), (pkg_c, "url-c")] {
            state.packages.insert(
                pkg_id,
                PackageState {
                    id: pkg_id,
                    key: crate::core::PackageKey::new(label),
                    display_name: label.to_string(),
                    progress: PackageProgressState::default(),
                    error: None,
                },
            );
        }

        insert_file_state(
            &mut state,
            FileState {
                id: "a-1.bin".into(),
                package_id: pkg_a,
                source_url: "url-a".to_string(),
                path: "a-1.bin".to_string(),
                size: 10,
                lifecycle: FileLifecycle::Planned,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );
        insert_file_state(
            &mut state,
            FileState {
                id: "c-1.bin".into(),
                package_id: pkg_c,
                source_url: "url-c".to_string(),
                path: "c-1.bin".to_string(),
                size: 30,
                lifecycle: FileLifecycle::Planned,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );
        insert_file_state(
            &mut state,
            FileState {
                id: "b-1.bin".into(),
                package_id: pkg_b,
                source_url: "url-b".to_string(),
                path: "b-1.bin".to_string(),
                size: 20,
                lifecycle: FileLifecycle::Planned,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );
        insert_file_state(
            &mut state,
            FileState {
                id: "b-2.bin".into(),
                package_id: pkg_b,
                source_url: "url-b".to_string(),
                path: "b-2.bin".to_string(),
                size: 25,
                lifecycle: FileLifecycle::Planned,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );

        assert_eq!(
            state
                .files
                .keys()
                .map(|file_id| file_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a-1.bin", "b-1.bin", "b-2.bin", "c-1.bin"]
        );
    }

    #[test]
    fn package_move_round_trip_updates_url_order_to_match_package_order() {
        let pkg_a = package_id("pkg-a", "url-a");
        let pkg_b = package_id("pkg-b", "url-b");
        let mut state = DownloadState::new(crate::core::SessionMeta::new());
        for url in ["url-a".to_string(), "url-b".to_string()] {
            state.track_url(url);
        }
        insert_package(&mut state, pkg_a, "url-a", &[("a.bin", 10)]);
        insert_package(&mut state, pkg_b, "url-b", &[("b.bin", 20)]);

        reduce(
            &mut state,
            CoreEvent::PackageMoveRequested {
                package_id: pkg_b,
                delta: -1,
            },
        );

        assert_eq!(
            state
                .packages
                .values()
                .map(|package| package.display_name.as_str())
                .collect::<Vec<_>>(),
            vec!["url-b", "url-a"]
        );
        let snapshot = snapshot_from_state(&state);
        assert_eq!(
            snapshot
                .urls
                .iter()
                .map(|entry| entry.url.as_str())
                .collect::<Vec<_>>(),
            vec!["url-b", "url-a"]
        );
        let restart = crate::core::build_restart_snapshot(&snapshot).unwrap();
        assert_eq!(
            restart.state.urls.keys().cloned().collect::<Vec<_>>(),
            vec!["url-b".to_string(), "url-a".to_string()]
        );
        assert_eq!(
            restart
                .state
                .packages
                .values()
                .map(|package| package.display_name.as_str())
                .collect::<Vec<_>>(),
            vec!["url-b", "url-a"]
        );
        assert_eq!(
            restart.state.package_file_ids(&pkg_b),
            vec!["b.bin".to_string()]
        );
        assert_eq!(
            restart.state.package_file_ids(&pkg_a),
            vec!["a.bin".to_string()]
        );
    }

    #[test]
    fn file_move_round_trip_preserves_package_file_order() {
        let pkg_id = package_id("pkg", "url");
        let mut state = DownloadState::new(crate::core::SessionMeta::new());
        state.track_url("url".to_string());
        insert_package(
            &mut state,
            pkg_id,
            "url",
            &[("a.bin", 10), ("b.bin", 20), ("c.bin", 30)],
        );

        reduce(
            &mut state,
            CoreEvent::FileMoveRequested {
                file_id: "c.bin".to_string().into(),
                delta: -2,
            },
        );

        assert_eq!(
            state.package_file_ids(&pkg_id),
            vec![
                "c.bin".to_string(),
                "a.bin".to_string(),
                "b.bin".to_string()
            ]
        );
        let snapshot = snapshot_from_state(&state);
        assert_eq!(
            snapshot.packages[0]
                .files
                .iter()
                .map(|file| file.id.as_str())
                .collect::<Vec<_>>(),
            vec!["c.bin", "a.bin", "b.bin"]
        );
        let restart = crate::core::build_restart_snapshot(&snapshot).unwrap();
        assert_eq!(
            restart.state.package_file_ids(&pkg_id),
            vec![
                "c.bin".to_string(),
                "a.bin".to_string(),
                "b.bin".to_string()
            ]
        );
    }

    #[test]
    fn deleting_reordered_package_preserves_remaining_url_order() {
        let pkg_a = package_id("pkg-a", "url-a");
        let pkg_b = package_id("pkg-b", "url-b");
        let pkg_c = package_id("pkg-c", "url-c");
        let mut state = DownloadState::new(crate::core::SessionMeta::new());
        for url in [
            "url-a".to_string(),
            "url-b".to_string(),
            "url-c".to_string(),
        ] {
            state.track_url(url);
        }
        insert_package(
            &mut state,
            pkg_a,
            "url-a",
            &[("a-1.bin", 10), ("a-2.bin", 11)],
        );
        insert_package(&mut state, pkg_b, "url-b", &[("b.bin", 20)]);
        insert_package(&mut state, pkg_c, "url-c", &[("c.bin", 30)]);

        reduce(
            &mut state,
            CoreEvent::PackageMoveRequested {
                package_id: pkg_c,
                delta: -2,
            },
        );

        let effects = reduce(&mut state, CoreEvent::PackageDeleted { package_id: pkg_a });

        assert_eq!(
            state
                .packages
                .values()
                .map(|package| package.display_name.as_str())
                .collect::<Vec<_>>(),
            vec!["url-c", "url-b"]
        );
        assert_eq!(
            state
                .files
                .keys()
                .map(|file_id| file_id.as_str())
                .collect::<Vec<_>>(),
            vec!["c.bin", "b.bin"]
        );
        assert_eq!(
            state.urls.keys().cloned().collect::<Vec<_>>(),
            vec!["url-c".to_string(), "url-b".to_string()]
        );
        let saved = effects.iter().find_map(|effect| match effect {
            CoreEffect::PersistSession(snapshot) => Some(snapshot),
            _ => None,
        });
        assert_eq!(
            saved
                .expect("delete should persist session")
                .urls
                .iter()
                .map(|url| url.url.as_str())
                .collect::<Vec<_>>(),
            vec!["url-c", "url-b"]
        );
    }

    #[test]
    fn deleting_middle_package_preserves_remaining_file_order_and_totals() {
        let pkg_a = package_id("pkg-a", "url-a");
        let pkg_b = package_id("pkg-b", "url-b");
        let pkg_c = package_id("pkg-c", "url-c");
        let mut state = DownloadState::new(crate::core::SessionMeta::new());
        for url in [
            "url-a".to_string(),
            "url-b".to_string(),
            "url-c".to_string(),
        ] {
            state.track_url(url);
        }
        insert_package(
            &mut state,
            pkg_a,
            "url-a",
            &[("a-1.bin", 10), ("a-2.bin", 11)],
        );
        insert_package(
            &mut state,
            pkg_b,
            "url-b",
            &[("b-1.bin", 20), ("b-2.bin", 21)],
        );
        insert_package(&mut state, pkg_c, "url-c", &[("c-1.bin", 30)]);
        rebuild_derived_state(&mut state);
        reduce(
            &mut state,
            CoreEvent::FileCompleted {
                file_id: "a-1.bin".to_string().into(),
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileCompleted {
                file_id: "b-1.bin".to_string().into(),
            },
        );

        reduce(&mut state, CoreEvent::PackageDeleted { package_id: pkg_b });

        assert_eq!(
            state
                .files
                .keys()
                .map(|file_id| file_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a-1.bin", "a-2.bin", "c-1.bin"]
        );
        assert_eq!(
            state.urls.keys().cloned().collect::<Vec<_>>(),
            vec!["url-a".to_string(), "url-c".to_string()]
        );
        assert_eq!(state.totals.run_total_bytes, 51);
        assert_eq!(state.totals.run_completed_bytes, 10);
        assert_eq!(state.totals.run_file_total, 3);
        assert_eq!(state.totals.run_file_completed, 1);
    }

    #[test]
    fn starting_file_resets_stale_progress_from_previous_attempt() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileProgress {
                file_id: "file.bin".to_string().into(),
                total_bytes_delta: 100,
                network_bytes_delta: 100,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileCompleted {
                file_id: "file.bin".to_string().into(),
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileResetRequested {
                file_id: "file.bin".to_string().into(),
            },
        );

        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(file.lifecycle, FileLifecycle::Downloading);
        assert_eq!(file.progress, FileProgressState::default());
        assert_eq!(state.totals.run_completed_bytes, 0);
    }

    #[test]
    fn starting_file_resets_stale_resume_reuse_progress() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileReuseDetected {
                file_id: "file.bin".to_string().into(),
                reused_bytes: 80,
                reused_chunks: 2,
            },
        );

        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(file.progress.verified_existing_bytes, 0);
        assert_eq!(file.progress.visible_completed_bytes, 0);
        assert_eq!(file.progress.downloaded_network_bytes, 0);
        assert_eq!(state.totals.run_completed_bytes, 0);
        assert_eq!(state.totals.displayed_network_bytes, 0);
    }

    #[test]
    fn verification_started_resets_visible_progress_without_persisting() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileReuseDetected {
                file_id: "file.bin".to_string().into(),
                reused_bytes: 60,
                reused_chunks: 1,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileProgress {
                file_id: "file.bin".to_string().into(),
                total_bytes_delta: 20,
                network_bytes_delta: 20,
            },
        );

        let effects = reduce(
            &mut state,
            CoreEvent::FileVerificationStarted {
                file_id: "file.bin".to_string().into(),
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(
            file.lifecycle,
            FileLifecycle::Verifying {
                origin_complete: false,
                restore_downloaded_network_bytes: 0,
            }
        );
        assert_eq!(file.progress.visible_completed_bytes, 0);
        assert_eq!(file.progress.verified_existing_bytes, 0);
        assert_eq!(file.progress.downloaded_network_bytes, 0);
        assert_eq!(state.totals.run_completed_bytes, 0);
        assert_eq!(state.totals.displayed_network_bytes, 0);
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, CoreEffect::PersistSession(_)))
        );
    }

    #[test]
    fn verification_progress_advances_visible_bytes_without_network_or_lifecycle_change() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileVerificationStarted {
                file_id: "file.bin".to_string().into(),
            },
        );

        let effects = reduce(
            &mut state,
            CoreEvent::FileVerificationProgress {
                file_id: "file.bin".to_string().into(),
                bytes_delta: 45,
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(
            file.lifecycle,
            FileLifecycle::Verifying {
                origin_complete: false,
                restore_downloaded_network_bytes: 0,
            }
        );
        assert_eq!(file.progress.visible_completed_bytes, 45);
        assert_eq!(file.progress.verified_existing_bytes, 0);
        assert_eq!(file.progress.downloaded_network_bytes, 0);
        assert_eq!(state.totals.run_completed_bytes, 45);
        assert_eq!(state.totals.displayed_network_bytes, 0);
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, CoreEffect::PersistSession(_)))
        );
    }

    #[test]
    fn verification_completed_restores_complete_state_without_persisting() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileCompleted {
                file_id: "file.bin".to_string().into(),
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileVerificationStarted {
                file_id: "file.bin".to_string().into(),
            },
        );

        let effects = reduce(
            &mut state,
            CoreEvent::FileVerificationCompleted {
                file_id: "file.bin".to_string().into(),
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(file.lifecycle, FileLifecycle::Complete);
        assert_eq!(file.progress.visible_completed_bytes, file.size);
        assert_eq!(state.totals.run_completed_bytes, file.size);
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, CoreEffect::PersistSession(_)))
        );
    }

    #[test]
    fn normal_file_completed_still_persists_session() {
        let mut state = sample_state();

        let effects = reduce(
            &mut state,
            CoreEvent::FileCompleted {
                file_id: "file.bin".to_string().into(),
            },
        );

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, CoreEffect::PersistSession(_)))
        );
    }

    #[test]
    fn reuse_then_fresh_progress_does_not_double_count_reused_bytes() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileReuseDetected {
                file_id: "file.bin".to_string().into(),
                reused_bytes: 40,
                reused_chunks: 1,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileProgress {
                file_id: "file.bin".to_string().into(),
                total_bytes_delta: 25,
                network_bytes_delta: 25,
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(file.progress.visible_completed_bytes, 65);
        assert_eq!(file.progress.verified_existing_bytes, 40);
        assert_eq!(file.progress.downloaded_network_bytes, 25);
        assert_eq!(state.totals.run_completed_bytes, 65);
        assert_eq!(state.totals.displayed_network_bytes, 25);
    }

    #[test]
    fn fast_trusted_progress_then_reuse_does_not_double_count_completed_bytes() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileProgress {
                file_id: "file.bin".to_string().into(),
                total_bytes_delta: 40,
                network_bytes_delta: 0,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileReuseDetected {
                file_id: "file.bin".to_string().into(),
                reused_bytes: 40,
                reused_chunks: 1,
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(file.progress.visible_completed_bytes, 40);
        assert_eq!(file.progress.verified_existing_bytes, 40);
        assert_eq!(file.progress.downloaded_network_bytes, 0);
        assert_eq!(state.totals.run_completed_bytes, 40);
        assert_eq!(state.totals.displayed_network_bytes, 0);
    }

    #[test]
    fn cancel_then_file_started_clears_stale_network_progress() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileProgress {
                file_id: "file.bin".to_string().into(),
                total_bytes_delta: 20,
                network_bytes_delta: 20,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileCancelled {
                file_id: "file.bin".to_string().into(),
            },
        );

        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(file.lifecycle, FileLifecycle::Downloading);
        assert_eq!(file.progress.downloaded_network_bytes, 0);
        assert_eq!(file.progress.visible_completed_bytes, 0);
        assert_eq!(state.totals.run_completed_bytes, 0);
        assert_eq!(state.totals.displayed_network_bytes, 0);
    }

    #[test]
    fn cancel_then_file_started_clears_stale_verified_resume_bytes() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileReuseDetected {
                file_id: "file.bin".to_string().into(),
                reused_bytes: 40,
                reused_chunks: 1,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileCancelled {
                file_id: "file.bin".to_string().into(),
            },
        );

        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(file.lifecycle, FileLifecycle::Downloading);
        assert_eq!(file.progress.verified_existing_bytes, 0);
        assert_eq!(file.progress.visible_completed_bytes, 0);
        assert_eq!(state.totals.run_completed_bytes, 0);
    }

    #[test]
    fn resume_reverify_clears_network_bytes_in_totals() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileProgress {
                file_id: "file.bin".to_string().into(),
                total_bytes_delta: 30,
                network_bytes_delta: 30,
            },
        );

        reduce(
            &mut state,
            CoreEvent::FileResumeReverified {
                file_id: "file.bin".to_string().into(),
                verified_bytes: 40,
                verified_chunks: 1,
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(file.progress.verified_existing_bytes, 40);
        assert_eq!(file.progress.downloaded_network_bytes, 0);
        assert_eq!(file.progress.visible_completed_bytes, 40);
        assert_eq!(state.totals.run_completed_bytes, 40);
        assert_eq!(state.totals.displayed_network_bytes, 0);
    }

    #[test]
    fn file_resume_started_preserves_visible_partial_bytes_from_restart() {
        let mut state = sample_state();
        let file = state.files.get_mut("file.bin").unwrap();
        file.lifecycle = FileLifecycle::Queued;
        file.progress = FileProgressState {
            visible_completed_bytes: 45,
            ..FileProgressState::default()
        };
        rebuild_derived_state(&mut state);

        reduce(
            &mut state,
            CoreEvent::FileResumeStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(file.lifecycle, FileLifecycle::Downloading);
        assert_eq!(file.progress.visible_completed_bytes, 45);
        assert_eq!(file.progress.verified_existing_bytes, 0);
        assert_eq!(file.progress.downloaded_network_bytes, 0);
        assert_eq!(state.totals.run_completed_bytes, 45);
        assert_eq!(state.totals.displayed_network_bytes, 0);
    }

    #[test]
    fn cancel_resume_verification_restores_reused_progress() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileReuseDetected {
                file_id: "file.bin".to_string().into(),
                reused_bytes: 40,
                reused_chunks: 1,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileCancelled {
                file_id: "file.bin".to_string().into(),
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileVerificationStarted {
                file_id: "file.bin".to_string().into(),
            },
        );

        reduce(
            &mut state,
            CoreEvent::FileCancelled {
                file_id: "file.bin".to_string().into(),
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(file.lifecycle, FileLifecycle::Queued);
        assert_eq!(file.progress.verified_existing_bytes, 40);
        assert_eq!(file.progress.visible_completed_bytes, 40);
        assert_eq!(state.totals.run_completed_bytes, 40);
    }

    #[test]
    fn cancel_completed_file_verification_restores_complete_state() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileCompleted {
                file_id: "file.bin".to_string().into(),
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileVerificationStarted {
                file_id: "file.bin".to_string().into(),
            },
        );

        reduce(
            &mut state,
            CoreEvent::FileCancelled {
                file_id: "file.bin".to_string().into(),
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(file.lifecycle, FileLifecycle::Complete);
        assert_eq!(file.progress.visible_completed_bytes, 100);
        assert_eq!(state.totals.run_completed_bytes, 100);
        assert_eq!(state.totals.run_file_completed, 1);
    }

    #[test]
    fn deleting_incomplete_file_emits_resume_cleanup_effect() {
        let mut state = sample_state();
        let effects = reduce(
            &mut state,
            CoreEvent::FileDeleted {
                file_id: "file.bin".to_string().into(),
            },
        );
        assert!(effects.iter().any(|effect| matches!(
            effect,
            CoreEffect::DeleteResumeArtifacts { path } if path == "file.bin"
        )));
    }

    #[test]
    fn deleting_incomplete_file_emits_resume_cleanup_without_output_cleanup() {
        let mut state = sample_state();

        let effects = reduce(
            &mut state,
            CoreEvent::FileDeleted {
                file_id: "file.bin".to_string().into(),
            },
        );

        assert!(effects.iter().any(|effect| matches!(
            effect,
            CoreEffect::DeleteResumeArtifacts { path } if path == "file.bin"
        )));
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, CoreEffect::DeleteOutputArtifacts { .. }))
        );
    }

    #[test]
    fn deleting_completed_file_keeps_artifacts() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileCompleted {
                file_id: "file.bin".to_string().into(),
            },
        );

        let effects = reduce(
            &mut state,
            CoreEvent::FileDeleted {
                file_id: "file.bin".to_string().into(),
            },
        );

        assert!(!effects.iter().any(|effect| matches!(
            effect,
            CoreEffect::DeleteOutputArtifacts { .. } | CoreEffect::DeleteResumeArtifacts { .. }
        )));
    }

    #[test]
    fn stale_download_events_cannot_demote_completed_file() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileCompleted {
                file_id: "file.bin".to_string().into(),
            },
        );

        reduce(
            &mut state,
            CoreEvent::FileQueued {
                file_id: "file.bin".to_string().into(),
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileResumeStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );

        let file = &state.files["file.bin"];
        assert_eq!(file.lifecycle, FileLifecycle::Complete);
        assert_eq!(file.progress.visible_completed_bytes, 100);
    }

    #[test]
    fn package_status_derives_from_mixed_files() {
        let mut state = DownloadState::default();
        reduce(
            &mut state,
            CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id("pkg", "pkg"),
                    source_url: "pkg".to_string(),
                    key: crate::core::PackageKey::new("pkg".to_string().clone()),
                    display_name: "pkg".to_string(),
                    files: vec![
                        ResolvedFile {
                            file_id: "done.bin".to_string().into(),
                            path: "done.bin".to_string(),
                            size: 10,
                        },
                        ResolvedFile {
                            file_id: "todo.bin".to_string().into(),
                            path: "todo.bin".to_string(),
                            size: 10,
                        },
                    ],
                    collision: None,
                },
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileCompleted {
                file_id: "done.bin".to_string().into(),
            },
        );
        reduce(
            &mut state,
            CoreEvent::FileQueued {
                file_id: "todo.bin".to_string().into(),
            },
        );
        assert_eq!(
            state.packages[&package_id("pkg", "pkg")].status(),
            PackageStatus::Partial
        );
    }

    #[test]
    fn reset_is_the_only_way_back_to_active_from_terminal() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileCompleted {
                file_id: "file.bin".to_string().into(),
            },
        );
        let effects = reduce(
            &mut state,
            CoreEvent::FileResetRequested {
                file_id: "file.bin".to_string().into(),
            },
        );
        assert_eq!(state.files["file.bin"].lifecycle, FileLifecycle::Queued);
        assert!(effects.iter().any(|effect| matches!(
            effect,
            CoreEffect::EnqueueFileDownload { file_id } if file_id == "file.bin"
        )));
    }

    #[test]
    fn retry_failed_file_discards_resume_artifacts_before_requeue() {
        let mut state = sample_state();
        reduce(
            &mut state,
            CoreEvent::FileFailed {
                file_id: "file.bin".to_string().into(),
                message: "corrupt".to_string(),
            },
        );

        let effects = reduce(
            &mut state,
            CoreEvent::FileRetryRequested {
                file_id: "file.bin".to_string().into(),
            },
        );

        assert_eq!(state.files["file.bin"].lifecycle, FileLifecycle::Queued);
        assert!(effects.iter().any(|effect| matches!(
            effect,
            CoreEffect::DeleteResumeArtifacts { path } if path == "file.bin"
        )));
        assert!(effects.iter().any(|effect| matches!(
            effect,
            CoreEffect::EnqueueFileDownload { file_id } if file_id == "file.bin"
        )));
    }

    #[test]
    fn progress_events_do_not_emit_session_persist_effect() {
        let mut state = sample_state();
        let effects = reduce(
            &mut state,
            CoreEvent::FileProgress {
                file_id: "file.bin".to_string().into(),
                total_bytes_delta: 10,
                network_bytes_delta: 10,
            },
        );

        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, CoreEffect::PersistSession(..)))
        );
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, CoreEffect::PublishViewSnapshot))
        );
    }

    #[test]
    fn file_started_events_do_not_emit_session_persist_effect() {
        let mut state = sample_state();
        let effects = reduce(
            &mut state,
            CoreEvent::FileStarted {
                file_id: "file.bin".to_string().into(),
                size: 100,
            },
        );

        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, CoreEffect::PersistSession(..)))
        );
    }

    #[test]
    fn file_queued_events_do_not_emit_session_persist_effect() {
        let mut state = sample_state();
        let effects = reduce(
            &mut state,
            CoreEvent::FileQueued {
                file_id: "file.bin".to_string().into(),
            },
        );

        assert_eq!(state.files["file.bin"].lifecycle, FileLifecycle::Queued);
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, CoreEffect::PersistSession(..)))
        );
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, CoreEffect::PublishViewSnapshot))
        );
    }

    #[test]
    fn resume_reuse_events_do_not_emit_session_persist_effect() {
        let mut state = sample_state();
        let effects = reduce(
            &mut state,
            CoreEvent::FileReuseDetected {
                file_id: "file.bin".to_string().into(),
                reused_bytes: 10,
                reused_chunks: 1,
            },
        );

        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, CoreEffect::PersistSession(..)))
        );
    }

    #[test]
    fn terminal_failed_file_ignores_late_queue_start_and_cancel_events() {
        let mut state = sample_state();
        let file_id = FileId::from("file.bin");
        let _ = reduce(
            &mut state,
            CoreEvent::FileFailed {
                file_id: file_id.clone(),
                message: "boom".to_string(),
            },
        );
        assert!(matches!(
            state.files[&file_id].lifecycle,
            FileLifecycle::Failed { .. }
        ));

        for event in [
            CoreEvent::FileQueued {
                file_id: file_id.clone(),
            },
            CoreEvent::FileStarted {
                file_id: file_id.clone(),
                size: 200,
            },
            CoreEvent::FileResumeStarted {
                file_id: file_id.clone(),
                size: 200,
            },
            CoreEvent::FileCancelled {
                file_id: file_id.clone(),
            },
        ] {
            let _ = reduce(&mut state, event);
            assert!(matches!(
                state.files[&file_id].lifecycle,
                FileLifecycle::Failed { ref message } if message == "boom"
            ));
        }
    }

    #[test]
    fn empty_package_resolution_removes_existing_files_totals_and_selection() {
        let mut state = sample_state();
        let file_id = FileId::from("file.bin");
        let package_id = state.files[&file_id].package_id;
        let source_url = state.files[&file_id].source_url.clone();
        state.selection = Some(file_id.clone());

        let _ = reduce(
            &mut state,
            CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id,
                    source_url: source_url.clone(),
                    key: crate::core::PackageKey::new(source_url.clone()),
                    display_name: "Empty".to_string(),
                    files: Vec::new(),
                    collision: None,
                },
            },
        );

        assert!(state.files.is_empty());
        assert!(state.selection.is_none());
        assert!(!state.urls.contains_key(&source_url));
        assert_eq!(state.totals.run_total_bytes, 0);
    }

    #[test]
    fn delete_file_and_delete_package_clear_dangling_selection() {
        let mut state = sample_state();
        let file_id = FileId::from("file.bin");
        state.selection = Some(file_id.clone());
        let _ = reduce(&mut state, CoreEvent::FileDeleted { file_id });
        assert!(state.selection.is_none());

        let mut state = sample_state();
        let file_id = FileId::from("file.bin");
        let package_id = state.files[&file_id].package_id;
        state.selection = Some(file_id);
        let _ = reduce(&mut state, CoreEvent::PackageDeleted { package_id });
        assert!(state.selection.is_none());
    }

    #[test]
    fn verification_and_reuse_events_are_ignored_on_invalid_lifecycle_states() {
        let mut state = sample_state();
        let file_id = FileId::from("file.bin");

        // Verification progress without Verifying lifecycle must be ignored.
        let _ = reduce(
            &mut state,
            CoreEvent::FileVerificationProgress {
                file_id: file_id.clone(),
                bytes_delta: 25,
            },
        );
        assert_eq!(state.files[&file_id].progress.visible_completed_bytes, 0);

        // Terminal Complete ignores Reuse and ResumeReverified updates.
        let _ = reduce(
            &mut state,
            CoreEvent::FileCompleted {
                file_id: file_id.clone(),
            },
        );
        let _ = reduce(
            &mut state,
            CoreEvent::FileReuseDetected {
                file_id: file_id.clone(),
                reused_bytes: 10,
                reused_chunks: 1,
            },
        );
        let _ = reduce(
            &mut state,
            CoreEvent::FileResumeReverified {
                file_id: file_id.clone(),
                verified_bytes: 10,
                verified_chunks: 1,
            },
        );
        assert_eq!(state.files[&file_id].progress.verified_existing_bytes, 0);
        assert_eq!(state.files[&file_id].progress.visible_completed_bytes, 100);
    }
}
