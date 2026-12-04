use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;

use tokio_util::sync::CancellationToken;

use super::super::event::{DownloadAttemptId, VerificationOperationId, VerificationTarget};
use super::App;
use crate::core::FileId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) enum VerificationOwner {
    Explicit(VerificationOperationId),
    TransferAttempt(DownloadAttemptId),
}

impl VerificationOwner {
    pub(in crate::tui) const fn blocks_shutdown(self) -> bool {
        match self {
            Self::Explicit(_) => false,
            Self::TransferAttempt(_) => true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::tui) enum VerificationState {
    #[default]
    Idle,
    Inflight {
        target: VerificationTarget,
        owner: VerificationOwner,
    },
}

impl VerificationState {
    pub(in crate::tui) const fn target(self) -> Option<VerificationTarget> {
        match self {
            Self::Idle => None,
            Self::Inflight { target, .. } => Some(target),
        }
    }

    pub(in crate::tui) const fn owner(self) -> Option<VerificationOwner> {
        match self {
            Self::Idle => None,
            Self::Inflight { owner, .. } => Some(owner),
        }
    }

    pub(in crate::tui) const fn is_inflight(self) -> bool {
        match self {
            Self::Idle => false,
            Self::Inflight { .. } => true,
        }
    }

    pub(in crate::tui) const fn blocks_shutdown(self) -> bool {
        match self {
            Self::Idle => false,
            Self::Inflight { owner, .. } => owner.blocks_shutdown(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::tui) enum PendingStartMode {
    #[default]
    None,
    StartupResume,
    Reverify,
}

#[derive(Debug, Clone, Default)]
pub(in crate::tui) struct FileRuntimeState {
    pub(in crate::tui) attempt_id: DownloadAttemptId,
    pub(in crate::tui) cancellation_token: Option<CancellationToken>,
    pub(in crate::tui) shutdown_pending: bool,
    pub(in crate::tui) reset_pending: bool,
    pub(in crate::tui) pending_start: PendingStartMode,
    pub(in crate::tui) verification: VerificationState,
}

impl FileRuntimeState {
    pub(in crate::tui) const fn is_verifying(&self) -> bool {
        self.verification.is_inflight() || matches_pending_reverify(self.pending_start)
    }
}

const fn matches_pending_reverify(mode: PendingStartMode) -> bool {
    match mode {
        PendingStartMode::Reverify => true,
        PendingStartMode::None | PendingStartMode::StartupResume => false,
    }
}

impl App {
    pub(crate) const fn allocate_verification_operation_id(&mut self) -> VerificationOperationId {
        let id = VerificationOperationId::new(self.next_verification_operation_id);
        self.next_verification_operation_id = self.next_verification_operation_id.saturating_add(1);
        id
    }

    pub(crate) fn track_verification_run(
        &mut self,
        id: &FileId,
        target: VerificationTarget,
        owner: VerificationOwner,
    ) {
        let state = self.file_runtime.entry(id.clone()).or_default();
        state.verification = VerificationState::Inflight { target, owner };
    }

    #[cfg(test)]
    pub(crate) fn mark_verification_inflight(
        &mut self,
        id: FileId,
        target: VerificationTarget,
        owner: VerificationOwner,
    ) {
        self.file_runtime.entry(id).or_default().verification =
            VerificationState::Inflight { target, owner };
    }

    pub(crate) fn clear_verification_run<Q>(&mut self, id: &Q)
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if let Some(state) = self.file_runtime.get_mut(id) {
            state.verification = VerificationState::Idle;
        }
    }

    pub(crate) fn verification_run<Q>(&self, id: &Q) -> Option<&FileRuntimeState>
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime.get(id)
    }

    pub(crate) fn attempt_id<Q>(&self, id: &Q) -> DownloadAttemptId
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .map_or(DownloadAttemptId::new(0), |state| state.attempt_id)
    }

    pub(crate) fn set_attempt_id(&mut self, id: FileId, attempt_id: DownloadAttemptId) {
        self.file_runtime.entry(id).or_default().attempt_id = attempt_id;
    }

    pub(crate) fn set_cancellation_token(
        &mut self,
        id: impl Borrow<FileId>,
        token: CancellationToken,
    ) {
        self.file_runtime
            .entry(id.borrow().clone())
            .or_default()
            .cancellation_token = Some(token);
    }

    pub(crate) fn take_cancellation_token<Q>(&mut self, id: &Q) -> Option<CancellationToken>
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get_mut(id)
            .and_then(|state| state.cancellation_token.take())
    }

    pub(crate) fn cancellation_tokens_snapshot(&self) -> Vec<(FileId, CancellationToken)> {
        self.file_runtime
            .iter()
            .filter_map(|(id, state)| {
                state
                    .cancellation_token
                    .as_ref()
                    .map(|token| (id.clone(), token.clone()))
            })
            .collect()
    }

    pub(crate) fn clear_cancellation_tokens(&mut self) {
        for state in self.file_runtime.values_mut() {
            state.cancellation_token = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn has_cancellation_tokens(&self) -> bool {
        self.file_runtime
            .values()
            .any(|state| state.cancellation_token.is_some())
    }

    pub(crate) fn is_verifying<Q>(&self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .is_some_and(FileRuntimeState::is_verifying)
    }

    #[cfg(test)]
    pub(crate) fn has_verifying_files(&self) -> bool {
        self.file_runtime
            .values()
            .any(FileRuntimeState::is_verifying)
    }

    #[cfg(test)]
    pub(crate) fn has_cancellation_token<Q>(&self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .is_some_and(|state| state.cancellation_token.is_some())
    }

    pub(crate) fn set_reset_pending(&mut self, id: impl Borrow<FileId>, pending: bool) {
        if pending {
            self.file_runtime
                .entry(id.borrow().clone())
                .or_default()
                .reset_pending = true;
        } else if let Some(state) = self.file_runtime.get_mut(id.borrow()) {
            state.reset_pending = false;
        }
    }

    pub(crate) fn is_reset_pending<Q>(&self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .is_some_and(|state| state.reset_pending)
    }

    pub(crate) fn set_startup_resume_pending(&mut self, id: FileId, pending: bool) {
        if pending {
            self.file_runtime.entry(id).or_default().pending_start =
                PendingStartMode::StartupResume;
        } else if let Some(state) = self.file_runtime.get_mut(&id)
            && state.pending_start == PendingStartMode::StartupResume
        {
            state.pending_start = PendingStartMode::None;
        }
    }

    pub(crate) fn replace_startup_resume_pending(&mut self, file_ids: &[FileId]) {
        for state in self.file_runtime.values_mut() {
            if state.pending_start == PendingStartMode::StartupResume {
                state.pending_start = PendingStartMode::None;
            }
        }
        for id in file_ids {
            self.set_startup_resume_pending(id.clone(), true);
        }
    }

    pub(crate) fn take_startup_resume_pending<Q>(&mut self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let Some(state) = self.file_runtime.get_mut(id) else {
            return false;
        };
        if state.pending_start == PendingStartMode::StartupResume {
            state.pending_start = PendingStartMode::None;
            true
        } else {
            false
        }
    }

    pub(crate) fn set_reverify_pending(&mut self, id: impl Borrow<FileId>, pending: bool) {
        if pending {
            self.file_runtime
                .entry(id.borrow().clone())
                .or_default()
                .pending_start = PendingStartMode::Reverify;
        } else if let Some(state) = self.file_runtime.get_mut(id.borrow())
            && state.pending_start == PendingStartMode::Reverify
        {
            state.pending_start = PendingStartMode::None;
        }
    }

    #[cfg(test)]
    pub(crate) fn is_reverify_pending<Q>(&self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .is_some_and(|state| matches_pending_reverify(state.pending_start))
    }

    pub(crate) fn take_reverify_pending<Q>(&mut self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let Some(state) = self.file_runtime.get_mut(id) else {
            return false;
        };
        if state.pending_start == PendingStartMode::Reverify {
            state.pending_start = PendingStartMode::None;
            true
        } else {
            false
        }
    }

    pub(crate) fn clear_pending_start<Q>(&mut self, id: &Q)
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if let Some(state) = self.file_runtime.get_mut(id) {
            state.pending_start = PendingStartMode::None;
        }
    }

    pub(crate) fn set_shutdown_pending(&mut self, id: impl Borrow<FileId>, pending: bool) {
        if pending {
            self.file_runtime
                .entry(id.borrow().clone())
                .or_default()
                .shutdown_pending = true;
        } else if let Some(state) = self.file_runtime.get_mut(id.borrow()) {
            state.shutdown_pending = false;
        }
    }

    pub(crate) fn is_shutdown_pending<Q>(&self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .is_some_and(|state| state.shutdown_pending)
    }

    pub(crate) fn clear_shutdown_pending(&mut self) {
        for state in self.file_runtime.values_mut() {
            state.shutdown_pending = false;
        }
    }

    pub(crate) fn shutdown_pending_count(&self) -> usize {
        self.file_runtime
            .values()
            .filter(|state| state.shutdown_pending)
            .count()
    }

    pub(crate) fn attempt_ids_snapshot(&self) -> HashMap<FileId, DownloadAttemptId> {
        self.file_runtime
            .iter()
            .filter(|(_, state)| state.attempt_id.raw() > 0)
            .map(|(id, state)| (id.clone(), state.attempt_id))
            .collect()
    }

    pub(crate) fn verification_is_inflight<Q>(&self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .is_some_and(|state| state.verification.is_inflight())
    }

    #[cfg(test)]
    pub(crate) fn has_inflight_verifications(&self) -> bool {
        self.file_runtime
            .values()
            .any(|state| state.verification.is_inflight())
    }
}
