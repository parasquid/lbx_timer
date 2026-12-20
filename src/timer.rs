use crate::breakdown::{self, Segment};
use crate::event_log::{self, Continuation, LogEntry};
use crate::storage::{
    timer_label, AppData, AppError, Event, EventKind, NewTimer, SeriesTotal, SessionEnd,
    SessionSummary, SwitchTarget, SyncBinding, Task, TaskState,
};
use crate::sync::{HandoffTimerState, PortableHandoff, PortableHandoffTimer};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use thiserror::Error;
use uuid::Uuid;

/// A forward wall-clock jump larger than this is treated as suspend/sleep.
pub const SLEEP_GAP_MS: i64 = 5_000;

/// Upper bound on timers in one session; it keeps the list readable.
pub const MAX_TIMERS: usize = 9;

#[derive(Debug, Error)]
pub enum TimerError {
    #[error(transparent)]
    Storage(#[from] AppError),
    #[error("there is no such timer in the current session")]
    UnknownTimer,
    #[error("a session can hold at most {MAX_TIMERS} timers")]
    TooManyTimers,
    #[error("only a timer that has never run can be removed")]
    TimerHasTime,
    #[error("a session always keeps at least one timer")]
    LastTimer,
    #[error("the current task cannot be deleted while it is open")]
    CannotDeleteActiveTask,
    #[error("the current session is already loaded")]
    CannotLoadCurrentSession,
    #[error("every timer of that session is already in the current session")]
    AlreadyLoaded,
    #[error("that session has no timers to load")]
    NothingToLoad,
}

/// What happens to a current session that already has recorded time when an
/// earlier session is loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadMode {
    /// Add the loaded timers to the current session.
    AddToCurrent,
    /// End the current session first; the loaded timers start a new one.
    EndCurrentFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerState {
    /// Created but never started; nothing is stored yet.
    Unstarted,
    Running,
    Paused,
}

/// One member of the current session's linked timer set.
#[derive(Debug, Clone)]
pub struct Timer {
    /// Stable ID; becomes the task ID when the timer first starts.
    pub id: String,
    /// 1-based number used for the default label ("Timer 2").
    pub number: i64,
    pub name: String,
    pub notes: String,
    pub state: TimerState,
    /// Time in this session.
    pub elapsed_ms: i64,
    /// Hubstaff-confirmed exclusions. Raw local accounting is preserved in
    /// storage; visible time omits these automatically reconciled intervals.
    excluded_ms: i64,
    /// The piece of work this timer belongs to across sessions.
    pub series_id: String,
    /// The timer from an earlier session that this one continues.
    pub continues_task_id: Option<String>,
    /// Time and sessions recorded for this piece of work before this session.
    pub prior: SeriesTotal,
}

impl Timer {
    fn new(number: i64) -> Self {
        let id = Uuid::new_v4().to_string();
        Self {
            series_id: id.clone(),
            id,
            number,
            name: String::new(),
            notes: String::new(),
            state: TimerState::Unstarted,
            elapsed_ms: 0,
            excluded_ms: 0,
            continues_task_id: None,
            prior: SeriesTotal::default(),
        }
    }

    /// Whether this timer continues work from earlier sessions.
    pub fn is_continued(&self) -> bool {
        self.prior.sessions > 0
    }

    /// Time across every session of this piece of work, including this one.
    pub fn total_ms(&self) -> i64 {
        self.prior.total_ms + self.elapsed_ms.max(0)
    }

    /// Original locally counted time, before Hubstaff-backed exclusions.
    pub fn raw_elapsed_ms(&self) -> i64 {
        self.elapsed_ms + self.excluded_ms
    }

    /// Sessions with recorded time for this piece of work, counting this
    /// one once it has started.
    pub fn total_sessions(&self) -> i64 {
        self.prior.sessions + i64::from(self.is_persisted())
    }

    /// Untouched placeholder: never run, unnamed, no notes, not a
    /// continuation. Loading a session replaces such timers.
    fn is_pristine(&self) -> bool {
        self.state == TimerState::Unstarted
            && self.number == 1
            && self.id == self.series_id
            && self.name.is_empty()
            && self.notes.is_empty()
            && self.continues_task_id.is_none()
            && self.elapsed_ms == 0
            && self.excluded_ms == 0
            && self.prior.total_ms == 0
            && self.prior.sessions == 0
    }

    /// Display name: the user's name or "Timer N".
    pub fn label(&self) -> String {
        timer_label(&self.name, self.number)
    }

    pub fn is_persisted(&self) -> bool {
        self.state != TimerState::Unstarted
    }
}

/// The linked set of timers for this launch. At most one timer runs; starting
/// any timer pauses the running one (like a radio group).
///
/// The session row is written lazily with the first start, so a launch with
/// no recorded time leaves nothing behind.
#[derive(Debug, Clone)]
pub struct CurrentSession {
    pub id: String,
    pub persisted: bool,
    pub parallel: bool,
    pub timers: Vec<Timer>,
    next_number: i64,
}

impl CurrentSession {
    fn fresh() -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            persisted: false,
            parallel: false,
            timers: vec![Timer::new(1)],
            next_number: 2,
        }
    }

    pub fn running(&self) -> Option<&Timer> {
        self.timers.iter().find(|t| t.state == TimerState::Running)
    }

    pub fn timer(&self, id: &str) -> Option<&Timer> {
        self.timers.iter().find(|t| t.id == id)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.timer(id).is_some()
    }

    /// Sum of every timer's elapsed time: the session total.
    pub fn total_ms(&self) -> i64 {
        self.timers.iter().map(|t| t.elapsed_ms.max(0)).sum()
    }

    pub fn has_recorded_time(&self) -> bool {
        self.timers.iter().any(Timer::is_persisted)
    }

    fn is_pristine(&self) -> bool {
        !self.persisted
            && !self.parallel
            && self.timers.len() == 1
            && self.timers.iter().all(Timer::is_pristine)
    }

    fn index_of(&self, id: &str) -> Result<usize, TimerError> {
        self.timers
            .iter()
            .position(|t| t.id == id)
            .ok_or(TimerError::UnknownTimer)
    }

    fn running_index(&self) -> Option<usize> {
        self.timers
            .iter()
            .position(|t| t.state == TimerState::Running)
    }
}

pub struct TimerEngine {
    db: AppData,
    session: CurrentSession,
    restored_from_checkpoint: bool,
    restored_from_local_checkpoint: bool,
    last_mono_ms: u64,
    last_wall_ms: i64,
    notice: Option<String>,
    sync_enabled: bool,
}

impl TimerEngine {
    /// Recover an uncertain running interval at the last checkpoint and close
    /// any session an unclean exit left open. A checkpoint written by a clean
    /// window close restores that same unfinished session with every timer
    /// paused; otherwise launch begins a fresh session.
    pub fn boot(db: AppData, now: DateTime<Utc>, mono_ms: u64) -> Result<Self, TimerError> {
        Self::boot_inner(db, now, mono_ms, false)
    }

    fn boot_inner(
        mut db: AppData,
        now: DateTime<Utc>,
        mono_ms: u64,
        sync_enabled: bool,
    ) -> Result<Self, TimerError> {
        db.recover_time_verifications()?;
        if let Some(handoff) = db.take_local_session_checkpoint()? {
            return Ok(Self {
                db,
                session: current_session_from_handoff(&handoff),
                restored_from_checkpoint: true,
                restored_from_local_checkpoint: true,
                last_mono_ms: mono_ms,
                last_wall_ms: now.timestamp_millis(),
                notice: None,
                sync_enabled,
            });
        }
        if sync_enabled {
            if let Some((handoff, _released)) = db.local_handoff()? {
                let ended = db
                    .session(&handoff.session_id)?
                    .is_some_and(|session| session.ended_at.is_some());
                if !ended {
                    return Ok(Self {
                        db,
                        session: current_session_from_handoff(&handoff),
                        restored_from_checkpoint: true,
                        restored_from_local_checkpoint: false,
                        last_mono_ms: mono_ms,
                        last_wall_ms: now.timestamp_millis(),
                        notice: None,
                        sync_enabled,
                    });
                }
            }
        }

        let mut notice = None;
        // Close sessions first so their end time is the last checkpoint,
        // before the recovery event below touches `updated_at`.
        db.close_abandoned_sessions()?;
        let abandoned = db.running_tasks()?;
        if !abandoned.is_empty() {
            let running: Vec<_> = abandoned
                .iter()
                .map(|task| (task.id.as_str(), task.elapsed_ms))
                .collect();
            db.save_running_batch(&running, now, Some((
                EventKind::RecoveryPause,
                Some("Recovered after an unclean exit; time since the last checkpoint was not counted."),
            )))?;
            notice = Some(
                "Recovered the previous task. Time after its last checkpoint was not counted."
                    .to_owned(),
            );
        }
        Ok(Self {
            db,
            session: CurrentSession::fresh(),
            restored_from_checkpoint: false,
            restored_from_local_checkpoint: false,
            last_mono_ms: mono_ms,
            last_wall_ms: now.timestamp_millis(),
            notice,
            sync_enabled,
        })
    }

    /// Start in synced mode after applying the same-computer checkpoint and
    /// crash recovery rules as local-only startup.
    pub fn boot_synced(db: AppData, now: DateTime<Utc>, mono_ms: u64) -> Result<Self, TimerError> {
        Self::boot_inner(db, now, mono_ms, true)
    }

    /// True when this launch restored the same computer's saved close
    /// checkpoint. Hubstaff must not start restored timers just because the
    /// tracker is already running.
    pub fn restored_from_checkpoint(&self) -> bool {
        self.restored_from_checkpoint
    }

    /// Whether the current session exactly matches a remote paused checkpoint.
    /// A shared session ID alone is insufficient: revisions may carry newer
    /// timer totals, notes, links, events, or verification results.
    pub fn matches_handoff(&self, handoff: &PortableHandoff) -> Result<bool, TimerError> {
        if self.session.id != handoff.session_id {
            return Ok(false);
        }
        let local = self.handoff_snapshot(Utc::now())?;
        Ok(local.format_version == handoff.format_version
            && local.session_id == handoff.session_id
            && local.parallel == handoff.parallel
            && local.persisted == handoff.persisted
            && (!local.persisted || local.started_at == handoff.started_at)
            && local.timers == handoff.timers
            && local.events == handoff.events
            && local.verifications == handoff.verifications)
    }

    pub fn can_restore_handoff(&self, handoff: &PortableHandoff) -> Result<bool, TimerError> {
        if self.session.id != handoff.session_id && !self.session.is_pristine() {
            return Ok(false);
        }
        if self
            .db
            .local_handoff()?
            .is_some_and(|(local, released)| !released && local.session_id == handoff.session_id)
            && !self.matches_handoff(handoff)?
        {
            return Ok(false);
        }
        if self.restored_from_local_checkpoint && self.session.id == handoff.session_id {
            return self.matches_handoff(handoff);
        }
        Ok(true)
    }

    pub fn sync_enabled(&self) -> bool {
        self.sync_enabled
    }

    pub fn session_is_pristine(&self) -> bool {
        self.session.is_pristine()
    }

    pub fn sync_destination(&self) -> Result<Option<SyncBinding>, TimerError> {
        Ok(self.db.sync_destination()?)
    }

    /// Attach an already open pristine local engine to an explicitly selected
    /// sync destination without replacing its in-memory session.
    pub fn bind_sync_destination(&mut self, binding: &SyncBinding) -> Result<(), TimerError> {
        self.db.bind_sync_destination(binding)?;
        self.sync_enabled = true;
        Ok(())
    }

    /// Pause every running timer, save a portable checkpoint locally, and
    /// return the payload for the provider. The session remains open and can
    /// be resumed later; the caller marks it released only after the provider
    /// acknowledges the matching revision.
    pub fn pause_for_handoff(
        &mut self,
        now: DateTime<Utc>,
        mono_ms: u64,
    ) -> Result<PortableHandoff, TimerError> {
        let handoff = self.pause_and_save_checkpoint(now, mono_ms, true)?;
        self.sync_enabled = true;
        Ok(handoff)
    }

    fn pause_and_save_checkpoint(
        &mut self,
        now: DateTime<Utc>,
        mono_ms: u64,
        for_sync: bool,
    ) -> Result<PortableHandoff, TimerError> {
        self.advance(now, mono_ms)?;
        let running = self
            .session
            .timers
            .iter()
            .filter(|timer| timer.state == TimerState::Running)
            .map(|timer| (timer.id.as_str(), timer.raw_elapsed_ms()))
            .collect::<Vec<_>>();
        self.db.save_running_batch(
            &running,
            now,
            Some((
                EventKind::ClosePause,
                Some("Window closed; session saved paused."),
            )),
        )?;
        for timer in &mut self.session.timers {
            if timer.state == TimerState::Running {
                timer.state = TimerState::Paused;
            }
        }
        let handoff = self.handoff_snapshot(now)?;
        if for_sync {
            self.db.save_local_handoff(&handoff, false)?;
        } else {
            self.db.save_local_session_checkpoint(&handoff)?;
        }
        self.sync_clock(now, mono_ms);
        Ok(handoff)
    }

    /// Close a synced window without persisting a placeholder-only session.
    /// Any edited, continued, added, running, or recorded timer still gets a
    /// durable handoff so unstarted work and existing time are preserved.
    pub fn pause_for_close_handoff(
        &mut self,
        now: DateTime<Utc>,
        mono_ms: u64,
    ) -> Result<Option<PortableHandoff>, TimerError> {
        if self.session.is_pristine() {
            self.advance(now, mono_ms)?;
            return Ok(None);
        }
        self.pause_and_save_checkpoint(now, mono_ms, self.sync_enabled)
            .map(Some)
    }

    /// Record a provider acknowledgement for the exact local handoff.
    pub fn mark_handoff_released(
        &mut self,
        session_id: &str,
        revision: u64,
        generation: u64,
    ) -> Result<(), TimerError> {
        self.db
            .mark_handoff_released(session_id, revision, generation)?;
        Ok(())
    }

    /// Accept a newer server snapshot for a session already present locally.
    /// Any unsent outbox operation blocks reconciliation so it remains
    /// available for normal replay and stale-command handling.
    pub fn mark_handoff_released_from_remote(
        &mut self,
        handoff: &PortableHandoff,
        workspace_revision: u64,
        workspace_generation: u64,
    ) -> Result<(), TimerError> {
        if !self.db.pending_sync_commands()?.is_empty() {
            return Err(AppError::SyncConflict(
                "pending sync operations must be resolved before checkpoint reconciliation".into(),
            )
            .into());
        }
        self.db.mark_handoff_released_from_remote(
            handoff,
            workspace_revision,
            workspace_generation,
        )?;
        Ok(())
    }

    pub fn local_handoff(&self) -> Result<Option<(PortableHandoff, bool)>, TimerError> {
        Ok(self.db.local_handoff()?)
    }

    pub fn save_local_handoff(
        &mut self,
        handoff: &PortableHandoff,
        released: bool,
    ) -> Result<(), TimerError> {
        self.db.save_local_handoff(handoff, released)?;
        Ok(())
    }

    pub fn queue_sync_command(
        &mut self,
        command: &crate::sync::SyncCommand,
    ) -> Result<(), TimerError> {
        self.db.queue_sync_command(command)?;
        Ok(())
    }

    pub fn pending_sync_commands(&self) -> Result<Vec<crate::sync::SyncCommand>, TimerError> {
        Ok(self.db.pending_sync_commands()?)
    }

    pub fn remove_sync_command(&mut self, operation_id: &str) -> Result<(), TimerError> {
        self.db.remove_sync_command(operation_id)?;
        Ok(())
    }

    pub fn clear_local_handoff(&mut self, session_id: &str) -> Result<(), TimerError> {
        self.db.clear_local_handoff(session_id)?;
        Ok(())
    }

    /// Drop only a legacy checkpoint that is provably an untouched placeholder.
    /// Any local record, edited timer, link, parallel mode, or queued operation
    /// keeps the checkpoint for review.
    pub fn clear_legacy_pristine_handoff_if_unreferenced(
        &mut self,
        session_id: &str,
    ) -> Result<bool, TimerError> {
        if self.session.id != session_id || !self.session.is_pristine() {
            return Ok(false);
        }
        let Some((handoff, released)) = self.db.local_handoff()? else {
            return Ok(false);
        };
        if released
            || handoff.session_id != session_id
            || !handoff.is_pristine_placeholder()
            || !self.db.pending_sync_commands()?.is_empty()
            || self.db.session(session_id)?.is_some()
            || !self.db.session_tasks(session_id)?.is_empty()
            || !self.db.session_events(session_id)?.is_empty()
        {
            return Ok(false);
        }
        for timer in &handoff.timers {
            if self.db.task(&timer.id)?.is_some() {
                return Ok(false);
            }
            let prior = self.db.series_total(&timer.series_id)?;
            if prior.total_ms != 0 || prior.sessions != 0 {
                return Ok(false);
            }
        }

        self.db.clear_local_handoff(session_id)?;
        self.session = CurrentSession::fresh();
        Ok(true)
    }

    fn handoff_snapshot(&self, now: DateTime<Utc>) -> Result<PortableHandoff, TimerError> {
        let started_at = if self.session.persisted {
            self.db
                .session(&self.session.id)?
                .map(|session| session.started_at)
                .unwrap_or(now)
        } else {
            now
        };
        let mut timers = Vec::new();
        for timer in &self.session.timers {
            let stored = if timer.is_persisted() {
                self.db.task(&timer.id)?
            } else {
                None
            };
            timers.push(PortableHandoffTimer {
                id: timer.id.clone(),
                position: timer.number,
                created_at: stored.as_ref().map(|task| task.created_at),
                updated_at: stored.as_ref().map(|task| task.updated_at),
                completed_at: stored.as_ref().and_then(|task| task.completed_at),
                name: timer.name.clone(),
                notes: timer.notes.clone(),
                state: if timer.state == TimerState::Unstarted {
                    HandoffTimerState::Unstarted
                } else {
                    HandoffTimerState::Paused
                },
                elapsed_ms: timer.elapsed_ms,
                raw_elapsed_ms: timer.raw_elapsed_ms(),
                excluded_ms: timer.excluded_ms,
                series_id: timer.series_id.clone(),
                continues_task_id: timer.continues_task_id.clone(),
                prior_total_ms: timer.prior.total_ms,
                prior_sessions: timer.prior.sessions,
            });
        }
        let mut events = Vec::new();
        let mut verifications = Vec::new();
        if self.session.persisted {
            for (index, event) in self
                .db
                .session_events(&self.session.id)?
                .into_iter()
                .enumerate()
            {
                events.push(crate::storage::PortableEvent {
                    sync_id: event.sync_id,
                    session_position: index as i64,
                    task_id: event.task_id,
                    kind: event.kind,
                    occurred_at: event.occurred_at,
                    elapsed_ms: event.elapsed_ms,
                    details: event.details,
                    cause: event.cause,
                    related_task_id: event.related_task_id,
                });
            }
            let timer_ids = self
                .session
                .timers
                .iter()
                .map(|timer| timer.id.as_str())
                .collect::<HashSet<_>>();
            verifications = self
                .db
                .time_verifications()?
                .into_iter()
                .filter(|verification| timer_ids.contains(verification.task_id.as_str()))
                .map(|verification| {
                    let excluded_ms = verification
                        .excluded_elapsed_ranges()
                        .iter()
                        .map(|(start, end)| end.saturating_sub(*start))
                        .sum();
                    crate::storage::PortableVerification {
                        sync_id: verification.sync_id,
                        task_id: verification.task_id,
                        started_at: verification.started_at,
                        ended_at: verification.ended_at,
                        elapsed_start_ms: verification.elapsed_start_ms,
                        elapsed_end_ms: verification.elapsed_end_ms,
                        state: verification.state,
                        reason: verification.reason,
                        evidence: verification.evidence,
                        excluded_ranges: verification.excluded_ranges,
                        excluded_ms,
                    }
                })
                .collect();
        }
        Ok(PortableHandoff {
            format_version: 1,
            revision: 0,
            generation: 0,
            session_id: self.session.id.clone(),
            started_at,
            parallel: self.session.parallel,
            persisted: self.session.persisted,
            timers,
            events,
            verifications,
        })
    }

    pub fn session(&self) -> &CurrentSession {
        &self.session
    }

    pub fn timers(&self) -> &[Timer] {
        &self.session.timers
    }

    pub fn timer(&self, id: &str) -> Option<&Timer> {
        self.session.timer(id)
    }

    pub fn running(&self) -> Option<&Timer> {
        self.session.running()
    }

    pub fn running_timers(&self) -> impl Iterator<Item = &Timer> {
        self.session
            .timers
            .iter()
            .filter(|timer| timer.state == TimerState::Running)
    }

    pub fn set_parallel(&mut self, parallel: bool) -> Result<(), TimerError> {
        if !parallel && self.running_timers().nth(1).is_some() {
            return Err(AppError::InvalidTransition(
                "Pause extra timers before switching to one timer at a time.".into(),
            )
            .into());
        }
        if self.session.persisted {
            self.db.set_parallel(&self.session.id, parallel)?;
        }
        self.session.parallel = parallel;
        Ok(())
    }

    /// All stored tasks, most recently updated first.
    pub fn history(&self) -> Result<Vec<Task>, TimerError> {
        Ok(self.db.tasks()?)
    }

    /// Stored history grouped by linked session.
    pub fn session_history(&self) -> Result<Vec<SessionSummary>, TimerError> {
        Ok(self.db.session_summaries()?)
    }

    pub fn export_history(&self) -> Result<crate::storage::PortableHistory, TimerError> {
        Ok(self.db.export_history()?)
    }

    pub fn merge_history(
        &mut self,
        history: &crate::storage::PortableHistory,
    ) -> Result<(), TimerError> {
        self.db.merge_history(history)?;
        self.refresh_priors()?;
        Ok(())
    }

    /// Merge authenticated workspace history. A newer completion for this
    /// host's acknowledged released handoff closes the stale local session
    /// row and starts a fresh placeholder in memory.
    pub fn merge_synced_history(
        &mut self,
        history: &crate::storage::PortableHistory,
        remote_revision: u64,
    ) -> Result<(), TimerError> {
        let current_id = self.session.id.clone();
        let replaces_current = self.db.local_handoff()?.is_some_and(|(handoff, released)| {
            released
                && handoff.session_id == current_id
                && remote_revision > handoff.revision
                && history
                    .sessions
                    .iter()
                    .any(|session| session.id == current_id)
        });
        self.db.merge_synced_history(history, remote_revision)?;
        if replaces_current {
            self.session = CurrentSession::fresh();
        }
        self.refresh_priors()?;
        Ok(())
    }

    /// Materialize a claimed paused session into this host's SQLite file and
    /// replace only a pristine local placeholder or an older copy of the same
    /// session. Existing unrelated local work remains untouched.
    pub fn restore_handoff(
        &mut self,
        handoff: &PortableHandoff,
        now: DateTime<Utc>,
        mono_ms: u64,
    ) -> Result<(), TimerError> {
        handoff
            .validate()
            .map_err(|error| AppError::InvalidPortableHistory(error.to_string()))?;
        if !self.can_restore_handoff(handoff)? {
            let reason = if self.session.id == handoff.session_id {
                "this local session differs from the shared checkpoint; both copies were preserved for reconciliation"
            } else {
                "another local session has changes; sync handoff was left available"
            };
            return Err(AppError::SyncConflict(reason.into()).into());
        }
        if self.running_timers().next().is_some() {
            return Err(AppError::SyncConflict(
                "pause the current local timer before claiming a synced session".into(),
            )
            .into());
        }
        self.db.apply_handoff(handoff)?;
        self.session = current_session_from_handoff(handoff);
        self.restored_from_checkpoint = true;
        self.restored_from_local_checkpoint = false;
        self.refresh_priors()?;
        self.sync_enabled = true;
        self.sync_clock(now, mono_ms);
        Ok(())
    }

    /// Build a read-only aggregate snapshot, including current names, notes,
    /// and unstarted continuations that have not needed a database row yet.
    pub fn session_report(
        &self,
        selected: &str,
        as_of: DateTime<Utc>,
    ) -> Result<Option<crate::report::SessionReport>, TimerError> {
        let mut sessions = self.session_history()?;
        let current_index = sessions
            .iter()
            .position(|summary| summary.id() == self.session.id);
        let mut current = current_index
            .map(|index| sessions.remove(index))
            .unwrap_or_else(|| SessionSummary {
                session: crate::storage::SessionRecord {
                    parallel: self.session.parallel,
                    id: self.session.id.clone(),
                    started_at: as_of,
                    ended_at: None,
                    end_reason: None,
                },
                tasks: Vec::new(),
                continues_sessions: Vec::new(),
                continued_by_sessions: Vec::new(),
            });
        for timer in &self.session.timers {
            if let Some(task) = current.tasks.iter_mut().find(|task| task.id == timer.id) {
                task.name = timer.name.clone();
                task.notes = timer.notes.clone();
                task.elapsed_ms = timer.elapsed_ms;
            } else {
                current.tasks.push(Task {
                    id: timer.id.clone(),
                    session_id: self.session.id.clone(),
                    position: timer.number,
                    series_id: timer.series_id.clone(),
                    continues_task_id: timer.continues_task_id.clone(),
                    name: timer.name.clone(),
                    notes: timer.notes.clone(),
                    state: if timer.state == TimerState::Running {
                        TaskState::Running
                    } else {
                        TaskState::Paused
                    },
                    created_at: as_of,
                    updated_at: as_of,
                    completed_at: None,
                    elapsed_ms: timer.elapsed_ms,
                });
            }
        }
        sessions.push(current);
        Ok(crate::report::aggregate(&sessions, selected))
    }

    /// Time segments of a stored session, including the live interval of
    /// the running timer when it is the current session.
    pub fn session_segments(&self, session_id: &str) -> Result<Vec<Segment>, TimerError> {
        let events = self.db.session_events(session_id)?;
        let live = self
            .running_timers()
            .filter(|_| self.session.id == session_id)
            .map(|t| (t.id.as_str(), t.raw_elapsed_ms()));
        let segments = breakdown::segments_with_live(&events, live);
        Ok(crate::verification::reconciled_segments(
            segments,
            &self.db.time_verifications()?,
            &events,
        ))
    }

    pub fn events(&self, task_id: &str) -> Result<Vec<Event>, TimerError> {
        Ok(self.db.events(task_id)?)
    }

    pub fn task(&self, task_id: &str) -> Result<Option<Task>, TimerError> {
        Ok(self.db.task(task_id)?)
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn clear_notice(&mut self) {
        self.notice = None;
    }

    pub fn tick(&mut self, now: DateTime<Utc>, mono_ms: u64) -> Result<(), TimerError> {
        self.advance(now, mono_ms).map(|_| ())
    }

    pub fn time_verifications(
        &self,
    ) -> Result<Vec<crate::verification::TimeVerification>, TimerError> {
        Ok(self.db.time_verifications()?)
    }

    /// Mark the interval since the last verified running checkpoint. An
    /// existing open interval is retained through repeated failed responses.
    pub fn mark_time_unverified(
        &mut self,
        checkpoint: Option<&(String, DateTime<Utc>, i64)>,
        reason: &str,
        now: DateTime<Utc>,
        mono_ms: u64,
    ) -> Result<(), TimerError> {
        self.mark_timers_unverified(
            checkpoint.map(std::slice::from_ref).unwrap_or_default(),
            reason,
            now,
            mono_ms,
        )
    }

    pub fn verified_checkpoint(
        &mut self,
        now: DateTime<Utc>,
        mono_ms: u64,
    ) -> Result<Option<(String, DateTime<Utc>, i64)>, TimerError> {
        Ok(self.verified_checkpoints(now, mono_ms)?.into_iter().next())
    }

    pub fn mark_timers_unverified(
        &mut self,
        checkpoints: &[(String, DateTime<Utc>, i64)],
        reason: &str,
        now: DateTime<Utc>,
        mono_ms: u64,
    ) -> Result<(), TimerError> {
        self.advance(now, mono_ms)?;
        let intervals: Vec<_> = self
            .running_timers()
            .map(|timer| {
                let (at, elapsed) = checkpoints
                    .iter()
                    .find(|(id, _, elapsed)| *id == timer.id && *elapsed <= timer.raw_elapsed_ms())
                    .map_or((now, timer.raw_elapsed_ms()), |(_, at, elapsed)| {
                        (*at, *elapsed)
                    });
                (timer.id.clone(), at, elapsed)
            })
            .collect();
        self.db
            .save_verification_checkpoints(&intervals, Some(reason))?;
        Ok(())
    }

    pub fn verified_checkpoints(
        &mut self,
        now: DateTime<Utc>,
        mono_ms: u64,
    ) -> Result<Vec<(String, DateTime<Utc>, i64)>, TimerError> {
        self.advance(now, mono_ms)?;
        let checkpoints: Vec<_> = self
            .running_timers()
            .map(|timer| (timer.id.clone(), now, timer.raw_elapsed_ms()))
            .collect();
        self.db.save_verification_checkpoints(&checkpoints, None)?;
        Ok(checkpoints)
    }

    pub fn save_verification_results(
        &mut self,
        results: &[crate::verification::VerificationResult],
    ) -> Result<(), TimerError> {
        self.db.save_verification_results(results)?;
        for timer in &mut self.session.timers {
            if timer.is_persisted() {
                if let Some(task) = self.db.task(&timer.id)? {
                    let raw = timer.raw_elapsed_ms();
                    timer.elapsed_ms = task.elapsed_ms;
                    timer.excluded_ms = raw - task.elapsed_ms;
                }
            }
        }
        self.refresh_priors()?;
        Ok(())
    }

    /// Append an unstarted timer. It does not affect the running timer.
    pub fn add_timer(&mut self) -> Result<String, TimerError> {
        if self.session.timers.len() >= MAX_TIMERS {
            return Err(TimerError::TooManyTimers);
        }
        let timer = Timer::new(self.session.next_number);
        self.session.next_number += 1;
        let id = timer.id.clone();
        self.session.timers.push(timer);
        Ok(id)
    }

    /// Remove a timer that has never run.
    pub fn remove_timer(&mut self, id: &str) -> Result<(), TimerError> {
        let index = self.session.index_of(id)?;
        if self.session.timers[index].is_persisted() {
            return Err(TimerError::TimerHasTime);
        }
        if self.session.timers.len() == 1 {
            return Err(TimerError::LastTimer);
        }
        self.session.timers.remove(index);
        Ok(())
    }

    /// Start or resume timer `id`, pausing whichever timer was running.
    ///
    /// The pause and start are one transaction with one timestamp. Starting
    /// the timer that is already running does nothing.
    pub fn start(&mut self, id: &str, now: DateTime<Utc>, mono_ms: u64) -> Result<(), TimerError> {
        self.start_with_reason(id, now, mono_ms, "Triggered manually in LBX.")
    }

    /// Start or resume with a trigger retained in the event log. The same
    /// trigger is recorded on the previous timer's pause during a switch.
    pub fn start_with_reason(
        &mut self,
        id: &str,
        now: DateTime<Utc>,
        mono_ms: u64,
        reason: &str,
    ) -> Result<(), TimerError> {
        let index = self.session.index_of(id)?;
        if self.session.timers[index].state == TimerState::Running {
            return Ok(());
        }
        let slept = self.advance(now, mono_ms)?;
        let from_index = (!self.session.parallel)
            .then(|| self.session.running_index())
            .flatten();
        let from = from_index.map(|i| {
            let timer = &self.session.timers[i];
            (timer.id.as_str(), timer.raw_elapsed_ms())
        });
        let target = &self.session.timers[index];
        let to = match target.state {
            TimerState::Unstarted => SwitchTarget::Start(NewTimer {
                id: &target.id,
                name: &target.name,
                notes: &target.notes,
                position: target.number,
                series_id: &target.series_id,
                continues_task_id: target.continues_task_id.as_deref(),
            }),
            TimerState::Paused => SwitchTarget::Resume {
                task_id: &target.id,
                elapsed_ms: target.raw_elapsed_ms(),
            },
            TimerState::Running => return Ok(()),
        };
        self.db.start_or_switch(
            &self.session.id,
            self.session.parallel,
            from,
            to,
            now,
            Some(reason),
        )?;

        if let Some(i) = from_index {
            self.session.timers[i].state = TimerState::Paused;
        }
        self.session.timers[index].state = TimerState::Running;
        self.session.persisted = true;
        self.sync_clock(now, mono_ms);
        if !slept {
            self.notice = None;
        }
        Ok(())
    }

    /// Pause the running timer, if any. Every timer stays in the session.
    pub fn pause(&mut self, now: DateTime<Utc>, mono_ms: u64) -> Result<(), TimerError> {
        self.pause_with_reason(now, mono_ms, Some("Triggered manually in LBX."))
    }

    /// Pause the running timer and retain an automatic pause reason in the
    /// existing event details column.
    pub fn pause_with_reason(
        &mut self,
        now: DateTime<Utc>,
        mono_ms: u64,
        reason: Option<&str>,
    ) -> Result<(), TimerError> {
        self.advance(now, mono_ms)?;
        let Some(index) = self.session.running_index() else {
            return Ok(());
        };
        let timer = &self.session.timers[index];
        self.db.transition(
            &timer.id,
            EventKind::Pause,
            now,
            timer.raw_elapsed_ms(),
            reason,
        )?;
        self.session.timers[index].state = TimerState::Paused;
        self.sync_clock(now, mono_ms);
        Ok(())
    }

    pub fn pause_timer(
        &mut self,
        id: &str,
        now: DateTime<Utc>,
        mono_ms: u64,
    ) -> Result<(), TimerError> {
        self.advance(now, mono_ms)?;
        let index = self.session.index_of(id)?;
        let timer = &mut self.session.timers[index];
        if timer.state == TimerState::Running {
            self.db.transition(
                id,
                EventKind::Pause,
                now,
                timer.raw_elapsed_ms(),
                Some("Triggered manually in LBX."),
            )?;
            timer.state = TimerState::Paused;
        }
        Ok(())
    }

    pub fn pause_all_with_reason(
        &mut self,
        now: DateTime<Utc>,
        mono_ms: u64,
        reason: &str,
    ) -> Result<(), TimerError> {
        self.advance(now, mono_ms)?;
        let running: Vec<_> = self
            .session
            .timers
            .iter()
            .filter(|timer| timer.state == TimerState::Running)
            .map(|timer| (timer.id.as_str(), timer.raw_elapsed_ms()))
            .collect();
        self.db
            .save_running_batch(&running, now, Some((EventKind::Pause, Some(reason))))?;
        for timer in &mut self.session.timers {
            if timer.state == TimerState::Running {
                timer.state = TimerState::Paused;
            }
        }
        Ok(())
    }

    /// Complete every timer, close the session, and begin a new session with
    /// one unstarted timer. Returns the ID of the stored session, if any time
    /// was recorded.
    pub fn end_session(
        &mut self,
        now: DateTime<Utc>,
        mono_ms: u64,
    ) -> Result<Option<String>, TimerError> {
        self.close_session(SessionEnd::User, now, mono_ms)
    }

    /// Pause and save a local checkpoint when the window closes. The same
    /// unfinished session is restored on the next launch; only End session
    /// completes it.
    pub fn pause_for_close(&mut self, now: DateTime<Utc>, mono_ms: u64) -> Result<(), TimerError> {
        self.pause_for_close_handoff(now, mono_ms).map(|_| ())
    }

    /// Close the current session in storage (if anything was recorded) and
    /// replace it with a fresh one. Returns the closed session's ID.
    fn close_session(
        &mut self,
        reason: SessionEnd,
        now: DateTime<Utc>,
        mono_ms: u64,
    ) -> Result<Option<String>, TimerError> {
        self.advance(now, mono_ms)?;
        let closed = if self.session.persisted {
            let running = self
                .session
                .running()
                .map(|t| (t.id.as_str(), t.raw_elapsed_ms()));
            self.db
                .end_session(&self.session.id, now, reason, running)?;
            Some(self.session.id.clone())
        } else {
            None
        };
        self.db.clear_local_handoff(&self.session.id)?;
        self.session = CurrentSession::fresh();
        self.sync_clock(now, mono_ms);
        Ok(closed)
    }

    /// Bring the timers of an earlier session back as unstarted timers that
    /// continue it. Each loaded timer keeps the name and notes of the one it
    /// continues, links to it, and shows the time already recorded for that
    /// work. Untouched placeholder timers are replaced; timers whose work is
    /// already in the current session are skipped. Returns the new timer IDs.
    ///
    /// With [`LoadMode::EndCurrentFirst`], a current session that has recorded
    /// time is ended first, so the loaded timers start a new session.
    pub fn load_session(
        &mut self,
        session_id: &str,
        mode: LoadMode,
        now: DateTime<Utc>,
        mono_ms: u64,
    ) -> Result<Vec<String>, TimerError> {
        if session_id == self.session.id {
            return Err(TimerError::CannotLoadCurrentSession);
        }
        let source = self.db.session_tasks(session_id)?;
        if source.is_empty() {
            return Err(TimerError::NothingToLoad);
        }
        // Work out the resulting timer set before changing anything.
        let ending = mode == LoadMode::EndCurrentFirst && self.session.has_recorded_time();
        let kept: Vec<&Timer> = if ending {
            Vec::new()
        } else {
            self.session
                .timers
                .iter()
                .filter(|timer| !timer.is_pristine())
                .collect()
        };
        let present: HashSet<&str> = kept.iter().map(|timer| timer.series_id.as_str()).collect();
        let to_load: Vec<&Task> = source
            .iter()
            .filter(|task| !present.contains(task.series_id.as_str()))
            .collect();
        if to_load.is_empty() {
            return Err(TimerError::AlreadyLoaded);
        }
        if kept.len() + to_load.len() > MAX_TIMERS {
            return Err(TimerError::TooManyTimers);
        }
        let inherit_parallel = (ending || !self.session.persisted)
            && self
                .db
                .session(session_id)?
                .is_some_and(|source| source.parallel);
        let loaded: Vec<Task> = to_load.into_iter().cloned().collect();

        if ending {
            self.end_session(now, mono_ms)?;
        }
        if inherit_parallel {
            self.session.parallel = true;
        }
        self.session.timers.retain(|timer| !timer.is_pristine());
        if self.session.timers.is_empty() {
            self.session.next_number = 1;
        }
        let mut ids = Vec::with_capacity(loaded.len());
        for task in loaded {
            let mut timer = Timer::new(self.session.next_number);
            self.session.next_number += 1;
            // Carry the visible name, so an unnamed "Timer 2" stays "Timer 2".
            timer.name = task.label();
            timer.notes = task.notes;
            timer.series_id = task.series_id;
            timer.continues_task_id = Some(task.id);
            ids.push(timer.id.clone());
            self.session.timers.push(timer);
        }
        // Prior time is read after any ending above, so it includes the
        // time just recorded for the same work.
        self.refresh_priors()?;
        Ok(ids)
    }

    /// Total time of every piece of work in history, keyed by series.
    pub fn series_totals(
        &self,
    ) -> Result<std::collections::HashMap<String, SeriesTotal>, TimerError> {
        Ok(self.db.series_totals()?)
    }

    /// A readable, self-contained log of one timer's events: each line names
    /// the timer, the other timer involved in a switch, and the reason.
    pub fn event_log(&self, task_id: &str) -> Result<Vec<LogEntry>, TimerError> {
        let events = self.db.events(task_id)?;
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let name = self
            .label_of(task_id)?
            .unwrap_or_else(|| "Unknown timer".to_owned());
        let continues = match self
            .db
            .task(task_id)?
            .and_then(|task| task.continues_task_id)
        {
            Some(source_id) => self.continuation(&source_id)?,
            None => None,
        };
        // Other timers' names are looked up once per timer, not per event.
        let mut related_names: HashMap<String, Option<String>> = HashMap::new();
        let intervals = self.db.time_verifications()?;
        let mut entries = Vec::with_capacity(events.len());
        for event in &events {
            let related = match &event.related_task_id {
                Some(id) => match related_names.get(id) {
                    Some(name) => name.clone(),
                    None => {
                        let name = self.label_of(id)?;
                        related_names.insert(id.clone(), name.clone());
                        name
                    }
                },
                None => None,
            };
            let mut entry = event_log::entry(event, &name, related.as_deref(), continues.as_ref());
            entry.elapsed_ms = (entry.elapsed_ms
                - crate::verification::excluded_before(&intervals, task_id, event.elapsed_ms))
            .max(0);
            entries.push(entry);
        }
        for interval in intervals
            .iter()
            .filter(|interval| interval.task_id == task_id)
        {
            let end = interval
                .ended_at
                .map(|at| {
                    at.with_timezone(&chrono::Local)
                        .format("%b %d, %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_else(|| "still running".into());
            entries.push(LogEntry {
                occurred_at: interval.ended_at.unwrap_or(interval.started_at),
                elapsed_ms: interval
                    .elapsed_end_ms
                    .map(|raw| {
                        (raw - crate::verification::excluded_before(&intervals, task_id, raw))
                            .max(0)
                    })
                    .unwrap_or_else(|| {
                        self.timer(task_id)
                            .map_or(interval.elapsed_start_ms, |timer| timer.elapsed_ms)
                    }),
                text: format!(
                    "{} time for “{}” from {} to {} — Hubstaff observation failed: {}. {}",
                    interval.state.label(),
                    name,
                    interval
                        .started_at
                        .with_timezone(&chrono::Local)
                        .format("%b %d, %H:%M:%S"),
                    end,
                    interval.reason,
                    if interval.evidence.is_empty() {
                        "Counted locally; awaiting Hubstaff audit evidence."
                    } else {
                        &interval.evidence
                    },
                ),
            });
        }
        entries.sort_by_key(|entry| entry.occurred_at);
        Ok(entries)
    }

    /// Current display name of a timer in this session or in history.
    fn label_of(&self, task_id: &str) -> Result<Option<String>, TimerError> {
        if let Some(timer) = self.session.timer(task_id) {
            return Ok(Some(timer.label()));
        }
        Ok(self.db.task(task_id)?.map(|task| task.label()))
    }

    /// The earlier timer a timer continues, for the event log.
    fn continuation(&self, source_id: &str) -> Result<Option<Continuation>, TimerError> {
        let Some(source) = self.db.task(source_id)? else {
            return Ok(None);
        };
        let session_started_at = self
            .db
            .session(&source.session_id)?
            .map(|session| session.started_at);
        Ok(Some(Continuation {
            name: source.label(),
            session_started_at,
        }))
    }

    /// Recompute each current timer's prior time, e.g. after history changed.
    fn refresh_priors(&mut self) -> Result<(), TimerError> {
        for index in 0..self.session.timers.len() {
            let timer = &self.session.timers[index];
            let total = self.db.series_total(&timer.series_id)?;
            let own = if timer.is_persisted() {
                self.db.task(&timer.id)?.map_or(0, |task| task.elapsed_ms)
            } else {
                0
            };
            let stored_here = i64::from(timer.is_persisted());
            self.session.timers[index].prior = SeriesTotal {
                total_ms: (total.total_ms - own).max(0),
                sessions: (total.sessions - stored_here).max(0),
            };
        }
        Ok(())
    }

    /// Update name and notes. Works for unstarted timers (kept in memory until their first start),
    /// stored timers of the current session, and history entries.
    pub fn update_name_notes(
        &mut self,
        task_id: &str,
        name: &str,
        notes: &str,
    ) -> Result<(), TimerError> {
        let stored = self.session.timer(task_id).is_none_or(Timer::is_persisted);
        if stored {
            self.db.update_name_notes(task_id, name, notes)?;
        }
        self.sync_timer_details(task_id, name, notes);
        Ok(())
    }

    fn sync_timer_details(&mut self, task_id: &str, name: &str, notes: &str) {
        if let Some(timer) = self.session.timers.iter_mut().find(|t| t.id == task_id) {
            timer.name = name.to_owned();
            timer.notes = notes.to_owned();
        }
    }

    /// Split a recorded timer into its own saved session.
    pub fn move_timer_to_own_session(&mut self, id: &str) -> Result<String, TimerError> {
        let destination = Uuid::new_v4().to_string();
        self.db.split_timer_session(id, &destination)?;
        self.session.timers.retain(|timer| timer.id != id);
        Ok(destination)
    }

    /// Delete a saved task and its event timeline. Timers in the current
    /// session are protected.
    pub fn delete_history_task(&mut self, task_id: &str) -> Result<(), TimerError> {
        if self.session.contains(task_id) {
            return Err(TimerError::CannotDeleteActiveTask);
        }
        let Some(task) = self.db.task(task_id)? else {
            return Err(AppError::NotFound(format!("task {task_id}")).into());
        };
        if task.state == TaskState::Running {
            return Err(TimerError::CannotDeleteActiveTask);
        }
        self.db.delete_task(task_id)?;
        // The deleted timer may have held time for work continued here.
        self.refresh_priors()?;
        Ok(())
    }

    /// Save checkpoints together so one failed write cannot advance only some timers.
    fn advance(&mut self, now: DateTime<Utc>, mono_ms: u64) -> Result<bool, TimerError> {
        let mono_delta = mono_ms.saturating_sub(self.last_mono_ms);
        let wall_delta = now.timestamp_millis().saturating_sub(self.last_wall_ms);
        let bounded_mono = mono_delta.min(i64::MAX as u64) as i64;
        let running: Vec<_> = self
            .session
            .timers
            .iter()
            .filter(|timer| timer.state == TimerState::Running)
            .map(|timer| {
                (
                    timer.id.as_str(),
                    timer.raw_elapsed_ms().saturating_add(bounded_mono),
                )
            })
            .collect();
        let sleep_detected =
            !running.is_empty() && wall_delta > bounded_mono.saturating_add(SLEEP_GAP_MS);
        if !running.is_empty() && (sleep_detected || mono_delta > 0) {
            let transition = sleep_detected.then_some((
                EventKind::SleepPause,
                Some("System suspend or a long clock gap was detected; review before resuming."),
            ));
            self.db.save_running_batch(&running, now, transition)?;
            for timer in &mut self.session.timers {
                if timer.state == TimerState::Running {
                    timer.elapsed_ms =
                        timer.raw_elapsed_ms().saturating_add(bounded_mono) - timer.excluded_ms;
                    if sleep_detected {
                        timer.state = TimerState::Paused;
                    }
                }
            }
        }
        if sleep_detected {
            self.notice = Some(
                "Paused after the computer slept or its clock jumped; that time was not counted."
                    .to_owned(),
            );
        }
        self.sync_clock(now, mono_ms);
        Ok(sleep_detected)
    }

    /// Anchor time measurement at this instant.
    fn sync_clock(&mut self, now: DateTime<Utc>, mono_ms: u64) {
        self.last_mono_ms = mono_ms;
        self.last_wall_ms = now.timestamp_millis();
    }
}

fn current_session_from_handoff(handoff: &PortableHandoff) -> CurrentSession {
    let timers = handoff
        .timers
        .iter()
        .map(|timer| Timer {
            id: timer.id.clone(),
            number: timer.position,
            name: timer.name.clone(),
            notes: timer.notes.clone(),
            state: match timer.state {
                HandoffTimerState::Unstarted => TimerState::Unstarted,
                HandoffTimerState::Paused => TimerState::Paused,
            },
            elapsed_ms: timer.elapsed_ms,
            excluded_ms: timer.excluded_ms,
            series_id: timer.series_id.clone(),
            continues_task_id: timer.continues_task_id.clone(),
            prior: SeriesTotal {
                total_ms: timer.prior_total_ms,
                sessions: timer.prior_sessions,
            },
        })
        .collect::<Vec<_>>();
    let next_number = timers.iter().map(|timer| timer.number).max().unwrap_or(0) + 1;
    CurrentSession {
        id: handoff.session_id.clone(),
        persisted: handoff.persisted,
        parallel: handoff.parallel,
        timers,
        next_number,
    }
}

impl Drop for TimerEngine {
    /// Fallback when the engine is dropped without a window-close request:
    /// close the session at the last checkpoint, never counting the time since.
    fn drop(&mut self) {
        if self.sync_enabled {
            let needs_checkpoint = self.running_timers().next().is_some()
                || (self.db.local_handoff().ok().flatten().is_none()
                    && !self.session.is_pristine());
            if needs_checkpoint {
                let now =
                    DateTime::from_timestamp_millis(self.last_wall_ms).unwrap_or_else(Utc::now);
                let mono = self.last_mono_ms;
                if let Err(error) = self.pause_for_handoff(now, mono) {
                    eprintln!("lbx-timer: could not save sync handoff: {error}");
                }
            }
        } else if self.session.persisted {
            let now = DateTime::from_timestamp_millis(self.last_wall_ms).unwrap_or_else(Utc::now);
            let mono = self.last_mono_ms;
            if let Err(error) = self.pause_for_close(now, mono) {
                eprintln!("lbx-timer: could not save close pause: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::EventCause;
    use chrono::TimeZone;
    use std::fs;

    fn test_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("lbx-timer-{name}-{}", Uuid::new_v4()))
    }

    fn at(ms: i64) -> DateTime<Utc> {
        Utc.timestamp_millis_opt(ms)
            .single()
            .expect("valid timestamp")
    }

    fn cleanup(path: &std::path::Path) {
        let _ = fs::remove_file(path);
        let _ = fs::remove_file(format!("{}.lock", path.display()));
        let _ = fs::remove_file(format!("{}-wal", path.display()));
        let _ = fs::remove_file(format!("{}-shm", path.display()));
    }

    fn kinds(engine: &TimerEngine, id: &str) -> Vec<EventKind> {
        engine
            .events(id)
            .unwrap()
            .iter()
            .map(|event| event.kind)
            .collect()
    }

    fn first_timer(engine: &TimerEngine) -> String {
        engine.timers()[0].id.clone()
    }

    #[test]
    fn closing_skips_only_a_pristine_synced_session_and_preserves_other_checkpoints() {
        let empty_path = test_path("empty-sync-close");
        {
            let mut engine =
                TimerEngine::boot_synced(AppData::open(&empty_path).unwrap(), at(0), 0).unwrap();
            assert!(engine
                .pause_for_close_handoff(at(1_000), 1_000)
                .unwrap()
                .is_none());
            assert!(engine.local_handoff().unwrap().is_none());
        }
        let empty_db = AppData::open(&empty_path).unwrap();
        assert!(empty_db.local_handoff().unwrap().is_none());
        drop(empty_db);
        let reopened =
            TimerEngine::boot_synced(AppData::open(&empty_path).unwrap(), at(2_000), 2_000)
                .unwrap();
        assert!(!reopened.session().persisted);
        assert_eq!(reopened.timers().len(), 1);
        assert_eq!(reopened.timers()[0].state, TimerState::Unstarted);
        drop(reopened);
        cleanup(&empty_path);

        let draft_path = test_path("draft-sync-close");
        let draft_id;
        {
            let mut engine =
                TimerEngine::boot_synced(AppData::open(&draft_path).unwrap(), at(0), 0).unwrap();
            draft_id = first_timer(&engine);
            engine
                .update_name_notes(&draft_id, "Draft", "Keep this unstarted edit")
                .unwrap();
            assert!(engine
                .pause_for_close_handoff(at(1_000), 1_000)
                .unwrap()
                .is_some());
            let (handoff, _) = engine.local_handoff().unwrap().unwrap();
            assert_eq!(handoff.timers[0].name, "Draft");
            assert_eq!(handoff.timers[0].notes, "Keep this unstarted edit");
        }
        let reopened =
            TimerEngine::boot_synced(AppData::open(&draft_path).unwrap(), at(2_000), 2_000)
                .unwrap();
        assert_eq!(reopened.timer(&draft_id).unwrap().name, "Draft");
        assert_eq!(
            reopened.timer(&draft_id).unwrap().notes,
            "Keep this unstarted edit"
        );
        drop(reopened);
        cleanup(&draft_path);

        let recorded_path = test_path("recorded-sync-close");
        let recorded_id;
        let recorded_session;
        {
            let mut engine =
                TimerEngine::boot_synced(AppData::open(&recorded_path).unwrap(), at(0), 0).unwrap();
            recorded_id = first_timer(&engine);
            recorded_session = engine.session().id.clone();
            engine.start(&recorded_id, at(0), 0).unwrap();
            engine.tick(at(5_000), 5_000).unwrap();
            assert!(engine
                .pause_for_close_handoff(at(5_000), 5_000)
                .unwrap()
                .is_some());
        }
        let reopened =
            TimerEngine::boot_synced(AppData::open(&recorded_path).unwrap(), at(6_000), 6_000)
                .unwrap();
        assert_eq!(reopened.session().id, recorded_session);
        assert_eq!(reopened.timer(&recorded_id).unwrap().elapsed_ms, 5_000);
        assert_eq!(
            reopened.timer(&recorded_id).unwrap().state,
            TimerState::Paused
        );
        drop(reopened);
        cleanup(&recorded_path);
    }

    #[test]
    fn local_clean_close_restores_recorded_session_paused_without_counting_gap() {
        let path = test_path("local-close-restore-recorded");
        let session_id;
        let timer_id;
        {
            let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
            session_id = engine.session().id.clone();
            timer_id = first_timer(&engine);
            engine.start(&timer_id, at(0), 0).unwrap();
            engine.tick(at(5_000), 5_000).unwrap();
            engine.pause_for_close(at(5_000), 5_000).unwrap();
            assert_eq!(engine.session().id, session_id);
            assert_eq!(engine.timer(&timer_id).unwrap().state, TimerState::Paused);
        }

        let reopened = TimerEngine::boot(AppData::open(&path).unwrap(), at(60_000), 0).unwrap();
        assert_eq!(reopened.session().id, session_id);
        assert_eq!(reopened.timer(&timer_id).unwrap().elapsed_ms, 5_000);
        assert_eq!(reopened.timer(&timer_id).unwrap().state, TimerState::Paused);
        assert_eq!(
            kinds(&reopened, &timer_id),
            vec![EventKind::Start, EventKind::ClosePause]
        );
        let summary = reopened
            .session_history()
            .unwrap()
            .into_iter()
            .find(|summary| summary.session.id == session_id)
            .unwrap();
        assert_eq!(summary.session.ended_at, None);
        assert_eq!(summary.total_ms(), 5_000);
        drop(reopened);
        cleanup(&path);
    }

    #[test]
    fn local_clean_close_preserves_unstarted_edits_and_added_timers_without_history_rows() {
        let path = test_path("local-close-restore-draft");
        let session_id;
        let edited_id;
        let added_id;
        {
            let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
            session_id = engine.session().id.clone();
            edited_id = first_timer(&engine);
            engine
                .update_name_notes(&edited_id, "Draft", "Keep this local note")
                .unwrap();
            added_id = engine.add_timer().unwrap();
            engine
                .update_name_notes(&added_id, "Another draft", "Keep this too")
                .unwrap();
            assert!(!engine.db.has_sync_state().unwrap());
            engine.pause_for_close(at(1_000), 1_000).unwrap();
        }

        let reopened = TimerEngine::boot(AppData::open(&path).unwrap(), at(60_000), 0).unwrap();
        assert_eq!(reopened.session().id, session_id);
        assert_eq!(reopened.timers().len(), 2);
        assert_eq!(reopened.timer(&edited_id).unwrap().name, "Draft");
        assert_eq!(
            reopened.timer(&edited_id).unwrap().notes,
            "Keep this local note"
        );
        assert_eq!(reopened.timer(&added_id).unwrap().name, "Another draft");
        assert_eq!(reopened.timer(&added_id).unwrap().notes, "Keep this too");
        assert!(reopened
            .timers()
            .iter()
            .all(|timer| timer.state == TimerState::Unstarted));
        assert!(!reopened.session().persisted);
        assert!(reopened.session_history().unwrap().is_empty());
        assert!(reopened.history().unwrap().is_empty());
        assert!(!reopened.db.has_sync_state().unwrap());
        drop(reopened);
        cleanup(&path);
    }

    #[test]
    fn local_checkpoint_is_restored_when_sync_is_enabled_on_reopen() {
        let path = test_path("local-checkpoint-sync-activation");
        let session_id;
        let timer_id;
        {
            let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
            session_id = engine.session().id.clone();
            timer_id = first_timer(&engine);
            engine.start(&timer_id, at(0), 0).unwrap();
            engine.tick(at(2_000), 2_000).unwrap();
            engine.pause_for_close(at(2_000), 2_000).unwrap();
        }

        let restored =
            TimerEngine::boot_synced(AppData::open(&path).unwrap(), at(90_000), 0).unwrap();
        assert!(restored.sync_enabled());
        assert!(restored.restored_from_checkpoint());
        assert_eq!(restored.session().id, session_id);
        assert_eq!(restored.timer(&timer_id).unwrap().elapsed_ms, 2_000);
        assert_eq!(restored.timer(&timer_id).unwrap().state, TimerState::Paused);
        drop(restored);
        cleanup(&path);
    }

    #[test]
    fn pause_resume_excludes_paused_time() {
        let path = test_path("pause-resume");
        let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
        let id = first_timer(&engine);
        engine.start(&id, at(0), 0).unwrap();
        engine.tick(at(5_000), 5_000).unwrap();
        engine.pause(at(5_000), 5_000).unwrap();
        engine.start(&id, at(15_000), 15_000).unwrap();
        engine.tick(at(17_000), 17_000).unwrap();
        engine.end_session(at(17_000), 17_000).unwrap();
        let task = engine.task(&id).unwrap().unwrap();
        assert_eq!(task.elapsed_ms, 7_000);
        assert_eq!(task.state, TaskState::Completed);
        assert_eq!(
            kinds(&engine, &id),
            vec![
                EventKind::Start,
                EventKind::Pause,
                EventKind::Resume,
                EventKind::Stop
            ]
        );
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn sleep_gap_pauses_without_counting_the_gap() {
        let path = test_path("sleep");
        let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
        let id = first_timer(&engine);
        engine.start(&id, at(0), 0).unwrap();
        engine.tick(at(2_000), 2_000).unwrap();
        engine.tick(at(60_000), 3_000).unwrap();
        let timer = engine.timer(&id).unwrap();
        assert_eq!(timer.state, TimerState::Paused);
        assert_eq!(timer.elapsed_ms, 3_000);
        assert!(engine.running().is_none());
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn clean_close_reopens_the_same_session_paused_until_end_session() {
        let path = test_path("manual-start");
        let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
        assert_eq!(engine.timers().len(), 1);
        assert_eq!(engine.timers()[0].state, TimerState::Unstarted);
        assert!(engine.history().unwrap().is_empty());
        let first_session = engine.session().id.clone();

        let id = first_timer(&engine);
        engine.start(&id, at(0), 0).unwrap();
        engine.pause_for_close(at(5_000), 5_000).unwrap();
        drop(engine);

        let reopened = TimerEngine::boot(AppData::open(&path).unwrap(), at(60_000), 0).unwrap();
        assert_eq!(reopened.session().id, first_session);
        assert_eq!(reopened.timers().len(), 1);
        assert_eq!(reopened.timers()[0].state, TimerState::Paused);
        assert_eq!(reopened.timers()[0].id, id);
        let previous = reopened.task(&id).unwrap().unwrap();
        assert_eq!(previous.state, TaskState::Paused);
        assert_eq!(previous.elapsed_ms, 5_000);
        assert_eq!(
            kinds(&reopened, &id),
            vec![EventKind::Start, EventKind::ClosePause]
        );
        let history = reopened.session_history().unwrap();
        assert_eq!(history.len(), 1);
        let session = &history[0].session;
        assert_eq!(session.id, first_session);
        assert_eq!(session.end_reason, None);
        assert_eq!(session.ended_at, None);
        drop(reopened);

        let mut reopened = TimerEngine::boot(AppData::open(&path).unwrap(), at(61_000), 0).unwrap();
        reopened.end_session(at(61_000), 0).unwrap();
        assert_ne!(reopened.session().id, first_session);
        drop(reopened);

        let after_end = TimerEngine::boot(AppData::open(&path).unwrap(), at(62_000), 0).unwrap();
        assert_ne!(after_end.session().id, first_session);
        assert_eq!(after_end.timers()[0].state, TimerState::Unstarted);
        let ended = after_end
            .session_history()
            .unwrap()
            .into_iter()
            .find(|summary| summary.session.id == first_session)
            .unwrap();
        assert_eq!(ended.session.end_reason, Some(SessionEnd::User));
        assert_eq!(ended.session.ended_at, Some(at(61_000)));
        drop(after_end);
        cleanup(&path);
    }

    #[test]
    fn running_task_recovery_does_not_count_the_crash_gap() {
        let path = test_path("recovery");
        let id;
        {
            let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
            id = first_timer(&engine);
            engine.start(&id, at(0), 0).unwrap();
            engine.tick(at(3_000), 3_000).unwrap();
            // Simulate a crash: skip the close-on-drop so nothing more is
            // written, then release the database lock.
            engine.session.persisted = false;
            drop(engine);
        }
        let engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(20_000), 20_000).unwrap();
        assert!(engine.running().is_none());
        let recovered = engine.task(&id).unwrap().unwrap();
        assert_eq!(recovered.elapsed_ms, 3_000);
        assert_eq!(recovered.state, TaskState::Paused);
        assert_eq!(
            kinds(&engine, &id),
            vec![EventKind::Start, EventKind::RecoveryPause]
        );
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn starting_a_timer_pauses_the_running_one_like_a_radio_group() {
        let path = test_path("radio");
        let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
        let a = first_timer(&engine);
        let b = engine.add_timer().unwrap();
        assert_eq!(engine.timer(&b).unwrap().state, TimerState::Unstarted);

        engine.start(&a, at(0), 0).unwrap();
        engine.tick(at(5_000), 5_000).unwrap();
        engine.start(&b, at(5_000), 5_000).unwrap();
        assert_eq!(engine.timer(&a).unwrap().state, TimerState::Paused);
        assert_eq!(engine.running().unwrap().id, b);
        engine.tick(at(8_000), 8_000).unwrap();
        engine.start(&a, at(8_000), 8_000).unwrap();
        engine.tick(at(10_000), 10_000).unwrap();
        assert_eq!(engine.session().total_ms(), 10_000);

        let session_id = engine.end_session(at(10_000), 10_000).unwrap().unwrap();
        let a_task = engine.task(&a).unwrap().unwrap();
        let b_task = engine.task(&b).unwrap().unwrap();
        assert_eq!((a_task.elapsed_ms, b_task.elapsed_ms), (7_000, 3_000));
        assert_eq!(a_task.state, TaskState::Completed);
        assert_eq!(b_task.state, TaskState::Completed);

        let a_events = engine.events(&a).unwrap();
        assert_eq!(
            a_events
                .iter()
                .map(|e| (e.kind, e.cause))
                .collect::<Vec<_>>(),
            vec![
                (EventKind::Start, None),
                (EventKind::Pause, Some(EventCause::Switch)),
                (EventKind::Resume, Some(EventCause::Switch)),
                (EventKind::Stop, Some(EventCause::EndSession)),
            ]
        );
        let b_events = engine.events(&b).unwrap();
        assert_eq!(b_events[0].cause, Some(EventCause::Switch));
        // The handover shares one timestamp: no gap and no overlap.
        assert_eq!(a_events[1].occurred_at, b_events[0].occurred_at);
        assert_eq!(b_events[1].occurred_at, a_events[2].occurred_at);

        let history = engine.session_history().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].total_ms(), 10_000);
        assert_eq!(
            history[0]
                .tasks
                .iter()
                .map(|t| t.id.clone())
                .collect::<Vec<_>>(),
            vec![a.clone(), b.clone()]
        );
        let segments = engine.session_segments(&session_id).unwrap();
        assert_eq!(
            segments
                .iter()
                .map(|s| (s.task_id.clone(), s.duration_ms))
                .collect::<Vec<_>>(),
            vec![(a.clone(), 5_000), (b.clone(), 3_000), (a, 2_000)]
        );

        // A fresh session with one unstarted timer follows.
        assert_ne!(engine.session().id, session_id);
        assert_eq!(engine.timers().len(), 1);
        assert_eq!(engine.timers()[0].state, TimerState::Unstarted);
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn adding_and_removing_timers_never_touches_the_running_timer() {
        let path = test_path("add-remove");
        let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
        let a = first_timer(&engine);
        assert!(matches!(
            engine.remove_timer(&a),
            Err(TimerError::LastTimer)
        ));
        engine.start(&a, at(0), 0).unwrap();
        let b = engine.add_timer().unwrap();
        assert_eq!(engine.running().unwrap().id, a);
        assert_eq!(engine.timer(&b).unwrap().label(), "Timer 2");
        assert!(matches!(
            engine.remove_timer(&a),
            Err(TimerError::TimerHasTime)
        ));
        engine.remove_timer(&b).unwrap();
        assert_eq!(engine.timers().len(), 1);
        assert_eq!(engine.running().unwrap().id, a);
        for _ in 1..MAX_TIMERS {
            engine.add_timer().unwrap();
        }
        assert!(matches!(engine.add_timer(), Err(TimerError::TooManyTimers)));
        // Numbers are not reused within a session.
        assert_eq!(engine.timers()[1].number, 3);
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn unstarted_timers_keep_details_in_memory_until_first_start() {
        let path = test_path("drafts");
        let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
        let a = first_timer(&engine);
        engine.update_name_notes(&a, "Review", "queue 7").unwrap();
        assert!(engine.history().unwrap().is_empty());
        assert_eq!(engine.timer(&a).unwrap().label(), "Review");
        engine.start(&a, at(0), 0).unwrap();
        let task = engine.task(&a).unwrap().unwrap();
        assert_eq!(
            (task.name.as_str(), task.notes.as_str()),
            ("Review", "queue 7")
        );
        assert_eq!(task.position, 1);
        assert_eq!(
            Some(task.session_id.as_str()),
            Some(engine.session().id.as_str())
        );
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn starting_the_running_timer_again_records_nothing() {
        let path = test_path("double-click");
        let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
        let a = first_timer(&engine);
        engine.start(&a, at(0), 0).unwrap();
        engine.start(&a, at(1_000), 1_000).unwrap();
        assert_eq!(kinds(&engine, &a), vec![EventKind::Start]);
        drop(engine);
        cleanup(&path);
    }

    /// Randomized switch sequences: the sum of segments must equal each
    /// timer's total, and the timer totals must add up to the session total.
    #[test]
    fn breakdown_always_reconciles_with_totals() {
        for seed in 1..=60u64 {
            let path = test_path(&format!("reconcile-{seed}"));
            let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
            let mut state = seed;
            let mut next = move |bound: u64| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (state >> 33) % bound
            };
            let mut clock = 0i64;
            for _ in 0..40 {
                clock += 1 + next(4_000) as i64;
                let (now, mono) = (at(clock), clock as u64);
                match next(6) {
                    0 if engine.timers().len() < MAX_TIMERS => {
                        engine.add_timer().unwrap();
                    }
                    1 => engine.pause(now, mono).unwrap(),
                    2 => engine.tick(now, mono).unwrap(),
                    _ => {
                        let pick = next(engine.timers().len() as u64) as usize;
                        let id = engine.timers()[pick].id.clone();
                        engine.start(&id, now, mono).unwrap();
                    }
                }
            }
            // Bring the running timer up to date before reading totals.
            engine.tick(at(clock), clock as u64).unwrap();
            let session_total = engine.session().total_ms();
            let was_running = engine.running().is_some();
            let Some(session_id) = engine
                .end_session(at(clock + 1_000), (clock + 1_000) as u64)
                .unwrap()
            else {
                drop(engine);
                cleanup(&path);
                continue;
            };
            let segments = engine.session_segments(&session_id).unwrap();
            let totals = breakdown::totals_by_task(&segments);
            let history = engine.session_history().unwrap();
            let summary = history.iter().find(|s| s.id() == session_id).unwrap();
            for task in &summary.tasks {
                assert_eq!(
                    totals.get(&task.id).copied().unwrap_or(0),
                    task.elapsed_ms,
                    "seed {seed}: segments disagree with task total"
                );
            }
            assert_eq!(
                summary.total_ms(),
                session_total + 1_000 * i64::from(was_running),
                "seed {seed}"
            );
            assert_eq!(
                segments.iter().map(|s| s.duration_ms).sum::<i64>(),
                summary.total_ms(),
                "seed {seed}"
            );
            drop(engine);
            cleanup(&path);
        }
    }

    /// Record a finished session: "Review" 5 s, "Email" 3 s. Returns
    /// (session id, review id, email id).
    fn finished_session(engine: &mut TimerEngine, start: i64) -> (String, String, String) {
        let review = first_timer(engine);
        let email = engine.add_timer().unwrap();
        engine
            .update_name_notes(&review, "Review", "queue 7")
            .unwrap();
        engine.start(&review, at(start), start as u64).unwrap();
        engine
            .tick(at(start + 5_000), (start + 5_000) as u64)
            .unwrap();
        engine
            .start(&email, at(start + 5_000), (start + 5_000) as u64)
            .unwrap();
        engine
            .tick(at(start + 8_000), (start + 8_000) as u64)
            .unwrap();
        let session = engine
            .end_session(at(start + 8_000), (start + 8_000) as u64)
            .unwrap()
            .unwrap();
        (session, review, email)
    }

    #[test]
    fn loading_a_session_continues_its_timers_with_running_totals() {
        let path = test_path("load");
        let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
        let (first, review, email) = finished_session(&mut engine, 0);

        let ids = engine
            .load_session(&first, LoadMode::AddToCurrent, at(100_000), 100_000)
            .unwrap();
        // The untouched placeholder was replaced by the two loaded timers.
        assert_eq!(engine.timers().len(), 2);
        let loaded = engine.timer(&ids[0]).unwrap().clone();
        assert_eq!(loaded.label(), "Review");
        assert_eq!(loaded.notes, "queue 7");
        assert_eq!(loaded.number, 1);
        assert_eq!(loaded.continues_task_id.as_deref(), Some(review.as_str()));
        assert_eq!(
            loaded.prior,
            SeriesTotal {
                total_ms: 5_000,
                sessions: 1
            }
        );
        assert!(loaded.is_continued());
        // An unnamed original keeps its visible name.
        assert_eq!(engine.timer(&ids[1]).unwrap().label(), "Timer 2");
        assert!(engine.history().unwrap().len() == 2, "loading stored rows");

        engine.start(&ids[0], at(100_000), 100_000).unwrap();
        engine.tick(at(102_000), 102_000).unwrap();
        let running = engine.timer(&ids[0]).unwrap();
        assert_eq!(running.elapsed_ms, 2_000);
        assert_eq!(running.total_ms(), 7_000);
        assert_eq!(running.total_sessions(), 2);
        let second = engine.end_session(at(102_000), 102_000).unwrap().unwrap();

        let stored = engine.task(&ids[0]).unwrap().unwrap();
        let original = engine.task(&review).unwrap().unwrap();
        assert_eq!(stored.series_id, original.series_id);
        assert_eq!(stored.continues_task_id.as_deref(), Some(review.as_str()));
        let totals = engine.series_totals().unwrap();
        assert_eq!(
            totals[&original.series_id],
            SeriesTotal {
                total_ms: 7_000,
                sessions: 2
            }
        );
        // Email was loaded but never run, so nothing was stored for it.
        assert_eq!(
            totals[&engine.task(&email).unwrap().unwrap().series_id].sessions,
            1
        );

        let history = engine.session_history().unwrap();
        let newer = history.iter().find(|s| s.id() == second).unwrap();
        let older = history.iter().find(|s| s.id() == first).unwrap();
        assert_eq!(newer.continues_sessions, vec![first.clone()]);
        assert_eq!(older.continued_by_sessions, vec![second.clone()]);
        assert!(older.continues_sessions.is_empty());
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn loading_respects_the_current_session_and_rejects_without_changes() {
        let path = test_path("load-modes");
        let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
        let (first, _, _) = finished_session(&mut engine, 0);

        // The current session already has time: add to it...
        let own = first_timer(&engine);
        engine.start(&own, at(50_000), 50_000).unwrap();
        let current = engine.session().id.clone();
        let added = engine
            .load_session(&first, LoadMode::AddToCurrent, at(51_000), 51_000)
            .unwrap();
        assert_eq!(engine.session().id, current);
        assert_eq!(engine.timers().len(), 3);
        assert_eq!(
            engine.running().unwrap().id,
            own,
            "loading touched the running timer"
        );
        assert!(added.iter().all(|id| engine.timer(id).unwrap().number > 1));

        // ...loading it again adds nothing...
        assert!(matches!(
            engine.load_session(&first, LoadMode::AddToCurrent, at(52_000), 52_000),
            Err(TimerError::AlreadyLoaded)
        ));
        assert!(matches!(
            engine.load_session(&current, LoadMode::AddToCurrent, at(52_000), 52_000),
            Err(TimerError::CannotLoadCurrentSession)
        ));

        // ...or end the current session first.
        let ids = engine
            .load_session(&first, LoadMode::EndCurrentFirst, at(53_000), 53_000)
            .unwrap();
        assert_ne!(engine.session().id, current);
        assert_eq!(engine.timers().len(), 2);
        assert!(engine.running().is_none());
        assert_eq!(engine.timers()[0].id, ids[0]);
        let ended = engine.session_history().unwrap();
        assert!(ended
            .iter()
            .any(|s| s.id() == current && s.session.ended_at.is_some()));

        // Too many timers: rejected before anything changes. Named timers
        // are not placeholders, so none of them would be replaced.
        for n in 0..(MAX_TIMERS - 2) {
            let id = engine.add_timer().unwrap();
            engine
                .update_name_notes(&id, &format!("Extra {n}"), "")
                .unwrap();
        }
        assert_eq!(engine.timers().len(), MAX_TIMERS);
        let before: Vec<String> = engine.timers().iter().map(|t| t.id.clone()).collect();
        let result = engine.load_session(&current, LoadMode::AddToCurrent, at(54_000), 54_000);
        assert!(
            matches!(result, Err(TimerError::TooManyTimers)),
            "{result:?}"
        );
        let after: Vec<String> = engine.timers().iter().map(|t| t.id.clone()).collect();
        assert_eq!(before, after);
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn deleting_the_continued_timer_keeps_the_continuation_working() {
        let path = test_path("load-delete");
        let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
        let (first, review, _) = finished_session(&mut engine, 0);
        let ids = engine
            .load_session(&first, LoadMode::AddToCurrent, at(20_000), 20_000)
            .unwrap();
        engine.delete_history_task(&review).unwrap();
        let loaded = engine.timer(&ids[0]).unwrap();
        assert_eq!(loaded.prior, SeriesTotal::default(), "stale prior time");
        engine.start(&ids[0], at(20_000), 20_000).unwrap();
        let stored = engine.task(&ids[0]).unwrap().unwrap();
        assert_eq!(
            stored.continues_task_id, None,
            "link to a deleted timer kept"
        );
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn the_event_log_names_both_timers_of_a_switch() {
        let path = test_path("log");
        let mut engine = TimerEngine::boot(AppData::open(&path).unwrap(), at(0), 0).unwrap();
        let (first, review, email) = finished_session(&mut engine, 0);
        let log = |engine: &TimerEngine, id: &str| -> Vec<String> {
            engine
                .event_log(id)
                .unwrap()
                .into_iter()
                .map(|e| e.text)
                .collect()
        };
        assert_eq!(
            log(&engine, &review),
            [
                "Started “Review” — Triggered manually in LBX.",
                "Paused “Review” — switched to “Timer 2”; Triggered manually in LBX.",
                "Stopped “Review” — the session was ended manually in LBX",
            ]
        );
        assert_eq!(
            log(&engine, &email),
            [
                "Started “Timer 2” — switched from “Review”; Triggered manually in LBX.",
                "Stopped “Timer 2” — the session was ended manually in LBX",
            ]
        );
        let ids = engine
            .load_session(&first, LoadMode::AddToCurrent, at(20_000), 20_000)
            .unwrap();
        engine.start(&ids[0], at(20_000), 20_000).unwrap();
        let line = &log(&engine, &ids[0])[0];
        assert!(
            line.starts_with("Started “Review” — continues “Review” from the "),
            "{line}"
        );
        assert!(
            engine.event_log(&ids[1]).unwrap().is_empty(),
            "unstarted timer has events"
        );
        drop(engine);
        cleanup(&path);
    }
}
