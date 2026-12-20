use crate::sync::PortableHandoff;
use crate::verification::{TimeVerification, VerificationResult, VerificationState};
use chrono::{DateTime, SecondsFormat, Utc};
use fs2::FileExt;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{create_dir_all, File, OpenOptions};
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

/// The current database layout. Supported earlier releases (starting at 5)
/// migrate transactionally; unknown future/experimental layouts are refused.
pub const SCHEMA_VERSION: i64 = 12;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database is already in use: {0}")]
    AlreadyRunning(PathBuf),
    /// A value read from the database is not one this build writes.
    #[error("invalid stored value: {0}")]
    Corrupt(String),
    #[error("invalid stored timestamp: {0}")]
    InvalidTimestamp(String),
    #[error("sync history conflict: {0}")]
    SyncConflict(String),
    #[error("invalid portable history: {0}")]
    InvalidPortableHistory(String),
    /// The requested change does not fit the current state, e.g. pausing a
    /// timer that is not running.
    #[error("{0}")]
    InvalidTransition(String),
    #[error("no such {0}")]
    NotFound(String),
    #[error(
        "unsupported database schema version {found} (this build uses version {expected}). \
         The file was not changed; move it aside to start fresh."
    )]
    UnsupportedSchema {
        path: PathBuf,
        found: i64,
        expected: i64,
    },
}

/// Define a fieldless enum stored as text: each variant's string is written
/// once and drives `as_str`, parsing, and the schema's `CHECK` constraint.
macro_rules! stored_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $($(#[$variant_meta:meta])* $variant:ident => $text:literal,)+
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($(#[$variant_meta])* $variant,)+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }

            fn parse(value: &str) -> Result<Self, AppError> {
                match value {
                    $($text => Ok(Self::$variant),)+
                    _ => Err(AppError::Corrupt(format!(
                        "{} {value:?}",
                        stringify!($name)
                    ))),
                }
            }

            /// `'a', 'b', …` for an SQL `IN (…)` list.
            fn sql_values() -> String {
                Self::ALL
                    .iter()
                    .map(|value| format!("'{}'", value.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
    };
}

stored_enum! {
    pub enum TaskState {
        Running => "running",
        Paused => "paused",
        Completed => "completed",
    }
}

stored_enum! {
    pub enum EventKind {
        Start => "start",
        Pause => "pause",
        Resume => "resume",
        Stop => "stop",
        SleepPause => "sleep_pause",
        RecoveryPause => "recovery_pause",
        ClosePause => "close_pause",
    }
}

impl EventKind {
    /// Whether this event begins an interval in which the timer counts time.
    pub fn opens_interval(self) -> bool {
        matches!(self, Self::Start | Self::Resume)
    }
}

stored_enum! {
    /// Why an event happened when it was not a direct action on that timer.
    /// Switching uses the ordinary `pause`/`resume`/`start` kinds; the cause
    /// records that the transition was part of a handover or of End session.
    pub enum EventCause {
        /// Another timer in the same session was started.
        Switch => "switch",
        /// The user ended the session, completing every timer in it.
        EndSession => "end_session",
    }
}

stored_enum! {
    pub enum SessionEnd {
        /// The user pressed End session.
        User => "user",
        /// The window closed; the running timer was paused.
        AppClose => "app_close",
        /// Found still open at launch after an unclean exit.
        Recovered => "recovered",
    }
}

/// A stored timer: one member of a session's linked set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub session_id: String,
    /// 1-based timer number within its session ("Timer 2").
    pub position: i64,
    /// Identifies one piece of work across sessions: the ID of the first
    /// timer in a chain of continuations (its own ID when not continued).
    pub series_id: String,
    /// The timer in an earlier session that this timer continues, if any.
    pub continues_task_id: Option<String>,
    pub name: String,
    pub notes: String,
    pub state: TaskState,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub elapsed_ms: i64,
}

impl Task {
    /// Display name: the user's name, or "Timer N".
    pub fn label(&self) -> String {
        timer_label(&self.name, self.position)
    }
}

/// The name shown for a timer: its own name, or "Timer N" while unnamed.
pub fn timer_label(name: &str, number: i64) -> String {
    if name.trim().is_empty() {
        format!("Timer {number}")
    } else {
        name.to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub id: i64,
    pub sync_id: String,
    pub task_id: String,
    pub kind: EventKind,
    pub occurred_at: DateTime<Utc>,
    pub elapsed_ms: i64,
    pub details: Option<String>,
    pub cause: Option<EventCause>,
    /// The other timer involved: the one switched to (on a pause) or switched
    /// from (on a start or resume). `None` after that timer was deleted.
    pub related_task_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub parallel: bool,
    pub id: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<SessionEnd>,
}

/// One history entry: a linked session and its timers.
#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub session: SessionRecord,
    /// Ordered by timer number.
    pub tasks: Vec<Task>,
    /// Earlier sessions whose timers this session continues.
    pub continues_sessions: Vec<String>,
    /// Later sessions that continue timers of this session.
    pub continued_by_sessions: Vec<String>,
}

/// Versioned portable history. Database integer keys are deliberately
/// omitted for events and verifications; their sync IDs are stable across
/// independent SQLite files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableHistory {
    pub format_version: u32,
    pub sessions: Vec<PortableSession>,
    pub tasks: Vec<PortableTask>,
    pub events: Vec<PortableEvent>,
    pub verifications: Vec<PortableVerification>,
}

/// Immutable local binding for a sync-enabled database. `account_id` is a
/// legacy SQLite column retained for existing databases; it is not consulted
/// as an identity or authorization check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncBinding {
    pub server_url: String,
    pub workspace_id: String,
    pub account_id: String,
    pub host_id: String,
}

impl SyncBinding {
    pub fn same_destination(&self, other: &Self) -> bool {
        self.server_url == other.server_url
            && self.workspace_id == other.workspace_id
            && self.host_id == other.host_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableSession {
    pub parallel: bool,
    pub id: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub end_reason: SessionEnd,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableTask {
    pub id: String,
    pub session_id: String,
    pub position: i64,
    pub series_id: String,
    pub continues_task_id: Option<String>,
    pub name: String,
    pub notes: String,
    pub state: TaskState,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    /// Raw locally recorded time, before verification exclusions.
    pub elapsed_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableEvent {
    pub sync_id: String,
    pub session_position: i64,
    pub task_id: String,
    pub kind: EventKind,
    pub occurred_at: DateTime<Utc>,
    pub elapsed_ms: i64,
    pub details: Option<String>,
    pub cause: Option<EventCause>,
    pub related_task_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableVerification {
    pub sync_id: String,
    pub task_id: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub elapsed_start_ms: i64,
    pub elapsed_end_ms: Option<i64>,
    pub state: crate::verification::VerificationState,
    pub reason: String,
    pub evidence: String,
    pub excluded_ranges: Vec<(DateTime<Utc>, DateTime<Utc>)>,
    pub excluded_ms: i64,
}

impl SessionSummary {
    pub fn id(&self) -> &str {
        &self.session.id
    }

    pub fn total_ms(&self) -> i64 {
        self.tasks.iter().map(|task| task.elapsed_ms.max(0)).sum()
    }

    pub fn last_activity(&self) -> DateTime<Utc> {
        self.tasks
            .iter()
            .map(|task| task.updated_at)
            .max()
            .unwrap_or(self.session.started_at)
    }
}

/// Accumulated time of one piece of work across the sessions it spans.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeriesTotal {
    pub total_ms: i64,
    /// Stored timers in the series; each belongs to a different session.
    pub sessions: i64,
}

/// A timer that has never run yet and is being started for the first time.
#[derive(Debug, Clone, Copy)]
pub struct NewTimer<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub notes: &'a str,
    pub position: i64,
    pub series_id: &'a str,
    pub continues_task_id: Option<&'a str>,
}

/// The timer that becomes the running member of a session.
#[derive(Debug, Clone, Copy)]
pub enum SwitchTarget<'a> {
    /// Resume a paused timer at its accumulated elapsed time.
    Resume { task_id: &'a str, elapsed_ms: i64 },
    /// Create and start a timer that has not run before.
    Start(NewTimer<'a>),
}

const RAW_TASK_COLUMNS: &str = "id, session_id, position, name, notes, state, created_at,
        updated_at, completed_at, elapsed_ms, series_id, continues_task_id";
const TASK_COLUMNS: &str = "id, session_id, position, name, notes, state, created_at,
        updated_at, completed_at,
        MAX(0, elapsed_ms - COALESCE((SELECT SUM(excluded_ms) FROM time_verifications WHERE task_id = tasks.id), 0)),
        series_id, continues_task_id";

fn timestamp(value: &DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_timestamp(value: String) -> Result<DateTime<Utc>, AppError> {
    DateTime::parse_from_rfc3339(&value)
        .map(|parsed| parsed.with_timezone(&Utc))
        .map_err(|_| AppError::InvalidTimestamp(value))
}

fn task_not_found(task_id: &str) -> AppError {
    AppError::NotFound(format!("task {task_id}"))
}

fn parent_dir(path: &Path) -> Option<&Path> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
}

/// Why an event happened, recorded alongside it.
#[derive(Debug, Clone, Copy, Default)]
struct Context<'a> {
    details: Option<&'a str>,
    cause: Option<EventCause>,
    related_task_id: Option<&'a str>,
}

struct ExistingSyncedEvent {
    task_id: String,
    kind: String,
    occurred_at: String,
    elapsed_ms: i64,
    details: Option<String>,
    cause: Option<String>,
    related_task_id: Option<String>,
}

struct ExistingSyncedVerification {
    task_id: String,
    started_at: String,
    ended_at: Option<String>,
    elapsed_start_ms: i64,
    elapsed_end_ms: Option<i64>,
    state: String,
    reason: String,
    evidence: String,
    excluded_ranges: String,
    excluded_ms: i64,
}

/// Apply one state transition and its event inside an open transaction.
fn apply_transition(
    tx: &Transaction<'_>,
    task_id: &str,
    kind: EventKind,
    at: DateTime<Utc>,
    elapsed_ms: i64,
    context: Context<'_>,
) -> Result<(), AppError> {
    let Context {
        details,
        cause,
        related_task_id,
    } = context;
    let when = timestamp(&at);
    let current: String = tx.query_row(
        "SELECT state FROM tasks WHERE id = ?1",
        params![task_id],
        |row| row.get(0),
    )?;
    let current = TaskState::parse(&current)?;
    let next = match kind {
        EventKind::Pause
        | EventKind::SleepPause
        | EventKind::RecoveryPause
        | EventKind::ClosePause => {
            if current != TaskState::Running {
                return Err(AppError::InvalidTransition(format!(
                    "cannot {} a {} task",
                    kind.as_str(),
                    current.as_str()
                )));
            }
            TaskState::Paused
        }
        EventKind::Resume => {
            if current != TaskState::Paused {
                return Err(AppError::InvalidTransition(format!(
                    "cannot resume a {} task",
                    current.as_str()
                )));
            }
            TaskState::Running
        }
        EventKind::Stop => {
            if current == TaskState::Completed {
                return Err(AppError::InvalidTransition(
                    "the task is already completed".into(),
                ));
            }
            TaskState::Completed
        }
        EventKind::Start => {
            return Err(AppError::InvalidTransition(
                "start is only valid for a new task".into(),
            ));
        }
    };
    tx.execute(
        "UPDATE tasks
            SET state = ?2,
                updated_at = ?3,
                completed_at = CASE WHEN ?2 = 'completed' THEN ?3 ELSE completed_at END,
                elapsed_ms = ?4
          WHERE id = ?1",
        params![task_id, next.as_str(), when, elapsed_ms.max(0)],
    )?;
    tx.execute(
        "INSERT INTO events
            (task_id, kind, occurred_at, elapsed_ms, details, cause, related_task_id, sync_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            task_id,
            kind.as_str(),
            when,
            elapsed_ms.max(0),
            details,
            cause.map(EventCause::as_str),
            related_task_id,
            Uuid::new_v4().to_string()
        ],
    )?;
    if !kind.opens_interval() {
        tx.execute(
            "UPDATE time_verifications SET ended_at = ?2, elapsed_end_ms = ?3
             WHERE task_id = ?1 AND ended_at IS NULL",
            params![task_id, when, elapsed_ms.max(0)],
        )?;
    }
    Ok(())
}

/// Insert a new running task and its start event inside an open transaction.
fn insert_started(
    tx: &Transaction<'_>,
    timer: NewTimer<'_>,
    session_id: &str,
    at: DateTime<Utc>,
    cause: Option<EventCause>,
    related_task_id: Option<&str>,
    details: Option<&str>,
) -> Result<(), AppError> {
    let when = timestamp(&at);
    // The timer being continued may have been deleted from history since the
    // continuation was loaded; the link is then dropped rather than failing.
    tx.execute(
        "INSERT INTO tasks
            (id, session_id, position, name, notes, state, created_at, updated_at,
             elapsed_ms, series_id, continues_task_id)
         VALUES (?1, ?2, ?3, ?4, ?5, 'running', ?6, ?6, 0, ?7,
                 (SELECT id FROM tasks WHERE id = ?8))",
        params![
            timer.id,
            session_id,
            timer.position,
            timer.name,
            timer.notes,
            when,
            timer.series_id,
            timer.continues_task_id
        ],
    )?;
    tx.execute(
        "INSERT INTO events (task_id, kind, occurred_at, elapsed_ms, cause, related_task_id, details, sync_id)
         VALUES (?1, 'start', ?2, 0, ?3, ?4, ?5, ?6)",
        params![
            timer.id,
            when,
            cause.map(EventCause::as_str),
            related_task_id,
            details,
            Uuid::new_v4().to_string()
        ],
    )?;
    Ok(())
}

/// Open the SQLite database and hold an exclusive lock for this process.
pub struct AppData {
    conn: Connection,
    _lock: File,
}

impl AppData {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, AppError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = parent_dir(&path) {
            create_dir_all(parent)?;
        }

        let lock_path = PathBuf::from(format!("{}.lock", path.display()));
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        if let Err(error) = lock.try_lock_exclusive() {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Err(AppError::AlreadyRunning(path));
            }
            return Err(error.into());
        }

        // Inspect an existing file read-only first: a database this build
        // does not own must be refused without being written to (even
        // switching the journal mode or checkpointing a WAL rewrites it).
        let is_empty = check_schema(&path)?;

        let mut conn = Connection::open(&path)?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;",
        )?;
        if is_empty {
            create_schema(&mut conn)?;
        }
        migrate_schema(&mut conn)?;

        Ok(Self { conn, _lock: lock })
    }

    /// Export immutable, ended history without copying a live SQLite file.
    /// Open sessions are carried separately by the workspace handoff protocol.
    pub fn export_history(&self) -> Result<PortableHistory, AppError> {
        const FORMAT_VERSION: u32 = 1;
        let sessions = self
            .sessions()?
            .into_iter()
            .filter_map(|session| {
                Some(PortableSession {
                    parallel: session.parallel,
                    id: session.id,
                    started_at: session.started_at,
                    ended_at: session.ended_at?,
                    end_reason: session.end_reason?,
                })
            })
            .collect::<Vec<_>>();
        let mut tasks = Vec::new();
        let mut events = Vec::new();
        for session in &sessions {
            let mut statement = self.conn.prepare(&format!(
                "SELECT {RAW_TASK_COLUMNS} FROM tasks WHERE session_id = ?1 ORDER BY position"
            ))?;
            let rows = statement.query_map(params![session.id], row_task)?;
            let session_tasks = rows.collect::<Result<Vec<_>, _>>()?;
            for task in session_tasks {
                tasks.push(PortableTask {
                    id: task.id,
                    session_id: task.session_id,
                    position: task.position,
                    series_id: task.series_id,
                    continues_task_id: task.continues_task_id,
                    name: task.name,
                    notes: task.notes,
                    state: task.state,
                    created_at: task.created_at,
                    updated_at: task.updated_at,
                    completed_at: task.completed_at,
                    elapsed_ms: task.elapsed_ms,
                });
            }
            for (index, event) in self.session_events(&session.id)?.into_iter().enumerate() {
                events.push(PortableEvent {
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
        }
        tasks.sort_by(|a, b| (&a.session_id, a.position).cmp(&(&b.session_id, b.position)));
        let task_ids = tasks
            .iter()
            .map(|task| task.id.as_str())
            .collect::<HashSet<_>>();
        let verifications = self
            .time_verifications()?
            .into_iter()
            .filter(|verification| task_ids.contains(verification.task_id.as_str()))
            .map(|verification| {
                let excluded_ms = verification
                    .excluded_elapsed_ranges()
                    .iter()
                    .map(|(start, end)| end.saturating_sub(*start))
                    .sum();
                PortableVerification {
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
        Ok(PortableHistory {
            format_version: FORMAT_VERSION,
            sessions,
            tasks,
            events,
            verifications,
        })
    }

    /// Merge a complete portable history in one transaction. Repeated
    /// imports are harmless; a stable identity with different content is a
    /// conflict, and no partial rows are committed.
    pub fn merge_history(&mut self, history: &PortableHistory) -> Result<(), AppError> {
        self.merge_history_inner(history, None)
    }

    /// Merge history received from an authenticated workspace. A newer
    /// completed record may replace a matching open local row only when this
    /// database has acknowledged release of that same handoff. This is the
    /// A→B→A reconciliation path; ordinary imports remain strict.
    pub fn merge_synced_history(
        &mut self,
        history: &PortableHistory,
        remote_revision: u64,
    ) -> Result<(), AppError> {
        let local: Option<(String, String, i64)> = self
            .conn
            .query_row(
                "SELECT session_id, status, revision
                   FROM sync_local_handoffs WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let replace_open_session = local.and_then(|(session_id, status, revision)| {
            (status == "released"
                && remote_revision > revision as u64
                && history
                    .sessions
                    .iter()
                    .any(|session| session.id == session_id))
            .then_some(session_id)
        });
        self.merge_history_inner(history, replace_open_session.as_deref())
    }

    fn merge_history_inner(
        &mut self,
        history: &PortableHistory,
        replace_open_session: Option<&str>,
    ) -> Result<(), AppError> {
        validate_portable_history(history)?;
        let tx = self.conn.transaction()?;

        for session in &history.sessions {
            let existing = tx
                .query_row(
                    "SELECT started_at, ended_at, end_reason, parallel FROM sessions WHERE id = ?1",
                    params![session.id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, bool>(3)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((started_at, ended_at, end_reason, parallel)) = existing {
                if ended_at.is_none() && replace_open_session == Some(session.id.as_str()) {
                    let local_started = parse_timestamp(started_at)?;
                    if local_started != session.started_at {
                        return Err(AppError::SyncConflict(format!(
                            "session {} has a different start time",
                            session.id
                        )));
                    }
                    let running: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM tasks WHERE session_id = ?1 AND state = 'running')",
                        params![session.id],
                        |row| row.get(0),
                    )?;
                    if running {
                        return Err(AppError::SyncConflict(format!(
                            "session {} still has a local timer running",
                            session.id
                        )));
                    }
                    continue;
                }
                let local = PortableSession {
                    id: session.id.clone(),
                    started_at: parse_timestamp(started_at)?,
                    ended_at: parse_timestamp(ended_at.ok_or_else(|| {
                        AppError::SyncConflict(format!(
                            "session {} is still open locally",
                            session.id
                        ))
                    })?)?,
                    end_reason: end_reason
                        .as_deref()
                        .map(SessionEnd::parse)
                        .transpose()?
                        .ok_or_else(|| {
                            AppError::SyncConflict(format!(
                                "session {} has no end reason",
                                session.id
                            ))
                        })?,
                    parallel,
                };
                if &local != session {
                    return Err(AppError::SyncConflict(format!(
                        "session {} has different recorded content",
                        session.id
                    )));
                }
            }
        }

        let incoming_by_session = history
            .sessions
            .iter()
            .map(|session| (session.id.as_str(), session))
            .collect::<HashMap<_, _>>();
        let mut task_by_id = HashMap::new();
        for task in &history.tasks {
            task_by_id.insert(task.id.as_str(), task);
            let existing = tx
                .query_row(
                    &format!("SELECT {RAW_TASK_COLUMNS} FROM tasks WHERE id = ?1"),
                    params![task.id],
                    row_task,
                )
                .optional()?;
            if let Some(local) = existing {
                if portable_task(&local) != *task {
                    if replace_open_session == Some(task.session_id.as_str()) {
                        continue;
                    }
                    return Err(AppError::SyncConflict(format!(
                        "timer {} has different recorded content",
                        task.id
                    )));
                }
            }
        }

        for (session_id, session) in &incoming_by_session {
            let expected = history
                .tasks
                .iter()
                .filter(|task| task.session_id == **session_id)
                .count() as i64;
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
                params![session.id],
                |row| row.get(0),
            )?;
            if exists {
                let local: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM tasks WHERE session_id = ?1",
                    params![session.id],
                    |row| row.get(0),
                )?;
                if local != expected && replace_open_session != Some(*session_id) {
                    return Err(AppError::SyncConflict(format!(
                        "session {} has a different timer set",
                        session.id
                    )));
                }
                if replace_open_session == Some(*session_id) {
                    let incoming_ids: HashSet<&str> = history
                        .tasks
                        .iter()
                        .filter(|task| task.session_id == **session_id)
                        .map(|task| task.id.as_str())
                        .collect();
                    let mut statement = tx.prepare("SELECT id FROM tasks WHERE session_id = ?1")?;
                    let existing_ids = statement
                        .query_map(params![session.id], |row| row.get::<_, String>(0))?
                        .collect::<Result<Vec<_>, _>>()?;
                    if existing_ids
                        .iter()
                        .any(|id| !incoming_ids.contains(id.as_str()))
                    {
                        return Err(AppError::SyncConflict(format!(
                            "session {} has local timers absent from the completed sync record",
                            session.id
                        )));
                    }
                }
            }
        }

        let mut local_event_ids = HashSet::new();
        for event in &history.events {
            let existing = tx
                .query_row(
                    "SELECT task_id, kind, occurred_at, elapsed_ms, details, cause, related_task_id
                       FROM events WHERE sync_id = ?1",
                    params![event.sync_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, Option<String>>(5)?,
                            row.get::<_, Option<String>>(6)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((task, kind, occurred_at, elapsed, details, cause, related)) = existing {
                let same = task == event.task_id
                    && EventKind::parse(&kind)? == event.kind
                    && parse_timestamp(occurred_at)? == event.occurred_at
                    && elapsed == event.elapsed_ms
                    && details == event.details
                    && cause.as_deref().map(EventCause::parse).transpose()? == event.cause
                    && related == event.related_task_id;
                if !same || !local_event_ids.insert(event.sync_id.as_str()) {
                    return Err(AppError::SyncConflict(format!(
                        "event {} has different recorded content",
                        event.sync_id
                    )));
                }
            }
        }

        for verification in &history.verifications {
            let existing = tx
                .query_row(
                    "SELECT task_id, started_at, ended_at, elapsed_start_ms, elapsed_end_ms,
                            state, reason, evidence, excluded_ranges, excluded_ms
                       FROM time_verifications WHERE sync_id = ?1",
                    params![verification.sync_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, Option<i64>>(4)?,
                            row.get::<_, String>(5)?,
                            row.get::<_, String>(6)?,
                            row.get::<_, String>(7)?,
                            row.get::<_, String>(8)?,
                            row.get::<_, i64>(9)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((
                task,
                started,
                ended,
                start_ms,
                end_ms,
                state,
                reason,
                evidence,
                ranges,
                excluded_ms,
            )) = existing
            {
                let incoming_ranges = encode_excluded_ranges(&verification.excluded_ranges)?;
                let same = task == verification.task_id
                    && parse_timestamp(started)? == verification.started_at
                    && ended.map(parse_timestamp).transpose()? == verification.ended_at
                    && start_ms == verification.elapsed_start_ms
                    && end_ms == verification.elapsed_end_ms
                    && state == verification.state.as_str()
                    && reason == verification.reason
                    && evidence == verification.evidence
                    && ranges == incoming_ranges
                    && excluded_ms == verification.excluded_ms;
                if !same {
                    return Err(AppError::SyncConflict(format!(
                        "verification {} has different recorded content",
                        verification.sync_id
                    )));
                }
            }
        }

        for session in &history.sessions {
            tx.execute(
                "INSERT OR IGNORE INTO sessions (id, started_at, ended_at, end_reason, parallel)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    session.id,
                    timestamp(&session.started_at),
                    timestamp(&session.ended_at),
                    session.end_reason.as_str(),
                    session.parallel
                ],
            )?;
            if replace_open_session == Some(session.id.as_str()) {
                tx.execute(
                    "UPDATE sessions SET started_at = ?2, ended_at = ?3,
                            end_reason = ?4, parallel = ?5
                      WHERE id = ?1 AND ended_at IS NULL",
                    params![
                        session.id,
                        timestamp(&session.started_at),
                        timestamp(&session.ended_at),
                        session.end_reason.as_str(),
                        session.parallel
                    ],
                )?;
            }
        }
        for task in &history.tasks {
            tx.execute(
                "INSERT OR IGNORE INTO tasks
                    (id, session_id, position, name, notes, state, created_at, updated_at,
                     completed_at, elapsed_ms, series_id, continues_task_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    task.id,
                    task.session_id,
                    task.position,
                    task.name,
                    task.notes,
                    task.state.as_str(),
                    timestamp(&task.created_at),
                    timestamp(&task.updated_at),
                    task.completed_at.as_ref().map(timestamp),
                    task.elapsed_ms,
                    task.series_id,
                    task.continues_task_id
                ],
            )?;
            if replace_open_session == Some(task.session_id.as_str()) {
                tx.execute(
                    "UPDATE tasks SET session_id = ?2, position = ?3, name = ?4, notes = ?5,
                            state = ?6, created_at = ?7, updated_at = ?8, completed_at = ?9,
                            elapsed_ms = ?10, series_id = ?11, continues_task_id = ?12
                      WHERE id = ?1",
                    params![
                        task.id,
                        task.session_id,
                        task.position,
                        task.name,
                        task.notes,
                        task.state.as_str(),
                        timestamp(&task.created_at),
                        timestamp(&task.updated_at),
                        task.completed_at.as_ref().map(timestamp),
                        task.elapsed_ms,
                        task.series_id,
                        task.continues_task_id
                    ],
                )?;
            }
        }
        let mut ordered_events = history.events.iter().collect::<Vec<_>>();
        ordered_events.sort_by(|a, b| {
            let session_a = task_by_id
                .get(a.task_id.as_str())
                .map(|task| task.session_id.as_str())
                .unwrap_or("");
            let session_b = task_by_id
                .get(b.task_id.as_str())
                .map(|task| task.session_id.as_str())
                .unwrap_or("");
            (session_a, a.session_position, a.sync_id.as_str()).cmp(&(
                session_b,
                b.session_position,
                b.sync_id.as_str(),
            ))
        });
        for event in ordered_events {
            tx.execute(
                "INSERT OR IGNORE INTO events
                    (task_id, kind, occurred_at, elapsed_ms, details, cause, related_task_id, sync_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    event.task_id,
                    event.kind.as_str(),
                    timestamp(&event.occurred_at),
                    event.elapsed_ms,
                    event.details,
                    event.cause.map(EventCause::as_str),
                    event.related_task_id,
                    event.sync_id
                ],
            )?;
        }
        for verification in &history.verifications {
            tx.execute(
                "INSERT OR IGNORE INTO time_verifications
                    (task_id, started_at, ended_at, elapsed_start_ms, elapsed_end_ms, state,
                     reason, evidence, excluded_ranges, excluded_ms, sync_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    verification.task_id,
                    timestamp(&verification.started_at),
                    verification.ended_at.as_ref().map(timestamp),
                    verification.elapsed_start_ms,
                    verification.elapsed_end_ms,
                    verification.state.as_str(),
                    verification.reason,
                    verification.evidence,
                    encode_excluded_ranges(&verification.excluded_ranges)?,
                    verification.excluded_ms,
                    verification.sync_id
                ],
            )?;
        }
        if let Some(session_id) = replace_open_session {
            tx.execute(
                "DELETE FROM sync_local_handoffs WHERE singleton = 1 AND session_id = ?1",
                params![session_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Persist the last local paused checkpoint before making a network
    /// request. `released` becomes true only after the remote workspace
    /// acknowledges the pause and ownership release.
    pub fn save_local_handoff(
        &mut self,
        handoff: &PortableHandoff,
        released: bool,
    ) -> Result<(), AppError> {
        handoff
            .validate()
            .map_err(|error| AppError::InvalidPortableHistory(error.to_string()))?;
        let payload = serde_json::to_string(handoff)
            .map_err(|error| AppError::InvalidPortableHistory(error.to_string()))?;
        self.conn.execute(
            "INSERT INTO sync_local_handoffs
                (singleton, session_id, status, revision, generation, payload, updated_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(singleton) DO UPDATE SET
                session_id = excluded.session_id,
                status = excluded.status,
                revision = excluded.revision,
                generation = excluded.generation,
                payload = excluded.payload,
                updated_at = excluded.updated_at",
            params![
                handoff.session_id,
                if released { "released" } else { "pending" },
                handoff.revision as i64,
                handoff.generation as i64,
                payload,
                timestamp(&Utc::now())
            ],
        )?;
        Ok(())
    }

    /// Import the full paused session only after the remote claim has been
    /// acknowledged. The workspace revision prevents a stale payload from
    /// replacing a newer local checkpoint.
    pub fn apply_handoff(&mut self, handoff: &PortableHandoff) -> Result<(), AppError> {
        handoff
            .validate()
            .map_err(|error| AppError::InvalidPortableHistory(error.to_string()))?;
        let payload = serde_json::to_string(handoff)
            .map_err(|error| AppError::InvalidPortableHistory(error.to_string()))?;
        let tx = self.conn.transaction()?;
        let newer_local: Option<(i64, String)> = tx
            .query_row(
                "SELECT revision, payload FROM sync_local_handoffs
                  WHERE singleton = 1 AND session_id = ?1",
                params![handoff.session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((revision, local_payload)) = newer_local {
            if revision > handoff.revision as i64 {
                return Err(AppError::SyncConflict(
                    "incoming handoff is older than the local checkpoint".into(),
                ));
            }
            if revision == handoff.revision as i64 && local_payload != payload {
                return Err(AppError::SyncConflict(
                    "incoming handoff differs at the same workspace revision".into(),
                ));
            }
        }
        let running: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE state = 'running')",
            [],
            |row| row.get(0),
        )?;
        if running {
            return Err(AppError::SyncConflict(
                "a local timer is running; the remote session was left staged".into(),
            ));
        }
        let other_open: Option<String> = tx
            .query_row(
                "SELECT id FROM sessions WHERE ended_at IS NULL AND id <> ?1 LIMIT 1",
                params![handoff.session_id],
                |row| row.get(0),
            )
            .optional()?;
        if other_open.is_some() {
            return Err(AppError::SyncConflict(
                "another local session is open; the remote session was left staged".into(),
            ));
        }

        if handoff.persisted {
            let existing: Option<(Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT ended_at, end_reason FROM sessions WHERE id = ?1",
                    params![handoff.session_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if existing.is_some_and(|(ended_at, _)| ended_at.is_some()) {
                return Err(AppError::SyncConflict(
                    "a completed local session cannot be reopened by sync".into(),
                ));
            }
            tx.execute(
                "INSERT OR IGNORE INTO sessions (id, started_at, parallel)
                 VALUES (?1, ?2, ?3)",
                params![
                    handoff.session_id,
                    timestamp(&handoff.started_at),
                    handoff.parallel
                ],
            )?;
            tx.execute(
                "UPDATE sessions SET started_at = ?2, parallel = ?3
                  WHERE id = ?1 AND ended_at IS NULL",
                params![
                    handoff.session_id,
                    timestamp(&handoff.started_at),
                    handoff.parallel
                ],
            )?;
        }

        for timer in &handoff.timers {
            if timer.state == crate::sync::HandoffTimerState::Unstarted {
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT session_id FROM tasks WHERE id = ?1",
                        params![timer.id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if existing.is_some_and(|session| session != handoff.session_id) {
                    return Err(AppError::SyncConflict(format!(
                        "unstarted timer {} collides with local history",
                        timer.id
                    )));
                }
                continue;
            }
            let created_at = timer.created_at.ok_or_else(|| {
                AppError::InvalidPortableHistory(format!("timer {} has no creation time", timer.id))
            })?;
            let updated_at = timer.updated_at.ok_or_else(|| {
                AppError::InvalidPortableHistory(format!("timer {} has no update time", timer.id))
            })?;
            let existing: Option<String> = tx
                .query_row(
                    "SELECT session_id FROM tasks WHERE id = ?1",
                    params![timer.id],
                    |row| row.get(0),
                )
                .optional()?;
            if existing.is_some_and(|session| session != handoff.session_id) {
                return Err(AppError::SyncConflict(format!(
                    "timer {} already belongs to a different local session",
                    timer.id
                )));
            }
            tx.execute(
                "INSERT INTO tasks
                    (id, session_id, position, name, notes, state, created_at, updated_at,
                     completed_at, elapsed_ms, series_id, continues_task_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'paused', ?6, ?7, NULL, ?8, ?9, ?10)
                 ON CONFLICT(id) DO UPDATE SET
                    position = excluded.position,
                    name = excluded.name,
                    notes = excluded.notes,
                    state = 'paused',
                    created_at = excluded.created_at,
                    updated_at = excluded.updated_at,
                    completed_at = NULL,
                    elapsed_ms = excluded.elapsed_ms,
                    series_id = excluded.series_id,
                    continues_task_id = excluded.continues_task_id",
                params![
                    timer.id,
                    handoff.session_id,
                    timer.position,
                    timer.name,
                    timer.notes,
                    timestamp(&created_at),
                    timestamp(&updated_at),
                    timer.raw_elapsed_ms,
                    timer.series_id,
                    timer.continues_task_id
                ],
            )?;
        }

        for event in &handoff.events {
            let existing: Option<ExistingSyncedEvent> = tx
                .query_row(
                    "SELECT task_id, kind, occurred_at, elapsed_ms, details, cause,
                            related_task_id
                       FROM events WHERE sync_id = ?1",
                    params![event.sync_id],
                    |row| {
                        Ok(ExistingSyncedEvent {
                            task_id: row.get(0)?,
                            kind: row.get(1)?,
                            occurred_at: row.get(2)?,
                            elapsed_ms: row.get(3)?,
                            details: row.get(4)?,
                            cause: row.get(5)?,
                            related_task_id: row.get(6)?,
                        })
                    },
                )
                .optional()?;
            if let Some(existing) = existing {
                if existing.task_id != event.task_id
                    || EventKind::parse(&existing.kind)? != event.kind
                    || parse_timestamp(existing.occurred_at)? != event.occurred_at
                    || existing.elapsed_ms != event.elapsed_ms
                    || existing.details != event.details
                    || existing
                        .cause
                        .as_deref()
                        .map(EventCause::parse)
                        .transpose()?
                        != event.cause
                    || existing.related_task_id != event.related_task_id
                {
                    return Err(AppError::SyncConflict(format!(
                        "event {} differs from local history",
                        event.sync_id
                    )));
                }
                continue;
            }
            tx.execute(
                "INSERT INTO events
                    (task_id, kind, occurred_at, elapsed_ms, details, cause, related_task_id, sync_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    event.task_id,
                    event.kind.as_str(),
                    timestamp(&event.occurred_at),
                    event.elapsed_ms,
                    event.details,
                    event.cause.map(EventCause::as_str),
                    event.related_task_id,
                    event.sync_id
                ],
            )?;
        }
        for verification in &handoff.verifications {
            let ranges = encode_excluded_ranges(&verification.excluded_ranges)?;
            let existing: Option<ExistingSyncedVerification> = tx
                .query_row(
                    "SELECT task_id, started_at, ended_at, elapsed_start_ms, elapsed_end_ms,
                            state, reason, evidence, excluded_ranges, excluded_ms
                       FROM time_verifications WHERE sync_id = ?1",
                    params![verification.sync_id],
                    |row| {
                        Ok(ExistingSyncedVerification {
                            task_id: row.get(0)?,
                            started_at: row.get(1)?,
                            ended_at: row.get(2)?,
                            elapsed_start_ms: row.get(3)?,
                            elapsed_end_ms: row.get(4)?,
                            state: row.get(5)?,
                            reason: row.get(6)?,
                            evidence: row.get(7)?,
                            excluded_ranges: row.get(8)?,
                            excluded_ms: row.get(9)?,
                        })
                    },
                )
                .optional()?;
            if let Some(existing) = existing {
                let same = existing.task_id == verification.task_id
                    && parse_timestamp(existing.started_at)? == verification.started_at
                    && existing.ended_at.map(parse_timestamp).transpose()? == verification.ended_at
                    && existing.elapsed_start_ms == verification.elapsed_start_ms
                    && existing.elapsed_end_ms == verification.elapsed_end_ms
                    && existing.state == verification.state.as_str()
                    && existing.reason == verification.reason
                    && existing.evidence == verification.evidence
                    && existing.excluded_ranges == ranges
                    && existing.excluded_ms == verification.excluded_ms;
                if !same {
                    return Err(AppError::SyncConflict(format!(
                        "verification {} differs from local history",
                        verification.sync_id
                    )));
                }
                continue;
            }
            tx.execute(
                "INSERT OR IGNORE INTO time_verifications
                    (task_id, started_at, ended_at, elapsed_start_ms, elapsed_end_ms, state,
                     reason, evidence, excluded_ranges, excluded_ms, sync_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    verification.task_id,
                    timestamp(&verification.started_at),
                    verification.ended_at.as_ref().map(timestamp),
                    verification.elapsed_start_ms,
                    verification.elapsed_end_ms,
                    verification.state.as_str(),
                    verification.reason,
                    verification.evidence,
                    ranges,
                    verification.excluded_ms,
                    verification.sync_id
                ],
            )?;
        }
        tx.execute(
            "INSERT INTO sync_local_handoffs
                (singleton, session_id, status, revision, generation, payload, updated_at)
             VALUES (1, ?1, 'pending', ?2, ?3, ?4, ?5)
             ON CONFLICT(singleton) DO UPDATE SET
                session_id = excluded.session_id,
                status = 'pending',
                revision = excluded.revision,
                generation = excluded.generation,
                payload = excluded.payload,
                updated_at = excluded.updated_at",
            params![
                handoff.session_id,
                handoff.revision as i64,
                handoff.generation as i64,
                payload,
                timestamp(&Utc::now())
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn local_handoff(&self) -> Result<Option<(PortableHandoff, bool)>, AppError> {
        let stored: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT status, payload FROM sync_local_handoffs WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((status, payload)) = stored else {
            return Ok(None);
        };
        let handoff: PortableHandoff = serde_json::from_str(&payload)
            .map_err(|error| AppError::Corrupt(format!("invalid local handoff: {error}")))?;
        handoff
            .validate()
            .map_err(|error| AppError::Corrupt(format!("invalid local handoff: {error}")))?;
        match status.as_str() {
            "pending" => Ok(Some((handoff, false))),
            "released" => Ok(Some((handoff, true))),
            other => Err(AppError::Corrupt(format!("local handoff status {other:?}"))),
        }
    }

    pub fn mark_handoff_released(
        &mut self,
        session_id: &str,
        revision: u64,
        generation: u64,
    ) -> Result<(), AppError> {
        let tx = self.conn.transaction()?;
        let payload: Option<String> = tx
            .query_row(
                "SELECT payload FROM sync_local_handoffs
                  WHERE singleton = 1 AND session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(payload) = payload else {
            return Err(AppError::InvalidTransition(
                "no matching local handoff is waiting for release".into(),
            ));
        };
        let mut handoff: PortableHandoff = serde_json::from_str(&payload)
            .map_err(|error| AppError::Corrupt(format!("invalid local handoff: {error}")))?;
        handoff.revision = revision;
        handoff.generation = generation;
        let payload = serde_json::to_string(&handoff)
            .map_err(|error| AppError::InvalidPortableHistory(error.to_string()))?;
        let changed = tx.execute(
            "UPDATE sync_local_handoffs SET status = 'released', revision = ?2,
                    generation = ?3, payload = ?4, updated_at = ?5
              WHERE singleton = 1 AND session_id = ?1",
            params![
                session_id,
                revision as i64,
                generation as i64,
                payload,
                timestamp(&Utc::now())
            ],
        )?;
        if changed != 1 {
            return Err(AppError::InvalidTransition(
                "no matching local handoff is waiting for release".into(),
            ));
        }
        tx.commit()?;
        Ok(())
    }

    /// Reconcile a pending local checkpoint only when the server confirms the
    /// same payload at a newer revision. A matching session ID alone does not
    /// prove that unsent local edits were published.
    pub fn mark_handoff_released_from_remote(
        &mut self,
        remote: &PortableHandoff,
        workspace_revision: u64,
        workspace_generation: u64,
    ) -> Result<(), AppError> {
        remote
            .validate()
            .map_err(|error| AppError::InvalidPortableHistory(error.to_string()))?;
        if remote.generation != workspace_generation || remote.revision > workspace_revision {
            return Err(AppError::SyncConflict(
                "remote handoff revision does not match its workspace".into(),
            ));
        }
        let tx = self.conn.transaction()?;
        let stored: Option<(String, i64, String)> = tx
            .query_row(
                "SELECT session_id, revision, payload FROM sync_local_handoffs
                  WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((session_id, local_revision, local_payload)) = stored else {
            return Err(AppError::InvalidTransition(
                "no matching local handoff is waiting for release".into(),
            ));
        };
        if session_id != remote.session_id {
            return Err(AppError::SyncConflict(
                "remote handoff does not match the local checkpoint".into(),
            ));
        }
        if remote.revision < local_revision as u64 {
            return Err(AppError::SyncConflict(
                "remote handoff is older than the local checkpoint".into(),
            ));
        }

        let local: PortableHandoff = serde_json::from_str(&local_payload)
            .map_err(|error| AppError::Corrupt(format!("invalid local handoff: {error}")))?;
        local
            .validate()
            .map_err(|error| AppError::Corrupt(format!("invalid local handoff: {error}")))?;
        let mut comparable_local = local;
        let mut comparable_remote = remote.clone();
        comparable_local.revision = 0;
        comparable_remote.revision = 0;
        comparable_local.generation = 0;
        comparable_remote.generation = 0;
        if comparable_local != comparable_remote {
            return Err(AppError::SyncConflict(
                "remote handoff differs from the unacknowledged local checkpoint".into(),
            ));
        }

        let mut released = remote.clone();
        released.revision = workspace_revision;
        released.generation = workspace_generation;
        let payload = serde_json::to_string(&released)
            .map_err(|error| AppError::InvalidPortableHistory(error.to_string()))?;
        let changed = tx.execute(
            "UPDATE sync_local_handoffs SET status = 'released', revision = ?2,
                    generation = ?3, payload = ?4, updated_at = ?5
              WHERE singleton = 1 AND session_id = ?1",
            params![
                remote.session_id,
                workspace_revision as i64,
                workspace_generation as i64,
                payload,
                timestamp(&Utc::now())
            ],
        )?;
        if changed != 1 {
            return Err(AppError::InvalidTransition(
                "no matching local handoff is waiting for release".into(),
            ));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear_local_handoff(&mut self, session_id: &str) -> Result<(), AppError> {
        self.conn.execute(
            "DELETE FROM sync_local_handoffs WHERE singleton = 1 AND session_id = ?1",
            params![session_id],
        )?;
        Ok(())
    }

    /// Store a same-computer close checkpoint without marking this database
    /// as sync-enabled. Draft timers stay in the payload and do not create
    /// session or task rows until they are started.
    pub fn save_local_session_checkpoint(
        &mut self,
        handoff: &PortableHandoff,
    ) -> Result<(), AppError> {
        handoff
            .validate()
            .map_err(|error| AppError::InvalidPortableHistory(error.to_string()))?;
        let payload = serde_json::to_string(handoff)
            .map_err(|error| AppError::InvalidPortableHistory(error.to_string()))?;
        self.conn.execute(
            "INSERT INTO local_session_checkpoints (singleton, session_id, payload, updated_at)
             VALUES (1, ?1, ?2, ?3)
             ON CONFLICT(singleton) DO UPDATE SET
                session_id = excluded.session_id,
                payload = excluded.payload,
                updated_at = excluded.updated_at",
            params![handoff.session_id, payload, timestamp(&Utc::now())],
        )?;
        Ok(())
    }

    /// Take and validate the saved local checkpoint in one transaction. A
    /// malformed payload leaves the row in place for recovery instead of
    /// silently deleting it.
    pub fn take_local_session_checkpoint(&mut self) -> Result<Option<PortableHandoff>, AppError> {
        let tx = self.conn.transaction()?;
        let stored: Option<(String, String)> = tx
            .query_row(
                "SELECT session_id, payload FROM local_session_checkpoints
                  WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((session_id, payload)) = stored else {
            tx.commit()?;
            return Ok(None);
        };
        let handoff: PortableHandoff = serde_json::from_str(&payload)
            .map_err(|error| AppError::Corrupt(format!("invalid local checkpoint: {error}")))?;
        handoff
            .validate()
            .map_err(|error| AppError::Corrupt(format!("invalid local checkpoint: {error}")))?;
        if handoff.session_id != session_id {
            return Err(AppError::Corrupt(
                "local checkpoint session ID does not match its payload".into(),
            ));
        }
        let ended = tx
            .query_row(
                "SELECT ended_at FROM sessions WHERE id = ?1",
                params![session_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .is_some();
        if ended {
            tx.execute(
                "DELETE FROM local_session_checkpoints WHERE singleton = 1",
                [],
            )?;
            tx.commit()?;
            return Ok(None);
        }
        tx.execute(
            "DELETE FROM local_session_checkpoints WHERE singleton = 1",
            [],
        )?;
        tx.commit()?;
        Ok(Some(handoff))
    }

    /// Bind this database to one sync destination. The binding is immutable so
    /// a saved outbox cannot silently be sent to another server or workspace.
    pub fn bind_sync_destination(&mut self, binding: &SyncBinding) -> Result<(), AppError> {
        if binding.server_url.trim().is_empty()
            || binding.workspace_id.trim().is_empty()
            || binding.host_id.trim().is_empty()
        {
            return Err(AppError::SyncConflict(
                "sync destination binding is incomplete".into(),
            ));
        }
        if let Some(existing) = self.sync_destination()? {
            if !existing.same_destination(binding) {
                return Err(AppError::SyncConflict(
                    "this database is bound to a different sync destination".into(),
                ));
            }
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO sync_binding
                (singleton, server_url, workspace_id, account_id, host_id, bound_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5)",
            params![
                binding.server_url,
                binding.workspace_id,
                binding.account_id,
                binding.host_id,
                timestamp(&Utc::now())
            ],
        )?;
        Ok(())
    }

    pub fn sync_destination(&self) -> Result<Option<SyncBinding>, AppError> {
        self.conn
            .query_row(
                "SELECT server_url, workspace_id, account_id, host_id
                   FROM sync_binding WHERE singleton = 1",
                [],
                |row| {
                    Ok(SyncBinding {
                        server_url: row.get(0)?,
                        workspace_id: row.get(1)?,
                        account_id: row.get(2)?,
                        host_id: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(AppError::from)
    }

    /// Detect durable sync state before startup may fall back to local-only
    /// recovery and close an open synced session.
    pub fn has_sync_state(&self) -> Result<bool, AppError> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sync_binding)
                     OR EXISTS(SELECT 1 FROM sync_local_handoffs)
                     OR EXISTS(SELECT 1 FROM sync_outbox)",
                [],
                |row| row.get(0),
            )
            .map_err(AppError::from)
    }

    pub fn queue_sync_command(
        &mut self,
        command: &crate::sync::SyncCommand,
    ) -> Result<(), AppError> {
        let operation_id = command.operation_id();
        let payload = serde_json::to_string(command)
            .map_err(|error| AppError::InvalidPortableHistory(error.to_string()))?;
        let existing: Option<String> = self
            .conn
            .query_row(
                "SELECT payload FROM sync_outbox WHERE operation_id = ?1",
                params![operation_id],
                |row| row.get(0),
            )
            .optional()?;
        if existing.is_some_and(|existing| existing != payload) {
            return Err(AppError::SyncConflict(
                "sync operation ID was reused with different local data".into(),
            ));
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO sync_outbox (operation_id, payload, created_at)
             VALUES (?1, ?2, ?3)",
            params![operation_id, payload, timestamp(&Utc::now())],
        )?;
        Ok(())
    }

    pub fn pending_sync_commands(&self) -> Result<Vec<crate::sync::SyncCommand>, AppError> {
        let mut statement = self
            .conn
            .prepare("SELECT payload FROM sync_outbox ORDER BY created_at, operation_id")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| {
            let payload = row?;
            serde_json::from_str(&payload).map_err(|error| {
                AppError::Corrupt(format!("invalid pending sync operation: {error}"))
            })
        })
        .collect()
    }

    pub fn remove_sync_command(&mut self, operation_id: &str) -> Result<(), AppError> {
        self.conn.execute(
            "DELETE FROM sync_outbox WHERE operation_id = ?1",
            params![operation_id],
        )?;
        Ok(())
    }

    pub fn begin_time_verification(
        &mut self,
        task_id: &str,
        started_at: DateTime<Utc>,
        elapsed_start_ms: i64,
        reason: &str,
    ) -> Result<(), AppError> {
        begin_verification(&self.conn, task_id, started_at, elapsed_start_ms, reason)
    }

    pub fn close_time_verification(
        &mut self,
        task_id: &str,
        at: DateTime<Utc>,
        elapsed_ms: i64,
    ) -> Result<(), AppError> {
        close_verification(&self.conn, task_id, at, elapsed_ms)
    }

    pub(crate) fn save_verification_checkpoints(
        &mut self,
        checkpoints: &[(String, DateTime<Utc>, i64)],
        unverified_reason: Option<&str>,
    ) -> Result<(), AppError> {
        if checkpoints.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        for (id, at, elapsed) in checkpoints {
            if let Some(reason) = unverified_reason {
                begin_verification(&tx, id, *at, *elapsed, reason)?;
            } else {
                close_verification(&tx, id, *at, *elapsed)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn recover_time_verifications(&mut self) -> Result<(), AppError> {
        self.conn.execute_batch(
            "UPDATE time_verifications SET
                ended_at = (SELECT updated_at FROM tasks WHERE id = task_id),
                elapsed_end_ms = (SELECT elapsed_ms FROM tasks WHERE id = task_id)
             WHERE ended_at IS NULL;",
        )?;
        Ok(())
    }

    pub fn time_verifications(&self) -> Result<Vec<TimeVerification>, AppError> {
        let mut statement = self.conn.prepare(
            "SELECT id, task_id, started_at, ended_at, elapsed_start_ms, elapsed_end_ms, state, reason, evidence, excluded_ranges, sync_id
             FROM time_verifications ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| {
            let state: String = row.get(6)?;
            let state = match state.as_str() {
                "unverified" => VerificationState::Unverified,
                "confirmed" => VerificationState::Confirmed,
                "adjusted" => VerificationState::Adjusted,
                _ => return Err(conversion_error(6, AppError::Corrupt(state))),
            };
            let ranges: String = row.get(9)?;
            let ranges: Vec<[String; 2]> = serde_json::from_str(&ranges)
                .map_err(|e| conversion_error(9, AppError::Corrupt(e.to_string())))?;
            let excluded_ranges = ranges
                .into_iter()
                .map(|[start, end]| Ok((parse_timestamp(start)?, parse_timestamp(end)?)))
                .collect::<Result<_, AppError>>()
                .map_err(|e| conversion_error(9, e))?;
            Ok(TimeVerification {
                id: row.get(0)?,
                sync_id: row.get(10)?,
                task_id: row.get(1)?,
                started_at: parse_timestamp(row.get(2)?).map_err(|e| conversion_error(2, e))?,
                ended_at: row
                    .get::<_, Option<String>>(3)?
                    .map(parse_timestamp)
                    .transpose()
                    .map_err(|e| conversion_error(3, e))?,
                elapsed_start_ms: row.get(4)?,
                elapsed_end_ms: row.get(5)?,
                state,
                reason: row.get(7)?,
                evidence: row.get(8)?,
                excluded_ranges,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn save_verification_results(
        &mut self,
        results: &[VerificationResult],
    ) -> Result<(), AppError> {
        let tx = self.conn.transaction()?;
        for result in results {
            let boundary: Option<(String, i64, i64)> = tx
                .query_row(
                    "SELECT started_at, elapsed_start_ms, elapsed_end_ms FROM time_verifications
                 WHERE id = ?1 AND ended_at = ?2 AND state = 'unverified'",
                    params![result.id, timestamp(&result.ended_at)],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((started_at, elapsed_start, elapsed_end)) = boundary else {
                continue;
            };
            let started_at = parse_timestamp(started_at)?;
            let mut previous_end = started_at;
            for &(start, end) in &result.excluded_ranges {
                if start < previous_end
                    || end <= start
                    || end > result.ended_at
                    || result.state != VerificationState::Adjusted
                {
                    return Err(AppError::InvalidTransition(
                        "invalid Hubstaff reconciliation boundaries".into(),
                    ));
                }
                previous_end = end;
            }
            let excluded_ms: i64 = crate::verification::excluded_elapsed_ranges(
                started_at,
                result.ended_at,
                elapsed_start,
                elapsed_end,
                &result.excluded_ranges,
            )
            .iter()
            .map(|(start, end)| end - start)
            .sum();
            let encoded: Vec<_> = result
                .excluded_ranges
                .iter()
                .map(|(start, end)| [timestamp(start), timestamp(end)])
                .collect();
            let encoded =
                serde_json::to_string(&encoded).map_err(|e| AppError::Corrupt(e.to_string()))?;
            tx.execute(
                "UPDATE time_verifications SET state = ?3, evidence = ?4, excluded_ranges = ?5, excluded_ms = ?6
                 WHERE id = ?1 AND ended_at = ?2 AND state = 'unverified'",
                params![
                    result.id,
                    timestamp(&result.ended_at),
                    result.state.as_str(),
                    result.evidence,
                    encoded,
                    excluded_ms
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn transition(
        &mut self,
        task_id: &str,
        kind: EventKind,
        at: DateTime<Utc>,
        elapsed_ms: i64,
        details: Option<&str>,
    ) -> Result<Task, AppError> {
        let tx = self.conn.transaction()?;
        let context = Context {
            details,
            ..Context::default()
        };
        apply_transition(&tx, task_id, kind, at, elapsed_ms, context)?;
        tx.commit()?;
        self.task(task_id)?.ok_or_else(|| task_not_found(task_id))
    }

    /// Make `to` the running timer of `session_id`, pausing `from` first.
    ///
    /// Everything happens in one transaction with one timestamp: the session
    /// row is created on its first start, the previous timer is paused, and
    /// the target is started or resumed. A failure leaves every row as it was,
    /// and the one-running-task index is never violated in between.
    pub fn switch(
        &mut self,
        session_id: &str,
        from: Option<(&str, i64)>,
        to: SwitchTarget<'_>,
        at: DateTime<Utc>,
    ) -> Result<(), AppError> {
        self.switch_with_reason(session_id, from, to, at, None)
    }

    /// Switch atomically, retaining the trigger on both affected events.
    pub fn switch_with_reason(
        &mut self,
        session_id: &str,
        from: Option<(&str, i64)>,
        to: SwitchTarget<'_>,
        at: DateTime<Utc>,
        details: Option<&str>,
    ) -> Result<(), AppError> {
        self.start_or_switch(session_id, false, from, to, at, details)
    }

    pub(crate) fn start_or_switch(
        &mut self,
        session_id: &str,
        parallel: bool,
        from: Option<(&str, i64)>,
        to: SwitchTarget<'_>,
        at: DateTime<Utc>,
        details: Option<&str>,
    ) -> Result<(), AppError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO sessions (id, started_at, parallel) VALUES (?1, ?2, ?3)",
            params![session_id, timestamp(&at), parallel],
        )?;
        let ended_at: Option<String> = tx
            .query_row(
                "SELECT ended_at FROM sessions WHERE id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if ended_at.is_some() {
            return Err(AppError::InvalidTransition(format!(
                "session {session_id} has already ended"
            )));
        }
        let cause = from.map(|_| EventCause::Switch);
        let from_id = from.map(|(id, _)| id);
        let to_id = match to {
            SwitchTarget::Resume { task_id, .. } => task_id,
            SwitchTarget::Start(timer) => timer.id,
        };
        if let Some((from_id, elapsed_ms)) = from {
            apply_transition(
                &tx,
                from_id,
                EventKind::Pause,
                at,
                elapsed_ms,
                Context {
                    cause: Some(EventCause::Switch),
                    related_task_id: Some(to_id),
                    details,
                },
            )?;
        }
        match to {
            SwitchTarget::Resume {
                task_id,
                elapsed_ms,
            } => {
                apply_transition(
                    &tx,
                    task_id,
                    EventKind::Resume,
                    at,
                    elapsed_ms,
                    Context {
                        cause,
                        related_task_id: from_id,
                        details,
                    },
                )?;
            }
            SwitchTarget::Start(timer) => {
                insert_started(&tx, timer, session_id, at, cause, from_id, details)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn set_parallel(&mut self, id: &str, parallel: bool) -> Result<(), AppError> {
        self.conn.execute(
            "UPDATE sessions SET parallel = ?2 WHERE id = ?1 AND ended_at IS NULL",
            params![id, parallel],
        )?;
        Ok(())
    }

    pub(crate) fn save_running_batch(
        &mut self,
        timers: &[(&str, i64)],
        at: DateTime<Utc>,
        transition: Option<(EventKind, Option<&str>)>,
    ) -> Result<(), AppError> {
        let tx = self.conn.transaction()?;
        for &(id, elapsed) in timers {
            if let Some((kind, details)) = transition {
                apply_transition(
                    &tx,
                    id,
                    kind,
                    at,
                    elapsed,
                    Context {
                        details,
                        ..Context::default()
                    },
                )?;
            } else {
                checkpoint(&tx, id, at, elapsed)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// End a linked session in one transaction.
    ///
    /// `running` carries the live elapsed time of the running timer, if any.
    /// [`SessionEnd::User`] completes every unfinished timer in the session
    /// with a `stop` event. [`SessionEnd::AppClose`] only pauses the running
    /// timer (`close_pause`) so the record matches what happened.
    pub fn end_session(
        &mut self,
        session_id: &str,
        at: DateTime<Utc>,
        reason: SessionEnd,
        running: Option<(&str, i64)>,
    ) -> Result<(), AppError> {
        let tx = self.conn.transaction()?;
        match reason {
            SessionEnd::Recovered => {
                return Err(AppError::InvalidTransition(
                    "abandoned sessions are closed by close_abandoned_sessions".into(),
                ));
            }
            SessionEnd::User => {
                let open: Vec<(String, i64)> = {
                    let mut statement = tx.prepare(
                        "SELECT id, elapsed_ms FROM tasks
                          WHERE session_id = ?1 AND state <> 'completed'
                          ORDER BY position, created_at",
                    )?;
                    let rows = statement
                        .query_map(params![session_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
                    rows.collect::<Result<_, _>>()?
                };
                for (task_id, stored_elapsed) in open {
                    let elapsed = running
                        .filter(|(id, _)| *id == task_id)
                        .map_or(stored_elapsed, |(_, live)| live);
                    apply_transition(
                        &tx,
                        &task_id,
                        EventKind::Stop,
                        at,
                        elapsed,
                        Context {
                            cause: Some(EventCause::EndSession),
                            ..Context::default()
                        },
                    )?;
                }
            }
            SessionEnd::AppClose => {
                let open: Vec<(String, i64)> = {
                    let mut statement = tx.prepare(
                        "SELECT id, elapsed_ms FROM tasks WHERE session_id = ?1 AND state = 'running' ORDER BY position",
                    )?;
                    let rows =
                        statement.query_map([session_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
                    rows.collect::<Result<_, _>>()?
                };
                for (task_id, saved_elapsed) in open {
                    let elapsed = running
                        .filter(|(id, _)| *id == task_id)
                        .map_or(saved_elapsed, |(_, live)| live);
                    apply_transition(
                        &tx,
                        &task_id,
                        EventKind::ClosePause,
                        at,
                        elapsed,
                        Context {
                            details: Some("Window closed; session saved paused in history."),
                            ..Context::default()
                        },
                    )?;
                }
            }
        }
        let changed = tx.execute(
            "UPDATE sessions SET ended_at = ?2, end_reason = ?3
              WHERE id = ?1 AND ended_at IS NULL",
            params![session_id, timestamp(&at), reason.as_str()],
        )?;
        if changed != 1 {
            return Err(AppError::InvalidTransition(format!(
                "session {session_id} is not open"
            )));
        }
        tx.execute(
            "DELETE FROM local_session_checkpoints WHERE singleton = 1 AND session_id = ?1",
            params![session_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Close sessions left open by an unclean exit. The end time is the last
    /// saved checkpoint of any of their timers, not the time of this launch.
    /// Returns the number of sessions closed.
    pub fn close_abandoned_sessions(&mut self) -> Result<usize, AppError> {
        let changed = self.conn.execute(
            "UPDATE sessions
                SET ended_at = COALESCE(
                        (SELECT MAX(updated_at) FROM tasks WHERE tasks.session_id = sessions.id),
                        started_at),
                    end_reason = 'recovered'
              WHERE ended_at IS NULL",
            [],
        )?;
        Ok(changed)
    }

    pub fn checkpoint(
        &mut self,
        task_id: &str,
        at: DateTime<Utc>,
        elapsed_ms: i64,
    ) -> Result<(), AppError> {
        checkpoint(&self.conn, task_id, at, elapsed_ms)
    }

    pub fn update_name_notes(
        &mut self,
        task_id: &str,
        name: &str,
        notes: &str,
    ) -> Result<Task, AppError> {
        let changed = self.conn.execute(
            "UPDATE tasks SET name = ?2, notes = ?3
              WHERE id = ?1",
            params![task_id, name, notes],
        )?;
        if changed != 1 {
            return Err(task_not_found(task_id));
        }
        self.task(task_id)?.ok_or_else(|| task_not_found(task_id))
    }

    /// Move a recorded timer to a closed session without rewriting its history.
    pub(crate) fn split_timer_session(
        &mut self,
        task_id: &str,
        destination_id: &str,
    ) -> Result<(), AppError> {
        let tx = self.conn.transaction()?;
        let inserted = tx.execute(
            "INSERT INTO sessions (id, started_at, ended_at, end_reason)
             SELECT ?2, task.created_at, MAX(task.created_at, task.updated_at),
                    COALESCE(source.end_reason, ?3)
               FROM tasks task
               JOIN sessions source ON source.id = task.session_id
              WHERE task.id = ?1 AND task.state <> 'running'
                AND EXISTS (
                    SELECT 1 FROM tasks sibling
                     WHERE sibling.session_id = task.session_id AND sibling.id <> task.id
                )",
            params![task_id, destination_id, SessionEnd::User.as_str()],
        )?;
        if inserted != 1 {
            return Err(AppError::InvalidTransition(
                "Pause the timer before moving it. Its session must contain another recorded timer."
                    .into(),
            ));
        }
        let moved = tx.execute(
            "UPDATE tasks SET session_id = ?2 WHERE id = ?1",
            params![task_id, destination_id],
        )?;
        if moved != 1 {
            return Err(task_not_found(task_id));
        }
        tx.commit()?;
        Ok(())
    }

    /// Delete a saved task and its event timeline in one transaction. A
    /// session left without timers is removed with it.
    pub fn delete_task(&mut self, task_id: &str) -> Result<(), AppError> {
        let tx = self.conn.transaction()?;
        let session_id: Option<String> = tx
            .query_row(
                "SELECT session_id FROM tasks WHERE id = ?1",
                params![task_id],
                |row| row.get(0),
            )
            .optional()?;
        let changed = tx.execute(
            "DELETE FROM tasks WHERE id = ?1 AND state <> 'running'",
            params![task_id],
        )?;
        let Some(session_id) = session_id else {
            return Err(task_not_found(task_id));
        };
        if changed != 1 {
            return Err(AppError::InvalidTransition(
                "a running task cannot be deleted".into(),
            ));
        }
        tx.execute(
            "DELETE FROM sessions
              WHERE id = ?1
                AND ended_at IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM tasks WHERE session_id = ?1)",
            params![session_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn task(&self, task_id: &str) -> Result<Option<Task>, AppError> {
        self.conn
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?1"),
                params![task_id],
                row_task,
            )
            .optional()
            .map_err(AppError::from)
    }

    pub(crate) fn running_tasks(&self) -> Result<Vec<Task>, AppError> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {RAW_TASK_COLUMNS} FROM tasks WHERE state = 'running' ORDER BY position"
        ))?;
        let rows = statement.query_map([], row_task)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn active_task(&self) -> Result<Option<Task>, AppError> {
        // Recovery writes a checkpoint event and retains original local time.
        // Display/history queries instead use reconciled TASK_COLUMNS.
        self.conn
            .query_row(
                &format!(
                    "SELECT {RAW_TASK_COLUMNS} FROM tasks WHERE state = 'running'
                      ORDER BY updated_at DESC LIMIT 1"
                ),
                [],
                row_task,
            )
            .optional()
            .map_err(AppError::from)
    }

    pub fn tasks(&self) -> Result<Vec<Task>, AppError> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM tasks ORDER BY updated_at DESC"
        ))?;
        let rows = statement.query_map([], row_task)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(AppError::from)
    }

    pub fn session(&self, session_id: &str) -> Result<Option<SessionRecord>, AppError> {
        self.conn
            .query_row(
                "SELECT id, started_at, ended_at, end_reason, parallel FROM sessions WHERE id = ?1",
                params![session_id],
                row_session,
            )
            .optional()
            .map_err(AppError::from)
    }

    pub fn sessions(&self) -> Result<Vec<SessionRecord>, AppError> {
        let mut statement = self.conn.prepare(
            "SELECT id, started_at, ended_at, end_reason, parallel FROM sessions ORDER BY started_at DESC",
        )?;
        let rows = statement.query_map([], row_session)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(AppError::from)
    }

    /// History grouped by linked session, most recently active first.
    /// Sessions without stored timers are omitted.
    pub fn session_summaries(&self) -> Result<Vec<SessionSummary>, AppError> {
        let tasks = self.tasks()?;
        let session_of: HashMap<&str, &str> = tasks
            .iter()
            .map(|task| (task.id.as_str(), task.session_id.as_str()))
            .collect();
        // Session links in both directions, from continued timers.
        let mut continues: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        let mut continued_by: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        for task in &tasks {
            let Some(source) = task
                .continues_task_id
                .as_deref()
                .and_then(|id| session_of.get(id).copied())
            else {
                continue;
            };
            if source != task.session_id {
                continues
                    .entry(&task.session_id)
                    .or_default()
                    .insert(source);
                continued_by
                    .entry(source)
                    .or_default()
                    .insert(&task.session_id);
            }
        }
        let ids = |map: &HashMap<&str, BTreeSet<&str>>, id: &str| -> Vec<String> {
            map.get(id)
                .map(|set| set.iter().map(|id| (*id).to_owned()).collect())
                .unwrap_or_default()
        };

        let mut grouped: HashMap<String, Vec<Task>> = HashMap::new();
        for task in tasks.iter().cloned() {
            grouped
                .entry(task.session_id.clone())
                .or_default()
                .push(task);
        }
        let mut summaries: Vec<SessionSummary> = self
            .sessions()?
            .into_iter()
            .filter_map(|session| {
                let mut tasks = grouped.remove(&session.id)?;
                tasks.sort_by_key(|task| task.position);
                let continues_sessions = ids(&continues, &session.id);
                let continued_by_sessions = ids(&continued_by, &session.id);
                Some(SessionSummary {
                    session,
                    tasks,
                    continues_sessions,
                    continued_by_sessions,
                })
            })
            .collect();
        summaries.sort_by_key(|summary| std::cmp::Reverse(summary.last_activity()));
        Ok(summaries)
    }

    /// Stored timers of one session, ordered by timer number.
    pub fn session_tasks(&self, session_id: &str) -> Result<Vec<Task>, AppError> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM tasks WHERE session_id = ?1 ORDER BY position"
        ))?;
        let rows = statement.query_map(params![session_id], row_task)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(AppError::from)
    }

    /// Total time and number of stored timers in each series.
    pub fn series_totals(&self) -> Result<HashMap<String, SeriesTotal>, AppError> {
        let mut statement = self
            .conn
            .prepare("SELECT series_id, SUM(MAX(0, elapsed_ms - COALESCE((SELECT SUM(excluded_ms) FROM time_verifications WHERE task_id = tasks.id), 0))), COUNT(*) FROM tasks GROUP BY series_id")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                SeriesTotal {
                    total_ms: row.get(1)?,
                    sessions: row.get(2)?,
                },
            ))
        })?;
        rows.collect::<Result<_, _>>().map_err(AppError::from)
    }

    /// Total for one series; zero for a series with no stored timers.
    pub fn series_total(&self, series_id: &str) -> Result<SeriesTotal, AppError> {
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(MAX(0, elapsed_ms - COALESCE((SELECT SUM(excluded_ms) FROM time_verifications WHERE task_id = tasks.id), 0))), 0), COUNT(*) FROM tasks WHERE series_id = ?1",
                params![series_id],
                |row| {
                    Ok(SeriesTotal {
                        total_ms: row.get(0)?,
                        sessions: row.get(1)?,
                    })
                },
            )
            .map_err(AppError::from)
    }

    pub fn events(&self, task_id: &str) -> Result<Vec<Event>, AppError> {
        self.query_events(
            "SELECT id, task_id, kind, occurred_at, elapsed_ms, details, cause, related_task_id, sync_id
               FROM events WHERE task_id = ?1 ORDER BY id",
            task_id,
        )
    }

    /// Every event of every timer in a session, in insertion order.
    pub fn session_events(&self, session_id: &str) -> Result<Vec<Event>, AppError> {
        self.query_events(
            "SELECT e.id, e.task_id, e.kind, e.occurred_at, e.elapsed_ms, e.details, e.cause,
                    e.related_task_id, e.sync_id
               FROM events e JOIN tasks t ON t.id = e.task_id
              WHERE t.session_id = ?1 ORDER BY e.id",
            session_id,
        )
    }

    fn query_events(&self, sql: &str, key: &str) -> Result<Vec<Event>, AppError> {
        let mut statement = self.conn.prepare(sql)?;
        let rows = statement.query_map(params![key], |row| {
            let kind: String = row.get(2)?;
            let occurred_at: String = row.get(3)?;
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                kind,
                occurred_at,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, String>(8)?,
            ))
        })?;
        rows.map(|row| {
            let (
                id,
                task_id,
                kind,
                occurred_at,
                elapsed_ms,
                details,
                cause,
                related_task_id,
                sync_id,
            ) = row?;
            Ok(Event {
                id,
                sync_id,
                task_id,
                kind: EventKind::parse(&kind)?,
                occurred_at: parse_timestamp(occurred_at)?,
                elapsed_ms,
                details,
                cause: cause.as_deref().map(EventCause::parse).transpose()?,
                related_task_id,
            })
        })
        .collect()
    }
}

fn begin_verification(
    conn: &Connection,
    id: &str,
    at: DateTime<Utc>,
    elapsed: i64,
    reason: &str,
) -> Result<(), AppError> {
    conn.execute(
        "INSERT INTO time_verifications (task_id, started_at, elapsed_start_ms, reason, sync_id)
         SELECT ?1, ?2, ?3, ?4, ?5 WHERE NOT EXISTS
         (SELECT 1 FROM time_verifications WHERE task_id = ?1 AND ended_at IS NULL)",
        params![
            id,
            timestamp(&at),
            elapsed,
            reason,
            Uuid::new_v4().to_string()
        ],
    )?;
    Ok(())
}

fn close_verification(
    conn: &Connection,
    id: &str,
    at: DateTime<Utc>,
    elapsed: i64,
) -> Result<(), AppError> {
    conn.execute(
        "UPDATE time_verifications SET ended_at = ?2, elapsed_end_ms = ?3
         WHERE task_id = ?1 AND ended_at IS NULL",
        params![id, timestamp(&at), elapsed],
    )?;
    Ok(())
}

fn checkpoint(
    conn: &Connection,
    task_id: &str,
    at: DateTime<Utc>,
    elapsed_ms: i64,
) -> Result<(), AppError> {
    let changed = conn.execute(
        "UPDATE tasks SET elapsed_ms = ?2, updated_at = ?3
              WHERE id = ?1 AND state = 'running'",
        params![task_id, elapsed_ms.max(0), timestamp(&at)],
    )?;
    if changed != 1 {
        return Err(AppError::InvalidTransition(format!(
            "cannot checkpoint task {task_id}: it is not running"
        )));
    }
    Ok(())
}

/// Returns `true` for a missing or empty database (the schema must be
/// created) and `false` for a database at [`SCHEMA_VERSION`].
fn check_schema(path: &Path) -> Result<bool, AppError> {
    if std::fs::metadata(path).map_or(true, |meta| meta.len() == 0) {
        return Ok(true);
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let objects: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
        [],
        |row| row.get(0),
    )?;
    match (version, objects) {
        (5 | 6 | 7 | 8 | 9 | 10 | 11 | SCHEMA_VERSION, _) => Ok(false),
        (0, 0) => Ok(true),
        _ => Err(AppError::UnsupportedSchema {
            path: path.to_path_buf(),
            found: version,
            expected: SCHEMA_VERSION,
        }),
    }
}

fn create_schema(conn: &mut Connection) -> Result<(), AppError> {
    let tx = conn.transaction()?;
    tx.execute_batch(&format!(
        "CREATE TABLE sessions (
             id TEXT PRIMARY KEY NOT NULL,
             started_at TEXT NOT NULL,
             ended_at TEXT,
             end_reason TEXT CHECK (end_reason IN ({end_reasons})),
             CHECK ((ended_at IS NULL) = (end_reason IS NULL))
         );
         -- At most one session is open: the one belonging to the running app.
         CREATE UNIQUE INDEX one_open_session ON sessions((1)) WHERE ended_at IS NULL;

         CREATE TABLE tasks (
             id TEXT PRIMARY KEY NOT NULL,
             session_id TEXT NOT NULL REFERENCES sessions(id),
             position INTEGER NOT NULL CHECK (position >= 1),
             name TEXT NOT NULL DEFAULT '',
             notes TEXT NOT NULL DEFAULT '',
             state TEXT NOT NULL CHECK (state IN ({states})),
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL,
             completed_at TEXT,
             elapsed_ms INTEGER NOT NULL DEFAULT 0 CHECK (elapsed_ms >= 0),
             series_id TEXT NOT NULL,
             continues_task_id TEXT REFERENCES tasks(id) ON DELETE SET NULL,
             UNIQUE (session_id, position)
         );
         CREATE INDEX tasks_series ON tasks(series_id);
         -- The radio-group rule: at most one timer runs, across all sessions.
         CREATE UNIQUE INDEX one_running_task ON tasks((1)) WHERE state = 'running';
         CREATE INDEX tasks_updated_at ON tasks(updated_at DESC);

         CREATE TABLE events (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             kind TEXT NOT NULL CHECK (kind IN ({kinds})),
             cause TEXT CHECK (cause IN ({causes})),
             -- Deferred: a switch pauses the old timer (naming the new one)
             -- before the new timer's row is inserted in the same transaction.
             related_task_id TEXT REFERENCES tasks(id) ON DELETE SET NULL
                 DEFERRABLE INITIALLY DEFERRED,
             occurred_at TEXT NOT NULL,
             elapsed_ms INTEGER NOT NULL CHECK (elapsed_ms >= 0),
             details TEXT
         );
         CREATE INDEX events_task_id ON events(task_id, id);

         PRAGMA user_version = 5;",
        end_reasons = SessionEnd::sql_values(),
        states = TaskState::sql_values(),
        kinds = EventKind::sql_values(),
        causes = EventCause::sql_values(),
    ))?;
    tx.commit()?;
    Ok(())
}

/// Upgrade either supported legacy schema in one transaction.
fn migrate_schema(conn: &mut Connection) -> Result<(), AppError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == SCHEMA_VERSION {
        return Ok(());
    }
    let tx = conn.transaction()?;
    if version == 11 {
        tx.execute_batch(CREATE_LOCAL_SESSION_CHECKPOINTS)?;
        tx.execute_batch("PRAGMA user_version = 12;")?;
        tx.commit()?;
        return Ok(());
    }
    if version == 10 {
        tx.execute_batch(CREATE_SYNC_BINDING)?;
        tx.execute_batch(CREATE_LOCAL_SESSION_CHECKPOINTS)?;
        tx.execute_batch("PRAGMA user_version = 12;")?;
        tx.commit()?;
        return Ok(());
    }
    if version == 9 {
        tx.execute_batch(
            "CREATE TABLE sync_outbox (
                 operation_id TEXT PRIMARY KEY NOT NULL,
                 payload TEXT NOT NULL,
                 created_at TEXT NOT NULL
             );",
        )?;
        tx.execute_batch(CREATE_SYNC_BINDING)?;
        tx.execute_batch(CREATE_LOCAL_SESSION_CHECKPOINTS)?;
        tx.execute_batch("PRAGMA user_version = 12;")?;
        tx.commit()?;
        return Ok(());
    }
    if version == 8 {
        tx.execute_batch(
            "CREATE TABLE sync_local_handoffs (
                 singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                 session_id TEXT NOT NULL,
                 status TEXT NOT NULL CHECK (status IN ('pending', 'released')),
                 revision INTEGER NOT NULL CHECK (revision >= 0),
                 generation INTEGER NOT NULL CHECK (generation >= 0),
                 payload TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );
             CREATE TABLE sync_outbox (
                 operation_id TEXT PRIMARY KEY NOT NULL,
                 payload TEXT NOT NULL,
                 created_at TEXT NOT NULL
             );",
        )?;
        tx.execute_batch(CREATE_SYNC_BINDING)?;
        tx.execute_batch(CREATE_LOCAL_SESSION_CHECKPOINTS)?;
        tx.execute_batch("PRAGMA user_version = 12;")?;
        tx.commit()?;
        return Ok(());
    }
    if version == 5 {
        tx.execute_batch(
        "CREATE TABLE time_verifications (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             started_at TEXT NOT NULL,
             ended_at TEXT,
             elapsed_start_ms INTEGER NOT NULL CHECK (elapsed_start_ms >= 0),
             elapsed_end_ms INTEGER CHECK (elapsed_end_ms >= elapsed_start_ms),
             state TEXT NOT NULL DEFAULT 'unverified' CHECK (state IN ('unverified', 'confirmed', 'adjusted')),
             reason TEXT NOT NULL,
             evidence TEXT NOT NULL DEFAULT '',
             excluded_ranges TEXT NOT NULL DEFAULT '[]',
             excluded_ms INTEGER NOT NULL DEFAULT 0 CHECK (excluded_ms >= 0),
             CHECK ((ended_at IS NULL) = (elapsed_end_ms IS NULL)),
             CHECK (state = 'unverified' OR ended_at IS NOT NULL)
         );
         CREATE UNIQUE INDEX one_open_verification ON time_verifications(task_id) WHERE ended_at IS NULL;
         CREATE INDEX verification_task ON time_verifications(task_id);",
    )?;
    }
    if version == 5 || version == 6 {
        tx.execute_batch(
        "ALTER TABLE sessions ADD COLUMN parallel INTEGER NOT NULL DEFAULT 0 CHECK (parallel IN (0, 1));
         DROP INDEX one_running_task;
         CREATE INDEX running_tasks ON tasks(session_id) WHERE state = 'running';
         CREATE TRIGGER exclusive_timer_insert BEFORE INSERT ON tasks
         WHEN NEW.state = 'running' AND
              (SELECT parallel FROM sessions WHERE id = NEW.session_id) = 0 AND
              EXISTS (SELECT 1 FROM tasks WHERE session_id = NEW.session_id AND state = 'running')
         BEGIN SELECT RAISE(ABORT, 'session already has a running timer'); END;
         CREATE TRIGGER exclusive_timer_update BEFORE UPDATE OF state, session_id ON tasks
         WHEN NEW.state = 'running' AND
              (SELECT parallel FROM sessions WHERE id = NEW.session_id) = 0 AND
              EXISTS (SELECT 1 FROM tasks WHERE session_id = NEW.session_id AND state = 'running' AND id <> NEW.id)
         BEGIN SELECT RAISE(ABORT, 'session already has a running timer'); END;
         CREATE TRIGGER exclusive_session_update BEFORE UPDATE OF parallel ON sessions
         WHEN NEW.parallel = 0 AND
              (SELECT COUNT(*) FROM tasks WHERE session_id = NEW.id AND state = 'running') > 1
         BEGIN SELECT RAISE(ABORT, 'pause extra timers before switching modes'); END;
         PRAGMA user_version = 7;",
        )?;
    }
    // Stable sync identities are added only after the original event and
    // verification rows are intact. UUIDv5 makes independently migrated
    // copies of an older database agree on the same event identities.
    tx.execute_batch(
        "ALTER TABLE events ADD COLUMN sync_id TEXT NOT NULL DEFAULT '';
         ALTER TABLE time_verifications ADD COLUMN sync_id TEXT NOT NULL DEFAULT '';",
    )?;
    let legacy_events = {
        let mut statement = tx.prepare(
            "SELECT id, task_id, kind, occurred_at, elapsed_ms, details, cause, related_task_id
               FROM events ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (id, task_id, kind, occurred_at, elapsed_ms, details, cause, related) in legacy_events {
        let seed = format!(
            "legacy-event-v1/{task_id}/{id}/{kind}/{occurred_at}/{elapsed_ms}/{details:?}/{cause:?}/{related:?}"
        );
        let sync_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, seed.as_bytes()).to_string();
        tx.execute(
            "UPDATE events SET sync_id = ?2 WHERE id = ?1",
            params![id, sync_id],
        )?;
    }
    let legacy_verifications = {
        let mut statement = tx.prepare(
            "SELECT id, task_id, started_at, elapsed_start_ms, reason FROM time_verifications ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (id, task_id, started_at, elapsed_start, reason) in legacy_verifications {
        let seed =
            format!("legacy-verification-v1/{task_id}/{id}/{started_at}/{elapsed_start}/{reason}");
        let sync_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, seed.as_bytes()).to_string();
        tx.execute(
            "UPDATE time_verifications SET sync_id = ?2 WHERE id = ?1",
            params![id, sync_id],
        )?;
    }
    tx.execute_batch(
        "CREATE UNIQUE INDEX events_sync_id ON events(sync_id);
         CREATE UNIQUE INDEX verifications_sync_id ON time_verifications(sync_id);
         CREATE TABLE sync_local_handoffs (
             singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
             session_id TEXT NOT NULL,
             status TEXT NOT NULL CHECK (status IN ('pending', 'released')),
             revision INTEGER NOT NULL CHECK (revision >= 0),
             generation INTEGER NOT NULL CHECK (generation >= 0),
             payload TEXT NOT NULL,
             updated_at TEXT NOT NULL
         );
         CREATE TABLE sync_outbox (
             operation_id TEXT PRIMARY KEY NOT NULL,
             payload TEXT NOT NULL,
             created_at TEXT NOT NULL
         );",
    )?;
    tx.execute_batch(CREATE_SYNC_BINDING)?;
    tx.execute_batch(CREATE_LOCAL_SESSION_CHECKPOINTS)?;
    tx.execute_batch("PRAGMA user_version = 12;")?;
    tx.commit()?;
    Ok(())
}

const CREATE_SYNC_BINDING: &str = "CREATE TABLE sync_binding (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    server_url TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    bound_at TEXT NOT NULL
);";

const CREATE_LOCAL_SESSION_CHECKPOINTS: &str = "CREATE TABLE local_session_checkpoints (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    session_id TEXT NOT NULL,
    payload TEXT NOT NULL,
    updated_at TEXT NOT NULL
);";

fn portable_task(task: &Task) -> PortableTask {
    PortableTask {
        id: task.id.clone(),
        session_id: task.session_id.clone(),
        position: task.position,
        series_id: task.series_id.clone(),
        continues_task_id: task.continues_task_id.clone(),
        name: task.name.clone(),
        notes: task.notes.clone(),
        state: task.state,
        created_at: task.created_at,
        updated_at: task.updated_at,
        completed_at: task.completed_at,
        elapsed_ms: task.elapsed_ms,
    }
}

fn encode_excluded_ranges(ranges: &[(DateTime<Utc>, DateTime<Utc>)]) -> Result<String, AppError> {
    let encoded = ranges
        .iter()
        .map(|(start, end)| [timestamp(start), timestamp(end)])
        .collect::<Vec<_>>();
    serde_json::to_string(&encoded)
        .map_err(|error| AppError::InvalidPortableHistory(error.to_string()))
}

fn validate_portable_history(history: &PortableHistory) -> Result<(), AppError> {
    if history.format_version != 1 {
        return Err(AppError::InvalidPortableHistory(format!(
            "unsupported format version {}",
            history.format_version
        )));
    }
    let mut sessions = HashMap::new();
    for session in &history.sessions {
        if session.id.trim().is_empty() || session.ended_at < session.started_at {
            return Err(AppError::InvalidPortableHistory(
                "session identity or timestamps are invalid".into(),
            ));
        }
        if sessions.insert(session.id.as_str(), session).is_some() {
            return Err(AppError::InvalidPortableHistory(
                "duplicate session identity".into(),
            ));
        }
    }
    let mut tasks = HashMap::new();
    let mut positions = HashSet::new();
    for task in &history.tasks {
        if task.id.trim().is_empty()
            || task.position < 1
            || task.elapsed_ms < 0
            || task.state == TaskState::Running
            || !sessions.contains_key(task.session_id.as_str())
            || !positions.insert((task.session_id.as_str(), task.position))
        {
            return Err(AppError::InvalidPortableHistory(format!(
                "timer {} has an invalid identity, state, position, duration, or session",
                task.id
            )));
        }
        if tasks.insert(task.id.as_str(), task).is_some() {
            return Err(AppError::InvalidPortableHistory(
                "duplicate timer identity".into(),
            ));
        }
    }
    let mut event_ids = HashSet::new();
    let mut event_positions = HashSet::new();
    for event in &history.events {
        let Some(task) = tasks.get(event.task_id.as_str()) else {
            return Err(AppError::InvalidPortableHistory(format!(
                "event {} references a missing timer",
                event.sync_id
            )));
        };
        if event.sync_id.trim().is_empty()
            || event.elapsed_ms < 0
            || event.session_position < 0
            || !event_ids.insert(event.sync_id.as_str())
            || !event_positions.insert((task.session_id.as_str(), event.session_position))
        {
            return Err(AppError::InvalidPortableHistory(format!(
                "event {} has an invalid identity, position, or duration",
                event.sync_id
            )));
        }
    }
    for session in history.sessions.iter().map(|session| session.id.as_str()) {
        let mut positions = history
            .events
            .iter()
            .filter(|event| {
                tasks
                    .get(event.task_id.as_str())
                    .is_some_and(|task| task.session_id == session)
            })
            .map(|event| event.session_position)
            .collect::<Vec<_>>();
        positions.sort_unstable();
        if positions
            .iter()
            .enumerate()
            .any(|(expected, position)| *position != expected as i64)
        {
            return Err(AppError::InvalidPortableHistory(format!(
                "session {session} has a gap or duplicate in event order"
            )));
        }
    }
    let mut verification_ids = HashSet::new();
    for verification in &history.verifications {
        if !tasks.contains_key(verification.task_id.as_str())
            || verification.sync_id.trim().is_empty()
            || verification.elapsed_start_ms < 0
            || verification
                .elapsed_end_ms
                .is_some_and(|end| end < verification.elapsed_start_ms)
            || verification.ended_at.is_some() != verification.elapsed_end_ms.is_some()
            || !verification_ids.insert(verification.sync_id.as_str())
        {
            return Err(AppError::InvalidPortableHistory(format!(
                "verification {} has an invalid identity, timer, or boundary",
                verification.sync_id
            )));
        }
        let mut previous_end = verification.started_at;
        for (start, end) in &verification.excluded_ranges {
            if *start < previous_end
                || *end <= *start
                || verification.ended_at.is_some_and(|ended| *end > ended)
                || verification.state != crate::verification::VerificationState::Adjusted
            {
                return Err(AppError::InvalidPortableHistory(format!(
                    "verification {} has invalid exclusion ranges",
                    verification.sync_id
                )));
            }
            previous_end = *end;
        }
        if verification.excluded_ms < 0 {
            return Err(AppError::InvalidPortableHistory(format!(
                "verification {} has a negative exclusion total",
                verification.sync_id
            )));
        }
    }
    Ok(())
}

fn conversion_error(index: usize, error: AppError) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(error))
}

fn row_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
    let created_at: String = row.get(6)?;
    let updated_at: String = row.get(7)?;
    let completed_at: Option<String> = row.get(8)?;
    Ok(Task {
        id: row.get(0)?,
        session_id: row.get(1)?,
        position: row.get(2)?,
        name: row.get(3)?,
        notes: row.get(4)?,
        state: TaskState::parse(&row.get::<_, String>(5)?)
            .map_err(|error| conversion_error(5, error))?,
        created_at: parse_timestamp(created_at).map_err(|error| conversion_error(6, error))?,
        updated_at: parse_timestamp(updated_at).map_err(|error| conversion_error(7, error))?,
        completed_at: completed_at
            .map(parse_timestamp)
            .transpose()
            .map_err(|error| conversion_error(8, error))?,
        elapsed_ms: row.get(9)?,
        series_id: row.get(10)?,
        continues_task_id: row.get(11)?,
    })
}

fn row_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    let started_at: String = row.get(1)?;
    let ended_at: Option<String> = row.get(2)?;
    let end_reason: Option<String> = row.get(3)?;
    Ok(SessionRecord {
        parallel: row.get(4)?,
        id: row.get(0)?,
        started_at: parse_timestamp(started_at).map_err(|error| conversion_error(1, error))?,
        ended_at: ended_at
            .map(parse_timestamp)
            .transpose()
            .map_err(|error| conversion_error(2, error))?,
        end_reason: end_reason
            .as_deref()
            .map(SessionEnd::parse)
            .transpose()
            .map_err(|error| conversion_error(3, error))?,
    })
}

pub fn default_database_path() -> PathBuf {
    if let Some(path) = std::env::var_os("LBX_TIMER_DB") {
        return PathBuf::from(path);
    }
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(data_home).join("lbx-timer/timer.sqlite3");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".local/share/lbx-timer/timer.sqlite3");
    }
    PathBuf::from("lbx-timer.sqlite3")
}
