//! Provider-independent records and control rules for paused-session sync.
//!
//! A production provider must apply each [`SyncCommand`] atomically. The
//! PocketBase routes mirror these revision, owner, generation, and receipt
//! checks inside one database transaction.

use crate::storage::{PortableEvent, PortableHistory, PortableVerification};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffTimerState {
    Unstarted,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableHandoffTimer {
    pub id: String,
    pub position: i64,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub name: String,
    pub notes: String,
    pub state: HandoffTimerState,
    /// Displayed interval after verification adjustments.
    pub elapsed_ms: i64,
    /// Original locally counted interval before adjustments.
    pub raw_elapsed_ms: i64,
    pub excluded_ms: i64,
    pub series_id: String,
    pub continues_task_id: Option<String>,
    pub prior_total_ms: i64,
    pub prior_sessions: i64,
}

/// One complete paused checkpoint of a session. The snapshot includes
/// unstarted timers and their in-memory details so a handoff does not lose
/// edits that have not yet created SQLite task rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableHandoff {
    pub format_version: u32,
    pub revision: u64,
    pub generation: u64,
    pub session_id: String,
    pub started_at: DateTime<Utc>,
    pub parallel: bool,
    pub persisted: bool,
    pub timers: Vec<PortableHandoffTimer>,
    pub events: Vec<PortableEvent>,
    pub verifications: Vec<PortableVerification>,
}

impl PortableHandoff {
    /// Whether this is the untouched single-timer placeholder that the
    /// previous close path could persist before any work was recorded.
    pub fn is_pristine_placeholder(&self) -> bool {
        if self.format_version != 1
            || self.persisted
            || self.parallel
            || self.timers.len() != 1
            || !self.events.is_empty()
            || !self.verifications.is_empty()
        {
            return false;
        }

        let timer = &self.timers[0];
        timer.state == HandoffTimerState::Unstarted
            && timer.position == 1
            && timer.id == timer.series_id
            && timer.created_at.is_none()
            && timer.updated_at.is_none()
            && timer.completed_at.is_none()
            && timer.name.is_empty()
            && timer.notes.is_empty()
            && timer.elapsed_ms == 0
            && timer.raw_elapsed_ms == 0
            && timer.excluded_ms == 0
            && timer.continues_task_id.is_none()
            && timer.prior_total_ms == 0
            && timer.prior_sessions == 0
    }

    pub fn validate(&self) -> Result<(), SyncError> {
        if self.format_version != 1 || self.session_id.trim().is_empty() || self.timers.is_empty() {
            return Err(SyncError::Invalid(
                "unsupported or incomplete handoff".into(),
            ));
        }
        let mut timer_ids = HashSet::new();
        let mut positions = HashSet::new();
        for timer in &self.timers {
            if timer.id.trim().is_empty()
                || timer.position < 1
                || timer.elapsed_ms < 0
                || timer.raw_elapsed_ms < timer.elapsed_ms
                || timer.excluded_ms != timer.raw_elapsed_ms - timer.elapsed_ms
                || timer.prior_total_ms < 0
                || timer.prior_sessions < 0
                || (timer.state == HandoffTimerState::Paused
                    && (timer.created_at.is_none() || timer.updated_at.is_none()))
                || !timer_ids.insert(timer.id.as_str())
                || !positions.insert(timer.position)
            {
                return Err(SyncError::Invalid(
                    "handoff timer data is inconsistent".into(),
                ));
            }
        }
        if self
            .events
            .iter()
            .any(|event| !timer_ids.contains(event.task_id.as_str()))
            || self
                .verifications
                .iter()
                .any(|verification| !timer_ids.contains(verification.task_id.as_str()))
        {
            return Err(SyncError::Invalid(
                "handoff has an event for a missing timer".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncWorkspace {
    pub workspace_id: String,
    pub revision: u64,
    pub generation: u64,
    pub owner_host_id: Option<String>,
    pub active_session: Option<PortableHandoff>,
    pub history: PortableHistory,
    #[serde(default, skip_serializing)]
    receipts: Vec<OperationReceipt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncHandoffRequestStatus {
    Pending,
    Acknowledged,
    Expired,
}

/// A short-lived request for the current owner to pause and publish its
/// session. It is separate from the revisioned workspace so asking for a
/// handoff never changes ownership or the workspace revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncHandoffRequest {
    pub request_id: String,
    pub requester_host_id: String,
    pub owner_host_id: String,
    pub generation: u64,
    pub status: SyncHandoffRequestStatus,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OperationReceipt {
    operation_id: String,
    fingerprint: String,
    revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncCommand {
    Merge {
        expected_revision: u64,
        operation_id: String,
        history: PortableHistory,
    },
    Claim {
        expected_revision: u64,
        host_id: String,
        operation_id: String,
    },
    Pause {
        expected_revision: u64,
        host_id: String,
        generation: u64,
        operation_id: String,
        handoff: PortableHandoff,
        history: PortableHistory,
    },
    EndSession {
        expected_revision: u64,
        host_id: String,
        generation: u64,
        operation_id: String,
        history: PortableHistory,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncReply {
    pub revision: u64,
    pub generation: u64,
    pub owner_host_id: Option<String>,
    pub deduplicated: bool,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SyncError {
    #[error("workspace revision changed; sync again before retrying")]
    StaleRevision,
    #[error("another host currently controls this session")]
    AlreadyOwned,
    #[error("this host no longer controls the session")]
    NotOwner,
    #[error("sync operation ID was reused for different content")]
    OperationIdReuse,
    #[error("sync conflict: {0}")]
    Conflict(String),
    #[error("invalid sync data: {0}")]
    Invalid(String),
}

impl SyncWorkspace {
    pub fn empty(workspace_id: impl Into<String>) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            revision: 0,
            generation: 0,
            owner_host_id: None,
            active_session: None,
            history: PortableHistory {
                format_version: 1,
                sessions: Vec::new(),
                tasks: Vec::new(),
                events: Vec::new(),
                verifications: Vec::new(),
            },
            receipts: Vec::new(),
        }
    }

    /// Apply a revisioned command. Replaying the same operation ID and exact
    /// payload returns a deduplicated response without changing state.
    pub fn apply(&mut self, command: &SyncCommand) -> Result<SyncReply, SyncError> {
        let (operation_id, expected_revision) = command_parts(command);
        if operation_id.trim().is_empty() {
            return Err(SyncError::Invalid("operation ID is empty".into()));
        }
        let fingerprint = serde_json::to_string(command)
            .map_err(|error| SyncError::Invalid(error.to_string()))?;
        if let Some(receipt) = self
            .receipts
            .iter()
            .find(|receipt| receipt.operation_id == operation_id)
        {
            if receipt.fingerprint != fingerprint {
                return Err(SyncError::OperationIdReuse);
            }
            return Ok(self.reply(true));
        }
        if expected_revision != self.revision {
            return Err(SyncError::StaleRevision);
        }

        match command {
            SyncCommand::Merge { history, .. } => {
                if self.owner_host_id.is_some() {
                    return Err(SyncError::AlreadyOwned);
                }
                self.history = merge_histories(&self.history, history)?;
            }
            SyncCommand::Claim { host_id, .. } => {
                if host_id.trim().is_empty() {
                    return Err(SyncError::Invalid("host ID is empty".into()));
                }
                if self.owner_host_id.is_some() {
                    return Err(SyncError::AlreadyOwned);
                }
                self.generation = self.generation.saturating_add(1);
                self.owner_host_id = Some(host_id.clone());
                if let Some(active) = &mut self.active_session {
                    active.generation = self.generation;
                    active.revision = self.revision.saturating_add(1);
                }
            }
            SyncCommand::Pause {
                host_id,
                generation,
                handoff,
                history,
                ..
            } => {
                self.require_owner(host_id, *generation)?;
                handoff.validate()?;
                if let Some(current) = &self.active_session {
                    if current.session_id != handoff.session_id {
                        return Err(SyncError::Conflict(
                            "a different session is already available for handoff".into(),
                        ));
                    }
                }
                self.history = merge_histories(&self.history, history)?;
                let mut handoff = handoff.clone();
                handoff.generation = self.generation;
                handoff.revision = self.revision.saturating_add(1);
                self.active_session = Some(handoff);
                self.owner_host_id = None;
            }
            SyncCommand::EndSession {
                host_id,
                generation,
                history,
                ..
            } => {
                self.require_owner(host_id, *generation)?;
                if let Some(active) = &self.active_session {
                    if !history
                        .sessions
                        .iter()
                        .any(|session| session.id == active.session_id)
                    {
                        return Err(SyncError::Invalid(
                            "ending a synced session requires its completed history record".into(),
                        ));
                    }
                }
                self.history = merge_histories(&self.history, history)?;
                self.active_session = None;
                self.owner_host_id = None;
            }
        }

        self.revision = self.revision.saturating_add(1);
        self.receipts.push(OperationReceipt {
            operation_id: operation_id.to_owned(),
            fingerprint,
            revision: self.revision,
        });
        Ok(self.reply(false))
    }

    fn require_owner(&self, host_id: &str, generation: u64) -> Result<(), SyncError> {
        if self.owner_host_id.as_deref() != Some(host_id) || self.generation != generation {
            return Err(SyncError::NotOwner);
        }
        Ok(())
    }

    fn reply(&self, deduplicated: bool) -> SyncReply {
        SyncReply {
            revision: self.revision,
            generation: self.generation,
            owner_host_id: self.owner_host_id.clone(),
            deduplicated,
        }
    }
}

impl SyncCommand {
    pub fn operation_id(&self) -> &str {
        match self {
            Self::Merge { operation_id, .. }
            | Self::Claim { operation_id, .. }
            | Self::Pause { operation_id, .. }
            | Self::EndSession { operation_id, .. } => operation_id,
        }
    }
}

fn command_parts(command: &SyncCommand) -> (&str, u64) {
    match command {
        SyncCommand::Claim {
            expected_revision,
            operation_id,
            ..
        }
        | SyncCommand::Pause {
            expected_revision,
            operation_id,
            ..
        }
        | SyncCommand::EndSession {
            expected_revision,
            operation_id,
            ..
        } => (operation_id, *expected_revision),
        SyncCommand::Merge {
            expected_revision,
            operation_id,
            ..
        } => (operation_id, *expected_revision),
    }
}

fn merge_histories(
    left: &PortableHistory,
    right: &PortableHistory,
) -> Result<PortableHistory, SyncError> {
    if left.format_version != 1 || right.format_version != 1 {
        return Err(SyncError::Invalid("unknown history format".into()));
    }
    let mut result = left.clone();
    merge_by_id(
        &mut result.sessions,
        &right.sessions,
        |record| record.id.as_str(),
        "session",
    )?;
    merge_by_id(
        &mut result.tasks,
        &right.tasks,
        |record| record.id.as_str(),
        "timer",
    )?;
    merge_by_id(
        &mut result.events,
        &right.events,
        |record| record.sync_id.as_str(),
        "event",
    )?;
    merge_by_id(
        &mut result.verifications,
        &right.verifications,
        |record| record.sync_id.as_str(),
        "verification",
    )?;
    Ok(result)
}

fn merge_by_id<T: Clone + PartialEq>(
    existing: &mut Vec<T>,
    incoming: &[T],
    identity: impl Fn(&T) -> &str,
    kind: &str,
) -> Result<(), SyncError> {
    let mut index: HashMap<String, usize> = HashMap::new();
    for (position, record) in existing.iter().enumerate() {
        if index
            .insert(identity(record).to_owned(), position)
            .is_some()
        {
            return Err(SyncError::Invalid(format!("duplicate {kind} identity")));
        }
    }
    for record in incoming {
        let id = identity(record).to_owned();
        if let Some(position) = index.get(&id).copied() {
            if existing[position] != *record {
                return Err(SyncError::Conflict(format!(
                    "{kind} {} has different recorded content",
                    id
                )));
            }
        } else {
            index.insert(id, existing.len());
            existing.push(record.clone());
        }
    }
    Ok(())
}
