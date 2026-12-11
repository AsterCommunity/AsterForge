//! Durable resumable-upload record and its validated state transitions.

use super::{ContentUploadIntent, ContentUploadSession};
use crate::{CloudFilesCoreError, MutationRemoteOutcome, Result};

/// Durable upload state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentUploadState {
    /// Intent, dirty generation, and upload lease are durable.
    IntentPersisted,
    /// A backend session and resumable accepted offset are durable.
    Uploading,
    /// Every byte was accepted and remote commit has started.
    RemoteCommitting,
    /// Transport completion did not prove whether remote commit happened.
    RemoteOutcomeUnknown,
    /// A committed, already-committed, or precondition-failed outcome is durable.
    RemoteOutcomeKnown,
    /// Local metadata acknowledged the outcome without clearing a newer dirty generation.
    MetadataReconciled,
    /// The operation is terminal and its upload lease was released.
    Completed,
}

/// Result of an idempotent upload-record transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentUploadRecordTransition {
    /// Durable state changed.
    Applied,
    /// Equivalent or later durable state already contains the transition.
    AlreadyApplied,
    /// A newer durable offset or local generation superseded the transition.
    Fenced,
}

/// Recoverable resumable upload journal record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentUploadRecord {
    intent: ContentUploadIntent,
    pub(super) state: ContentUploadState,
    session: Option<ContentUploadSession>,
    remote_outcome: Option<MutationRemoteOutcome>,
}

impl ContentUploadRecord {
    /// Creates the first recoverable upload state.
    #[must_use]
    pub const fn persist(intent: ContentUploadIntent) -> Self {
        Self {
            intent,
            state: ContentUploadState::IntentPersisted,
            session: None,
            remote_outcome: None,
        }
    }

    /// Returns the immutable upload intent.
    #[must_use]
    pub const fn intent(&self) -> &ContentUploadIntent {
        &self.intent
    }

    /// Returns the durable upload state.
    #[must_use]
    pub const fn state(&self) -> ContentUploadState {
        self.state
    }

    /// Returns the durable backend session checkpoint.
    #[must_use]
    pub const fn session(&self) -> Option<&ContentUploadSession> {
        self.session.as_ref()
    }

    /// Returns the durable remote outcome.
    #[must_use]
    pub const fn remote_outcome(&self) -> Option<&MutationRemoteOutcome> {
        self.remote_outcome.as_ref()
    }

    /// Records or advances the backend session's accepted offset.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn record_session(
        &mut self,
        session: ContentUploadSession,
    ) -> Result<ContentUploadRecordTransition> {
        session.validate_for(&self.intent)?;
        if !matches!(
            self.state,
            ContentUploadState::IntentPersisted | ContentUploadState::Uploading
        ) {
            if self.session.as_ref() == Some(&session) {
                return Ok(ContentUploadRecordTransition::AlreadyApplied);
            }
            return Err(CloudFilesCoreError::invalid_content_upload(
                "upload session checkpoint must precede remote commit",
            ));
        }
        let Some(current) = self.session.as_ref() else {
            self.state = ContentUploadState::Uploading;
            self.session = Some(session);
            return Ok(ContentUploadRecordTransition::Applied);
        };
        if current.id() != session.id() {
            return Err(CloudFilesCoreError::invalid_content_upload(
                "one upload operation cannot switch backend session identity",
            ));
        }
        if session.accepted_offset() < current.accepted_offset() {
            return Ok(ContentUploadRecordTransition::Fenced);
        }
        if session.accepted_offset() == current.accepted_offset() {
            return Ok(ContentUploadRecordTransition::AlreadyApplied);
        }
        self.session = Some(session);
        Ok(ContentUploadRecordTransition::Applied)
    }

    /// Marks remote commit started after all immutable bytes were accepted.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn begin_remote_commit(&mut self) -> Result<ContentUploadRecordTransition> {
        match self.state {
            ContentUploadState::Uploading => {
                let complete = self.session.as_ref().is_some_and(|session| {
                    session.accepted_offset() == self.intent.snapshot().size()
                });
                if !complete {
                    return Err(CloudFilesCoreError::invalid_content_upload(
                        "remote commit requires every immutable byte to be accepted",
                    ));
                }
                self.state = ContentUploadState::RemoteCommitting;
                Ok(ContentUploadRecordTransition::Applied)
            }
            ContentUploadState::RemoteCommitting
            | ContentUploadState::RemoteOutcomeUnknown
            | ContentUploadState::RemoteOutcomeKnown
            | ContentUploadState::MetadataReconciled
            | ContentUploadState::Completed => Ok(ContentUploadRecordTransition::AlreadyApplied),
            ContentUploadState::IntentPersisted => {
                Err(CloudFilesCoreError::invalid_content_upload(
                    "remote commit requires a backend upload session",
                ))
            }
        }
    }

    /// Records a known or unknown conditional remote outcome.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn record_remote_outcome(
        &mut self,
        outcome: MutationRemoteOutcome,
    ) -> Result<ContentUploadRecordTransition> {
        if let MutationRemoteOutcome::Committed { item }
        | MutationRemoteOutcome::AlreadyCommitted { item } = &outcome
        {
            let Some(item) = item.as_ref() else {
                return Err(CloudFilesCoreError::invalid_content_upload(
                    "committed upload outcome requires current item metadata",
                ));
            };
            if item.key() != self.intent.base_cache_key().item_key() {
                return Err(CloudFilesCoreError::invalid_content_upload(
                    "committed upload outcome belongs to another item",
                ));
            }
            let Some(content) = item.content() else {
                return Err(CloudFilesCoreError::invalid_content_upload(
                    "committed upload outcome must describe file content",
                ));
            };
            if content.size() != self.intent.snapshot().size() {
                return Err(CloudFilesCoreError::invalid_content_upload(
                    "committed upload size does not match the immutable snapshot",
                ));
            }
        }
        let next_state = if matches!(outcome, MutationRemoteOutcome::RemoteOutcomeUnknown) {
            ContentUploadState::RemoteOutcomeUnknown
        } else {
            ContentUploadState::RemoteOutcomeKnown
        };
        let same_outcome = self.remote_outcome.as_ref() == Some(&outcome);
        let outcome_is_already_durable = matches!(
            self.state,
            ContentUploadState::RemoteOutcomeUnknown
                | ContentUploadState::RemoteOutcomeKnown
                | ContentUploadState::MetadataReconciled
                | ContentUploadState::Completed
        );
        if same_outcome && outcome_is_already_durable {
            return Ok(ContentUploadRecordTransition::AlreadyApplied);
        }
        if !matches!(
            self.state,
            ContentUploadState::RemoteCommitting | ContentUploadState::RemoteOutcomeUnknown
        ) {
            return Err(CloudFilesCoreError::invalid_content_upload(
                "remote upload outcome must follow commit or reconcile an unknown outcome",
            ));
        }
        self.state = next_state;
        self.remote_outcome = Some(outcome);
        Ok(ContentUploadRecordTransition::Applied)
    }

    /// Marks local metadata reconciled after a known remote outcome.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn mark_metadata_reconciled(&mut self) -> Result<ContentUploadRecordTransition> {
        match self.state {
            ContentUploadState::RemoteOutcomeKnown => {
                self.state = ContentUploadState::MetadataReconciled;
                Ok(ContentUploadRecordTransition::Applied)
            }
            ContentUploadState::MetadataReconciled | ContentUploadState::Completed => {
                Ok(ContentUploadRecordTransition::AlreadyApplied)
            }
            ContentUploadState::IntentPersisted
            | ContentUploadState::Uploading
            | ContentUploadState::RemoteCommitting
            | ContentUploadState::RemoteOutcomeUnknown => {
                Err(CloudFilesCoreError::invalid_content_upload(
                    "upload metadata reconciliation requires a known remote outcome",
                ))
            }
        }
    }

    /// Marks the upload terminal after metadata reconciliation.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn complete(&mut self) -> Result<ContentUploadRecordTransition> {
        match self.state {
            ContentUploadState::MetadataReconciled => {
                self.state = ContentUploadState::Completed;
                Ok(ContentUploadRecordTransition::Applied)
            }
            ContentUploadState::Completed => Ok(ContentUploadRecordTransition::AlreadyApplied),
            ContentUploadState::IntentPersisted
            | ContentUploadState::Uploading
            | ContentUploadState::RemoteCommitting
            | ContentUploadState::RemoteOutcomeUnknown
            | ContentUploadState::RemoteOutcomeKnown => {
                Err(CloudFilesCoreError::invalid_content_upload(
                    "upload completion requires metadata reconciliation",
                ))
            }
        }
    }
}
