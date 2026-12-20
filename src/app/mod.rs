//! Application state and update logic. Views live in [`view`]; pure text
//! formatting in [`format`]; sizes and styles in [`metrics`] and [`style`].

mod diagnostics;
mod format;
mod metrics;
mod style;
#[cfg(test)]
mod tests;
mod view;

use crate::app::metrics::*;
use chrono::{DateTime, Utc};
use iced::widget::text_editor;
use iced::{time, Subscription, Task as IcedTask};
use lbx_timer::breakdown::Segment;
use lbx_timer::provider::{
    self, DiscoveryEnv, HubstaffSnapshot, HubstaffStatus, ObserverConfig, ProviderError,
    HUBSTAFF_FRESHNESS, HUBSTAFF_POLL_INTERVAL,
};
use lbx_timer::storage::{timer_label, SyncBinding};
use lbx_timer::sync::{
    PortableHandoff, SyncCommand, SyncHandoffRequest, SyncHandoffRequestStatus, SyncWorkspace,
};
use lbx_timer::sync_client::{
    configure_sync_server_with_config, preview_sync_server, PocketBaseClient, SyncClientError,
    SyncConfig, PERSONAL_WORKSPACE_ID,
};
use lbx_timer::sync_diagnostics::{
    SyncDiagnosticClass, SyncDiagnosticError, SyncDiagnosticOperation, SyncDiagnosticReason,
    SyncDiagnosticStage, SyncDiagnostics,
};
use lbx_timer::verification::{self, TimeVerification, VerificationResult, VerificationState};
use lbx_timer::{
    default_database_path, AppData, AppError, LoadMode, LogEntry, SeriesTotal, SessionSummary,
    Task as DbTask, Timer, TimerEngine, TimerState,
};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use uuid::Uuid;

const SYNC_HANDOFF_REQUEST_POLL_INTERVAL: Duration = Duration::from_secs(2);

// A Wayland size request can complete synchronously. iced 0.14 ignores the
// returned size, leaving its drawing and input viewport at the old dimensions.
fn replace_window(
    previous: iced::window::Id,
    size: iced::Size,
    maximized: bool,
) -> (iced::window::Id, IcedTask<Message>) {
    let (next, opened) = iced::window::open(iced::window::Settings {
        size,
        maximized,
        exit_on_close_request: false,
        ..Default::default()
    });
    (next, opened.then(move |_| iced::window::close(previous)))
}

/// Run the desktop app.
pub fn run() -> iced::Result {
    iced::application(App::new, App::update, App::view)
        .title(|_: &App| "LBX Timer".to_owned())
        .theme(|_: &App| iced::Theme::Dark)
        .subscription(App::subscription)
        .window_size(WINDOW_SIZE)
        .exit_on_close_request(false)
        // iced 0.14's GPU renderer draws multisampled canvas meshes (the row
        // icons) at stale positions inside scrolled content, leaving fixed
        // and duplicated icons. Text and quads antialias on their own, so
        // turning MSAA off only affects the icons' triangle edges.
        .antialiasing(false)
        .run()
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    OpenSettings,
    CloseSettings,
    SettingsServerChanged(String),
    TestSettingsConnection,
    SettingsConnectionTested {
        request_id: u64,
        server_url: String,
        result: Result<SyncWorkspace, SyncClientError>,
    },
    SaveEnableSync,
    SyncNow,
    ResumeSharedSession,
    RetryHandoffRequest,
    HandoffRequestSent {
        epoch: u64,
        request_id: String,
        owner_host_id: String,
        generation: u64,
        session_id: Option<String>,
        result: Result<SyncHandoffRequest, SyncClientError>,
    },
    HandoffRequestStatusFetched {
        epoch: u64,
        request_id: String,
        result: Result<Option<SyncHandoffRequest>, SyncClientError>,
    },
    OwnerHandoffRequestFetched {
        owner_host_id: String,
        generation: u64,
        result: Result<Option<SyncHandoffRequest>, SyncClientError>,
    },
    SyncFetched(Result<SyncWorkspace, SyncClientError>),
    SyncCommandFinished {
        action: Box<SyncCommandAction>,
        operation_id: String,
        result: Result<SyncWorkspace, SyncClientError>,
    },
    HubstaffVerificationChecked(Vec<VerificationResult>),
    HubstaffPolled {
        request_id: u64,
        start_intent: Option<u64>,
        result: Result<HubstaffSnapshot, ProviderError>,
    },
    CloseRequested(iced::window::Id),
    ToggleMiniMode,
    ExitMiniMode,
    ToggleMiniTimerPicker,
    MiniWindowReady(iced::window::Id, iced::Size, bool),
    /// Start or resume a timer, pausing the one that is running.
    Start(String),
    /// Pause the running timer.
    Pause(Option<String>),
    SetParallel(bool),
    EndSession,
    AddTimer,
    RemoveTimer(String),
    /// Show a timer of the current session in the clock card and Details.
    FocusTimer(String),
    /// Select a stored task from history for Details.
    SelectTask(String),
    ToggleSession(String),
    /// Expand a linked session in history.
    RevealSession(String),
    /// Resume an earlier session: continue its timers in the current session.
    ResumeSession(String),
    ConfirmResume(LoadMode),
    CancelResume,
    RequestTimerMove(String),
    ConfirmTimerMove,
    CancelTimerMove,
    OpenReport(String),
    RefreshReport,
    CloseReport,
    CopyReport,
    ToggleReportRecordings,
    NameChanged(String),
    NotesEdited(text_editor::Action),
    SaveDetails,
    ToggleDetails,
    ToggleHistory,
    DismissNotice,
}

#[derive(Debug, Clone)]
enum SyncCommandAction {
    ClaimForStart(String),
    ClaimForEnd,
    MergeHistory(Option<String>),
    Replay(SyncCommand),
    Pause {
        handoff: PortableHandoff,
        close_window: Option<iced::window::Id>,
    },
    EndSession(String),
}

struct App {
    engine: Option<TimerEngine>,
    startup_error: Option<String>,
    diagnostics: Option<diagnostics::Diagnostics>,
    sync_diagnostics: Option<SyncDiagnostics>,
    error_message: Option<String>,
    notice: Option<String>,
    history: Vec<SessionSummary>,
    /// Segments of expanded history sessions, keyed by session key.
    breakdowns: HashMap<String, Vec<Segment>>,
    expanded_sessions: HashSet<String>,
    /// Timer of the current session shown in the clock card.
    focused_id: Option<String>,
    /// Timer or stored task edited in Details.
    selected_id: Option<String>,
    /// Readable log of the selected timer's events.
    selected_log: Vec<LogEntry>,
    /// Time of each piece of work across sessions, keyed by series.
    series_totals: HashMap<String, SeriesTotal>,
    name: String,
    notes: text_editor::Content,
    mini_mode: bool,
    mini_picker_open: bool,
    full_window: Option<(iced::window::Id, iced::Size, bool)>,
    details_expanded: bool,
    history_expanded: bool,
    /// Session waiting for the user to choose how to resume it.
    pending_resume: Option<String>,
    pending_timer_move: Option<String>,
    report: Option<ReportState>,
    monotonic_start: Instant,
    observer_config: ObserverConfig,
    hubstaff_status: Option<HubstaffStatus>,
    hubstaff_last_success: Option<Instant>,
    hubstaff_verified_checkpoints: Vec<(String, DateTime<Utc>, i64)>,
    time_verifications: Vec<TimeVerification>,
    verification_check_pending: bool,
    verification_last_check: Option<Instant>,
    hubstaff_audit_path: Option<std::path::PathBuf>,
    hubstaff_poll_pending: bool,
    hubstaff_poll_id: u64,
    hubstaff_last_poll_started: Option<Instant>,
    hubstaff_ready: bool,
    hubstaff_poll_failures: u32,
    hubstaff_retry_after: Option<Instant>,
    pending_start: Option<(String, u64)>,
    start_intent_generation: u64,
    /// Session that may start once when Hubstaff is first confirmed tracking.
    hubstaff_startup_follow: Option<String>,
    hubstaff_pause_retry: bool,
    hubstaff_pause_reason: Option<String>,
    hubstaff_pause_boundary: Option<(DateTime<Utc>, u64)>,
    hubstaff_resume_candidate: Option<HubstaffResumeCandidate>,
    hubstaff_resume_target: Option<HubstaffResumeTarget>,
    sync_ui_enabled: bool,
    sync_config: Option<SyncConfig>,
    sync_client: Option<PocketBaseClient>,
    sync_workspace: Option<SyncWorkspace>,
    sync_status: String,
    sync_error: Option<String>,
    sync_last_success: Option<DateTime<Utc>>,
    sync_busy: bool,
    sync_initial_check: bool,
    pending_sync_start: Option<String>,
    handoff_request: Option<SyncHandoffRequest>,
    handoff_request_session_id: Option<String>,
    handoff_request_epoch: u64,
    handoff_request_id: Option<String>,
    handoff_request_owner_id: Option<String>,
    handoff_request_generation: Option<u64>,
    handoff_request_busy: bool,
    handoff_request_next_poll: Option<Instant>,
    handoff_request_error: Option<String>,
    owner_handoff_request_poll_pending: bool,
    owner_handoff_request_next_poll: Option<Instant>,
    settings_open: bool,
    settings_server_url: String,
    settings_status: Option<String>,
    settings_test_pending: bool,
    settings_test_request_id: u64,
    settings_tested_url: Option<String>,
    settings_test_succeeded: bool,
    saved_sync_config: Option<SyncConfig>,
    explicit_database: bool,
}

#[derive(Debug, Clone)]
struct HubstaffResumeCandidate {
    session_id: String,
    timer_ids: Vec<String>,
}

struct ReportState {
    source_id: String,
    data: lbx_timer::report::SessionReport,
    generated_at: DateTime<Utc>,
    unverified: bool,
    show_recordings: bool,
}

#[derive(Debug, Clone)]
struct HubstaffResumeTarget {
    session_id: String,
    timer_ids: Vec<String>,
    armed_after_poll_id: u64,
    reason: &'static str,
}

fn command_diagnostic_operation(command: &SyncCommand) -> SyncDiagnosticOperation {
    match command {
        SyncCommand::Merge { .. } => SyncDiagnosticOperation::Merge,
        SyncCommand::Claim { .. } => SyncDiagnosticOperation::Claim,
        SyncCommand::Pause { .. } => SyncDiagnosticOperation::Pause,
        SyncCommand::EndSession { .. } => SyncDiagnosticOperation::EndSession,
    }
}

fn action_diagnostic_operation(action: &SyncCommandAction) -> SyncDiagnosticOperation {
    match action {
        SyncCommandAction::ClaimForStart(_) | SyncCommandAction::ClaimForEnd => {
            SyncDiagnosticOperation::Claim
        }
        SyncCommandAction::MergeHistory(_) => SyncDiagnosticOperation::Merge,
        SyncCommandAction::Replay(command) => command_diagnostic_operation(command),
        SyncCommandAction::Pause { .. } => SyncDiagnosticOperation::Pause,
        SyncCommandAction::EndSession(_) => SyncDiagnosticOperation::EndSession,
    }
}

impl App {
    pub(crate) fn new() -> Self {
        let config = provider::discover(DiscoveryEnv::from_process());
        let args = std::env::args().skip(1).collect::<Vec<_>>();
        let path = database_path_from_args();
        let explicit_database = args.iter().any(|arg| arg == "--db");
        let explicitly_enabled = args.iter().any(|arg| arg == "--sync");
        let preflight =
            AppData::open(&path).and_then(|db| Ok((db.has_sync_state()?, db.sync_destination()?)));
        let loaded_sync = SyncConfig::load();
        let (sync_config, sync_load_error) = match loaded_sync {
            Ok(config) => (config, None),
            Err(error) => (None, Some(error.to_string())),
        };
        let saved_sync_config = sync_config.clone();
        let mut startup_error = preflight.as_ref().err().map(ToString::to_string);
        let (has_sync_state, stored_binding) = preflight.unwrap_or((false, None));
        let sync_choice = sync_startup_decision(
            explicit_database,
            explicitly_enabled,
            sync_config.is_some(),
            has_sync_state,
        );
        let sync_enabled = match sync_choice {
            Ok(enabled) => enabled,
            Err(message) => {
                startup_error.get_or_insert_with(|| message.to_owned());
                false
            }
        };
        let mut selected_config = if sync_enabled { sync_config } else { None };
        if sync_enabled && startup_error.is_none() {
            if let Some(config) = selected_config.as_ref() {
                let binding = SyncBinding {
                    server_url: config.server_url.clone(),
                    workspace_id: config.workspace_id.clone(),
                    account_id: String::new(),
                    host_id: config.host_id.clone(),
                };
                if stored_binding
                    .as_ref()
                    .is_some_and(|stored| !stored.same_destination(&binding))
                {
                    startup_error = Some(
                        "This database is bound to another sync destination. Its local sync state was not opened.".into(),
                    );
                } else if let Err(error) = AppData::open(&path).and_then(|mut db| {
                    db.bind_sync_destination(&binding)?;
                    Ok(())
                }) {
                    startup_error = Some(error.to_string());
                }
            }
        }
        let sync_enabled = sync_enabled && startup_error.is_none();
        let (sync_client, sync_client_error) =
            match selected_config.clone().filter(|_| sync_enabled) {
                Some(config) => match PocketBaseClient::from_config(config) {
                    Ok(client) => (Some(client), None),
                    Err(error) => (None, Some(error.to_string())),
                },
                None => (None, None),
            };
        let mut app =
            Self::at_path_with_startup_error(path.clone(), config, sync_enabled, startup_error);
        let has_initial_sync_error = sync_load_error.is_some() || sync_client_error.is_some();
        app.sync_config = selected_config.take().filter(|_| sync_enabled);
        app.sync_client = sync_client;
        app.sync_status = if app.startup_error.is_some() || app.sync_error.is_some() {
            "Sync failed".into()
        } else if app.sync_config.is_none() {
            "Sync off".into()
        } else if app.sync_client.is_some() {
            "Checking…".into()
        } else {
            "Sync failed".into()
        };
        app.sync_error = sync_load_error.or(sync_client_error);
        if has_initial_sync_error {
            app.record_sync_diagnostic_failure(
                SyncDiagnosticStage::Runtime,
                SyncDiagnosticOperation::Fetch,
                SyncDiagnosticError::new(SyncDiagnosticClass::Configuration),
            );
        }
        app.sync_initial_check = app.sync_client.is_some();
        app.saved_sync_config = saved_sync_config;
        app.explicit_database = explicit_database;
        app.diagnostics = Some(diagnostics::Diagnostics::beside_database(path));
        let observer = match &app.observer_config {
            ObserverConfig::Hubstaff(_) => "cli",
            ObserverConfig::Unavailable(_) => "unavailable",
            ObserverConfig::Standalone => "standalone",
        };
        app.diagnose(format_args!(
            "boot version={} observer={observer} startup_armed={} database_ready={}",
            env!("CARGO_PKG_VERSION"),
            app.hubstaff_startup_follow.is_some(),
            app.engine.is_some(),
        ));
        app
    }

    #[cfg(test)]
    pub(crate) fn at_path(path: std::path::PathBuf) -> Self {
        Self::at_path_with_observer(path, ObserverConfig::Standalone)
    }

    #[cfg(test)]
    pub(crate) fn at_path_with_observer(
        path: std::path::PathBuf,
        observer_config: ObserverConfig,
    ) -> Self {
        Self::at_path_with_sync(path, observer_config, false)
    }

    #[cfg(test)]
    pub(crate) fn at_path_with_sync(
        path: std::path::PathBuf,
        observer_config: ObserverConfig,
        sync_enabled: bool,
    ) -> Self {
        Self::at_path_with_startup_error(path, observer_config, sync_enabled, None)
    }

    fn at_path_with_startup_error(
        path: std::path::PathBuf,
        observer_config: ObserverConfig,
        sync_enabled: bool,
        startup_error: Option<String>,
    ) -> Self {
        let hubstaff_status = match &observer_config {
            ObserverConfig::Standalone => None,
            ObserverConfig::Hubstaff(_) => Some(HubstaffStatus::Checking),
            ObserverConfig::Unavailable(reason) => Some(HubstaffStatus::Unavailable {
                reason: reason.clone(),
            }),
        };
        let mut app = Self {
            engine: None,
            startup_error: startup_error.clone(),
            diagnostics: None,
            sync_diagnostics: Some(SyncDiagnostics::beside_database(&path)),
            error_message: None,
            notice: None,
            history: Vec::new(),
            breakdowns: HashMap::new(),
            expanded_sessions: HashSet::new(),
            focused_id: None,
            selected_id: None,
            selected_log: Vec::new(),
            series_totals: HashMap::new(),
            name: String::new(),
            notes: text_editor::Content::new(),
            mini_mode: false,
            mini_picker_open: false,
            full_window: None,
            details_expanded: false,
            history_expanded: false,
            pending_resume: None,
            pending_timer_move: None,
            report: None,
            monotonic_start: Instant::now(),
            observer_config,
            hubstaff_status,
            hubstaff_last_success: None,
            hubstaff_verified_checkpoints: Vec::new(),
            time_verifications: Vec::new(),
            verification_check_pending: false,
            verification_last_check: None,
            hubstaff_audit_path: verification::audit_log_path(),
            hubstaff_poll_pending: false,
            hubstaff_poll_id: 0,
            hubstaff_last_poll_started: None,
            hubstaff_ready: false,
            hubstaff_poll_failures: 0,
            hubstaff_retry_after: None,
            pending_start: None,
            start_intent_generation: 0,
            hubstaff_startup_follow: None,
            hubstaff_pause_retry: false,
            hubstaff_pause_reason: None,
            hubstaff_pause_boundary: None,
            hubstaff_resume_candidate: None,
            hubstaff_resume_target: None,
            sync_ui_enabled: sync_enabled,
            sync_config: None,
            sync_client: None,
            sync_workspace: None,
            sync_status: if sync_enabled {
                "Set up sync".into()
            } else {
                "Sync off".into()
            },
            sync_error: None,
            sync_last_success: None,
            sync_busy: false,
            sync_initial_check: false,
            pending_sync_start: None,
            handoff_request: None,
            handoff_request_session_id: None,
            handoff_request_epoch: 0,
            handoff_request_id: None,
            handoff_request_owner_id: None,
            handoff_request_generation: None,
            handoff_request_busy: false,
            handoff_request_next_poll: None,
            handoff_request_error: None,
            owner_handoff_request_poll_pending: false,
            owner_handoff_request_next_poll: None,
            settings_open: false,
            settings_server_url: String::new(),
            settings_status: None,
            settings_test_pending: false,
            settings_test_request_id: 0,
            settings_tested_url: None,
            settings_test_succeeded: false,
            saved_sync_config: None,
            explicit_database: false,
        };
        if startup_error.is_some() {
            return app;
        }
        let booted = AppData::open(&path)
            .map_err(lbx_timer::TimerError::from)
            .and_then(|db| {
                if sync_enabled {
                    TimerEngine::boot_synced(db, Utc::now(), app.mono_ms())
                } else {
                    TimerEngine::boot(db, Utc::now(), app.mono_ms())
                }
            });
        match booted {
            Ok(engine) => {
                app.notice = engine.notice().map(str::to_owned);
                let should_follow_hubstaff_startup = !engine.restored_from_checkpoint();
                app.engine = Some(engine);
                if should_follow_hubstaff_startup
                    && matches!(&app.observer_config, ObserverConfig::Hubstaff(_))
                {
                    app.hubstaff_startup_follow = app.current_session_id().map(str::to_owned);
                }
                app.refresh_history();
                if let Some(id) = app.focused_timer().map(|timer| timer.id.clone()) {
                    app.focus(id);
                }
                app.refresh_events();
            }
            Err(error) => {
                app.startup_error = Some(format!("Could not open {}\n\n{error}", path.display()));
            }
        }
        app
    }

    fn diagnose(&self, message: std::fmt::Arguments<'_>) {
        if let Some(log) = &self.diagnostics {
            if let Err(error) = log.record(message) {
                eprintln!("Could not write LBX Hubstaff diagnostics: {error}");
            }
        }
    }

    fn record_sync_failure(
        &self,
        stage: SyncDiagnosticStage,
        operation: SyncDiagnosticOperation,
        error: &SyncClientError,
    ) {
        self.record_sync_diagnostic_failure(stage, operation, SyncDiagnosticError::from(error));
    }

    fn record_sync_diagnostic_failure(
        &self,
        stage: SyncDiagnosticStage,
        operation: SyncDiagnosticOperation,
        failure: SyncDiagnosticError,
    ) {
        if self.sync_diagnostics.as_ref().is_some_and(|diagnostics| {
            diagnostics
                .record_failure(stage, operation, failure)
                .is_err()
        }) {
            eprintln!("Could not write LBX sync diagnostics.");
        }
    }

    fn record_sync_recovery(&self, stage: SyncDiagnosticStage, operation: SyncDiagnosticOperation) {
        if self
            .sync_diagnostics
            .as_ref()
            .is_some_and(|diagnostics| diagnostics.record_recovery(stage, operation).is_err())
        {
            eprintln!("Could not write LBX sync diagnostics.");
        }
    }

    fn record_sync_resolution(
        &self,
        stage: SyncDiagnosticStage,
        operation: SyncDiagnosticOperation,
    ) {
        if self
            .sync_diagnostics
            .as_ref()
            .is_some_and(|diagnostics| diagnostics.record_resolution(stage, operation).is_err())
        {
            eprintln!("Could not write LBX sync diagnostics.");
        }
    }

    pub(crate) fn mono_ms(&self) -> u64 {
        self.monotonic_start
            .elapsed()
            .as_millis()
            .min(u64::MAX as u128) as u64
    }

    pub(crate) fn now_and_mono(&self) -> (DateTime<Utc>, u64) {
        (Utc::now(), self.mono_ms())
    }

    /// The timer shown in the clock card: the focused one if it is still in
    /// the session, otherwise the running one, otherwise the first.
    pub(crate) fn focused_timer(&self) -> Option<&Timer> {
        let engine = self.engine.as_ref()?;
        self.focused_id
            .as_deref()
            .and_then(|id| engine.timer(id))
            .or_else(|| engine.running())
            .or_else(|| engine.timers().first())
    }

    pub(crate) fn current_session_id(&self) -> Option<&str> {
        self.engine
            .as_ref()
            .map(|engine| engine.session().id.as_str())
    }

    pub(crate) fn in_current_session(&self, task_id: &str) -> bool {
        self.engine
            .as_ref()
            .is_some_and(|engine| engine.session().contains(task_id))
    }

    pub(crate) fn history_session(&self, session_id: &str) -> Option<&SessionSummary> {
        self.history
            .iter()
            .find(|summary| summary.id() == session_id)
    }

    pub(crate) fn history_task(&self, task_id: &str) -> Option<&DbTask> {
        self.history
            .iter()
            .flat_map(|summary| summary.tasks.iter())
            .find(|task| task.id == task_id)
    }

    pub(crate) fn refresh_history(&mut self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        match engine.time_verifications() {
            Ok(intervals) => self.time_verifications = intervals,
            Err(error) => self.error_message = Some(error.to_string()),
        }
        match engine.series_totals() {
            Ok(totals) => self.series_totals = totals,
            Err(error) => self.error_message = Some(error.to_string()),
        }
        match engine.session_history() {
            Ok(history) => self.history = history,
            Err(error) => {
                self.error_message = Some(error.to_string());
                return;
            }
        }
        self.breakdowns.clear();
        for summary in &self.history {
            let id = summary.id();
            if !self.expanded_sessions.contains(id) {
                continue;
            }
            match engine.session_segments(id) {
                Ok(segments) => {
                    self.breakdowns.insert(id.to_owned(), segments);
                }
                Err(error) => self.error_message = Some(error.to_string()),
            }
        }
        let live: HashSet<&str> = self.history.iter().map(SessionSummary::id).collect();
        self.expanded_sessions
            .retain(|id| live.contains(id.as_str()));
    }

    /// Load the name and notes of the selected timer or task into the form.
    /// Its event log is loaded by [`Self::refresh_events`].
    pub(crate) fn load_selected(&mut self) {
        let Some(id) = self.selected_id.clone() else {
            self.name.clear();
            self.notes = text_editor::Content::new();
            return;
        };
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        if let Some(timer) = engine.timer(&id) {
            self.name = timer.name.clone();
            self.notes = text_editor::Content::with_text(&timer.notes);
        } else if let Ok(Some(task)) = engine.task(&id) {
            self.name = task.name.clone();
            self.notes = text_editor::Content::with_text(&task.notes);
        }
    }

    /// "Timer N" for the selected timer or stored task.
    pub(crate) fn default_name(&self) -> String {
        let Some(id) = self.selected_id.as_deref() else {
            return "Name".to_owned();
        };
        let engine = self.engine.as_ref();
        engine
            .and_then(|engine| engine.timer(id))
            .map(|timer| timer_label("", timer.number))
            .or_else(|| {
                self.history_task(id)
                    .map(|task| timer_label("", task.position))
            })
            .unwrap_or_else(|| "Name".to_owned())
    }

    pub(crate) fn focus(&mut self, timer_id: String) {
        self.focused_id = Some(timer_id.clone());
        self.selected_id = Some(timer_id);
        self.load_selected();
    }

    pub(crate) fn set_error(&mut self, error: impl std::fmt::Display) {
        self.error_message = Some(error.to_string());
    }

    pub(crate) fn save_details(&mut self) -> bool {
        let Some(task_id) = self.selected_id.clone() else {
            return true;
        };
        if self.sync_enabled()
            && !self.sync_control_held()
            && self
                .engine
                .as_ref()
                .is_some_and(|engine| engine.session().has_recorded_time())
        {
            return true;
        }
        let Some(engine) = self.engine.as_mut() else {
            return true;
        };
        // Only timers of the current session are editable; past timers are
        // a record and shown read-only.
        if engine.timer(&task_id).is_none() {
            return true;
        }
        match engine.update_name_notes(&task_id, &self.name, &self.notes.text()) {
            Ok(()) => {
                self.error_message = None;
                true
            }
            Err(error) => {
                self.error_message = Some(error.to_string());
                false
            }
        }
    }

    pub(crate) fn refresh_events(&mut self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let Some(id) = self.selected_id.as_deref() else {
            self.selected_log.clear();
            return;
        };
        match engine.event_log(id) {
            Ok(log) => self.selected_log = log,
            Err(error) => self.error_message = Some(error.to_string()),
        }
    }

    fn open_report(&mut self, source_id: String, show_recordings: bool) {
        self.tick();
        self.refresh_history();
        let generated_at = Utc::now();
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        match engine.session_report(&source_id, generated_at) {
            Ok(Some(data)) => {
                let unverified = self.time_verifications.iter().any(|interval| {
                    interval.state == VerificationState::Unverified
                        && data.contains_task(&interval.task_id)
                });
                self.report = Some(ReportState {
                    source_id,
                    data,
                    generated_at,
                    unverified,
                    show_recordings,
                });
            }
            Ok(None) => self.set_error("The selected session is no longer available."),
            Err(error) => self.set_error(error),
        }
    }

    fn report_text(&self) -> Option<String> {
        self.report.as_ref().map(|report| {
            format::session_report_text(&report.data, report.generated_at, report.unverified)
        })
    }

    /// Show the current session's first timer, with nothing left over from
    /// what was shown before: used after the session changes.
    pub(crate) fn reset_to_current_session(&mut self) {
        self.cancel_local_hubstaff_automation("session_reset");
        self.pending_resume = None;
        self.pending_timer_move = None;
        self.notice = None;
        if let Some(engine) = self.engine.as_mut() {
            engine.clear_notice();
        }
        let first = self
            .engine
            .as_ref()
            .and_then(|engine| engine.timers().first())
            .map(|timer| timer.id.clone());
        self.focused_id = None;
        self.selected_id = None;
        match first {
            Some(id) => self.focus(id),
            None => self.load_selected(),
        }
    }

    pub(crate) fn load_into_session(&mut self, session_id: String, mode: LoadMode) {
        if !self.require_sync_session_editable() {
            return;
        }
        self.cancel_pending_start();
        self.cancel_local_hubstaff_automation("load_session");
        if !self.flush_pending_hubstaff_pause() {
            return;
        }
        if !self.save_details() {
            return;
        }
        let mut loaded = Vec::new();
        let ok = self.run(|engine, now, mono| {
            loaded = engine.load_session(&session_id, mode, now, mono)?;
            Ok(())
        });
        if ok {
            self.reset_to_current_session();
            if let Some(id) = loaded.first() {
                self.focus(id.clone());
                self.arm_hubstaff_selected_target(id, "session_restore");
            }
        }
        self.refresh_history();
    }

    /// Run a timer action, report its error, and clear a stale one.
    pub(crate) fn run(
        &mut self,
        action: impl FnOnce(&mut TimerEngine, DateTime<Utc>, u64) -> Result<(), lbx_timer::TimerError>,
    ) -> bool {
        let (now, mono) = self.now_and_mono();
        let Some(engine) = self.engine.as_mut() else {
            return false;
        };
        let result = action(engine, now, mono);
        let notice = engine.notice().map(str::to_owned);
        self.notice = notice;
        match result {
            Ok(()) => {
                self.error_message = None;
                true
            }
            Err(error) => {
                self.set_error(error);
                false
            }
        }
    }

    pub(crate) fn can_move_timer(&self, id: &str) -> bool {
        self.sync_session_editable()
            && self.history.iter().any(|summary| {
                summary.tasks.len() > 1
                    && summary
                        .tasks
                        .iter()
                        .any(|task| task.id == id && task.state != lbx_timer::TaskState::Running)
            })
    }

    /// Whether Details edits the selected timer: only timers of the current
    /// session can be changed. Past timers are shown read-only.
    pub(crate) fn details_editable(&self) -> bool {
        self.sync_session_editable()
            && self
                .selected_id
                .as_deref()
                .is_some_and(|id| self.in_current_session(id))
    }

    fn sync_session_editable(&self) -> bool {
        if !self.sync_enabled() {
            return true;
        }
        if self.remote_handoff_available() && !self.sync_control_held() {
            return false;
        }
        if self.sync_control_held() {
            return self
                .engine
                .as_ref()
                .and_then(|engine| engine.pending_sync_commands().ok())
                .is_some_and(|commands| commands.is_empty());
        }
        !self
            .engine
            .as_ref()
            .is_some_and(|engine| engine.session().has_recorded_time())
    }

    fn require_sync_session_editable(&mut self) -> bool {
        if self.sync_session_editable() {
            return true;
        }
        self.sync_error =
            Some("Load the paused session here to claim control before editing it.".into());
        self.sync_status_from_workspace();
        false
    }

    pub(crate) fn hubstaff_status(&self) -> Option<&HubstaffStatus> {
        self.hubstaff_status.as_ref()
    }

    pub(crate) fn sync_status_detail(&self) -> String {
        self.sync_guidance()
            .map(|(message, _)| message)
            .unwrap_or_else(|| "Sync is off. Set it up in Settings to share timer history.".into())
    }

    /// A short status explanation and the action that resolves it, shown next
    /// to the timer controls and again in Settings.
    pub(crate) fn sync_guidance(&self) -> Option<(String, Option<(&'static str, Message)>)> {
        if self.sync_error.is_some() {
            let action = (!self.sync_busy && self.sync_client.is_some())
                .then_some(("Retry sync", Message::SyncNow));
            let message = if self.pending_sync_start.is_some() {
                "Timer hasn’t started. Retry sync to start it."
            } else {
                "Local history is saved. Retry sync."
            };
            return Some((message.into(), action));
        }
        if !self.sync_enabled() {
            return self.sync_ui_enabled.then_some((
                "Sync is off. Set it up in Settings if you want to share timer history.".into(),
                Some(("Set up sync", Message::OpenSettings)),
            ));
        }
        if self.sync_busy {
            let message = if self.pending_sync_start.is_some() {
                "Confirming access before starting this timer."
            } else {
                "Syncing your timer changes. They remain saved on this computer."
            };
            return Some((message.into(), None));
        }
        if self.sync_client.is_none() {
            return Some((
                "Sync is unavailable. Check the server address in Settings.".into(),
                Some(("Open settings", Message::OpenSettings)),
            ));
        }
        let pending = self
            .engine
            .as_ref()
            .and_then(|engine| engine.pending_sync_commands().ok())
            .is_some_and(|commands| !commands.is_empty());
        if pending {
            let message = if self.pending_sync_start.is_some() {
                "Timer hasn’t started. Retry sync to start it."
            } else {
                "Your saved changes are waiting to sync."
            };
            return Some((message.into(), Some(("Retry sync", Message::SyncNow))));
        }
        let Some(workspace) = self.sync_workspace.as_ref() else {
            return Some((
                "Checking your shared timers.".into(),
                Some(("Check sync", Message::SyncNow)),
            ));
        };
        if workspace.owner_host_id.as_deref().is_some_and(|owner| {
            self.sync_config
                .as_ref()
                .is_some_and(|config| owner == config.host_id)
        }) {
            if let Some(message) = self.handoff_request_error.as_deref() {
                return Some((message.into(), Some(("Check sync", Message::SyncNow))));
            }
            return Some((
                "This computer is using the shared session.".into(),
                Some(("Sync now", Message::SyncNow)),
            ));
        }
        if self.remote_handoff_available() {
            if let Some(message) = self.handoff_request_error.as_deref() {
                let action = self
                    .can_accept_remote_handoff()
                    .then_some(("Continue on this computer", Message::ResumeSharedSession));
                return Some((message.into(), action));
            }
            if self.local_session_matches_remote_handoff() {
                return Some((
                    "Session is ready.".into(),
                    Some(("Sync now", Message::SyncNow)),
                ));
            }
            if !self.can_accept_remote_handoff() {
                return Some((
                    "This computer has another unfinished session. Finish it here before continuing the shared session.".into(),
                    None,
                ));
            }
            return Some((
                "Ready to continue.".into(),
                Some(("Continue on this computer", Message::ResumeSharedSession)),
            ));
        }
        if self.remote_owner_active() {
            if !self.can_accept_remote_handoff() {
                return Some((
                    "This computer has another unfinished session. Finish it here before continuing shared work.".into(),
                    None,
                ));
            }
            if self.handoff_request_busy {
                return Some(("Waiting for the other computer to pause.".into(), None));
            }
            if self
                .handoff_request
                .as_ref()
                .is_some_and(|request| request.status == SyncHandoffRequestStatus::Pending)
            {
                let message = self
                    .handoff_request_error
                    .as_deref()
                    .unwrap_or("Waiting for a reply.");
                return Some((
                    message.into(),
                    Some(("Check request", Message::RetryHandoffRequest)),
                ));
            }
            if let Some(message) = self.handoff_request_error.as_deref() {
                return Some((
                    message.into(),
                    Some(("Continue on this computer", Message::ResumeSharedSession)),
                ));
            }
            return Some((
                "Continuing pauses the other computer.".into(),
                Some(("Continue on this computer", Message::ResumeSharedSession)),
            ));
        }
        Some((
            "Timers are up to date. You can start here.".into(),
            Some(("Sync now", Message::SyncNow)),
        ))
    }

    /// Explain any non-sync reason Start or Resume is unavailable. Sync
    /// explanations take priority because they determine shared ownership.
    pub(crate) fn start_guidance(&self) -> Option<(String, Option<(&'static str, Message)>)> {
        if self.sync_enabled()
            && (self.sync_error.is_some()
                || self.sync_busy
                || self.sync_client.is_none()
                || self
                    .engine
                    .as_ref()
                    .and_then(|engine| engine.pending_sync_commands().ok())
                    .is_some_and(|commands| !commands.is_empty())
                || self.remote_handoff_available() && !self.local_session_matches_remote_handoff()
                || self.sync_workspace.as_ref().is_some_and(|workspace| {
                    workspace.owner_host_id.is_some() && !self.sync_control_held()
                }))
        {
            return self.sync_guidance();
        }
        if self.hubstaff_pause_retry {
            return Some((
                "The last Hubstaff pause is still being saved. Starting stays unavailable until it is saved.".into(),
                None,
            ));
        }
        if matches!(&self.observer_config, ObserverConfig::Hubstaff(_)) && !self.can_start_timer() {
            let message = match self.hubstaff_status.as_ref() {
                Some(HubstaffStatus::Checking) | None => {
                    "Checking Hubstaff before starting a timer.".to_owned()
                }
                Some(HubstaffStatus::Stopped { .. }) => {
                    "Start tracking in Hubstaff before starting this timer.".to_owned()
                }
                Some(HubstaffStatus::Unavailable { .. }) => {
                    "Hubstaff is unavailable. Status will be checked again automatically."
                        .to_owned()
                }
                Some(HubstaffStatus::Tracking { .. }) => {
                    "Waiting for Hubstaff to confirm tracking before starting.".to_owned()
                }
            };
            return Some((message, None));
        }
        self.sync_guidance()
    }

    fn sync_enabled(&self) -> bool {
        self.sync_config.is_some()
    }

    pub(crate) fn sync_controls_visible(&self) -> bool {
        self.sync_ui_enabled || self.sync_config.is_some() || self.sync_error.is_some()
    }

    fn sync_control_held(&self) -> bool {
        self.sync_config.as_ref().is_some_and(|config| {
            self.sync_workspace.as_ref().is_some_and(|workspace| {
                workspace.owner_host_id.as_deref() == Some(config.host_id.as_str())
            })
        })
    }

    fn remote_handoff_available(&self) -> bool {
        self.sync_workspace.as_ref().is_some_and(|workspace| {
            workspace.owner_host_id.is_none() && workspace.active_session.is_some()
        })
    }

    fn remote_owner_active(&self) -> bool {
        self.sync_workspace
            .as_ref()
            .is_some_and(|workspace| workspace.owner_host_id.is_some() && !self.sync_control_held())
    }

    fn local_session_matches_remote_handoff(&self) -> bool {
        self.sync_workspace
            .as_ref()
            .and_then(|workspace| workspace.active_session.as_ref())
            .zip(self.engine.as_ref())
            .is_some_and(|(handoff, engine)| {
                self.remote_handoff_available() && engine.matches_handoff(handoff).unwrap_or(false)
            })
    }

    fn can_accept_remote_handoff(&self) -> bool {
        self.engine.as_ref().is_some_and(|engine| {
            engine.session_is_pristine()
                || self
                    .sync_workspace
                    .as_ref()
                    .and_then(|workspace| workspace.active_session.as_ref())
                    .is_some_and(|handoff| engine.can_restore_handoff(handoff).unwrap_or(false))
        })
    }

    fn can_claim_local_handoff(&self) -> bool {
        self.sync_enabled()
            && self.sync_client.is_some()
            && !self.sync_busy
            && self
                .engine
                .as_ref()
                .and_then(|engine| engine.pending_sync_commands().ok())
                .is_some_and(|commands| commands.is_empty())
            && self.local_session_matches_remote_handoff()
    }

    pub(crate) fn can_end_session(&self) -> bool {
        let has_time = self
            .engine
            .as_ref()
            .is_some_and(|engine| engine.session().has_recorded_time());
        has_time
            && (!self.sync_enabled()
                || (!self.sync_busy
                    && self.sync_client.is_some()
                    && self
                        .engine
                        .as_ref()
                        .and_then(|engine| engine.pending_sync_commands().ok())
                        .is_some_and(|commands| commands.is_empty())
                    && (self.sync_control_held() || self.local_session_matches_remote_handoff())))
    }

    fn begin_sync_fetch(&mut self) -> IcedTask<Message> {
        let Some(client) = self.sync_client.clone() else {
            self.sync_error = Some(
                "Sync is not configured for this database. Set up a server URL and retry.".into(),
            );
            self.sync_status = "Sync failed".into();
            return IcedTask::none();
        };
        if self.sync_busy {
            return IcedTask::none();
        }
        self.sync_busy = true;
        self.sync_status = "Syncing…".into();
        IcedTask::perform(
            async move {
                match tokio::task::spawn_blocking(move || client.fetch_workspace()).await {
                    Ok(Ok(workspace)) => Ok(workspace),
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(SyncClientError::Transport),
                }
            },
            Message::SyncFetched,
        )
    }

    fn open_settings(&mut self) {
        self.settings_server_url = self
            .sync_config
            .as_ref()
            .or(self.saved_sync_config.as_ref())
            .map(|config| config.server_url.clone())
            .unwrap_or_default();
        self.settings_status = None;
        self.settings_test_pending = false;
        self.settings_tested_url = None;
        self.settings_test_succeeded = false;
        self.settings_test_request_id = self.settings_test_request_id.wrapping_add(1);
        self.settings_open = true;
    }

    fn test_settings_connection(&mut self) -> IcedTask<Message> {
        let server_url = self.settings_server_url.trim().to_owned();
        let config = match SyncConfig::for_personal_workspace(&server_url) {
            Ok(config) => config,
            Err(error) => {
                self.settings_test_pending = false;
                self.settings_tested_url = None;
                self.settings_test_succeeded = false;
                self.record_sync_failure(
                    SyncDiagnosticStage::Settings,
                    SyncDiagnosticOperation::Fetch,
                    &error,
                );
                self.settings_status = Some(error.to_string());
                return IcedTask::none();
            }
        };
        let client = match PocketBaseClient::from_config(config.clone()) {
            Ok(client) => client,
            Err(error) => {
                self.settings_test_pending = false;
                self.settings_tested_url = None;
                self.settings_test_succeeded = false;
                self.record_sync_failure(
                    SyncDiagnosticStage::Settings,
                    SyncDiagnosticOperation::Fetch,
                    &error,
                );
                self.settings_status = Some(error.to_string());
                return IcedTask::none();
            }
        };
        self.settings_test_request_id = self.settings_test_request_id.wrapping_add(1);
        let request_id = self.settings_test_request_id;
        self.settings_test_pending = true;
        self.settings_tested_url = None;
        self.settings_test_succeeded = false;
        self.settings_status = Some("Testing connection…".into());
        IcedTask::perform(
            async move {
                match tokio::task::spawn_blocking(move || client.fetch_workspace()).await {
                    Ok(Ok(workspace)) => Ok(workspace),
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(SyncClientError::Transport),
                }
            },
            move |result| Message::SettingsConnectionTested {
                request_id,
                server_url: config.server_url,
                result,
            },
        )
    }

    fn save_and_enable_sync(&mut self) -> IcedTask<Message> {
        if self.sync_config.is_some() {
            self.settings_status = Some("Sync is already enabled for this server.".into());
            return IcedTask::none();
        }
        let server_url = self.settings_server_url.trim().to_owned();
        let requested = match SyncConfig::for_personal_workspace(&server_url) {
            Ok(config) => config,
            Err(error) => {
                self.settings_status = Some(error.to_string());
                return IcedTask::none();
            }
        };
        if !self.settings_test_succeeded
            || self.settings_tested_url.as_deref() != Some(requested.server_url.as_str())
        {
            self.settings_status =
                Some("Test this exact server URL successfully before enabling sync.".into());
            return IcedTask::none();
        }
        if self.explicit_database && self.sync_config.is_none() {
            self.settings_status = Some(
                "This window uses an alternate database. Configure sync from the default database to keep its settings separate.".into(),
            );
            return IcedTask::none();
        }
        let candidate = match preview_sync_server(&server_url) {
            Ok(config) => config,
            Err(error) => {
                self.settings_status = Some(error.to_string());
                return IcedTask::none();
            }
        };

        let binding = SyncBinding {
            server_url: candidate.server_url.clone(),
            workspace_id: candidate.workspace_id.clone(),
            account_id: String::new(),
            host_id: candidate.host_id.clone(),
        };
        let current_binding = match self
            .engine
            .as_ref()
            .map(TimerEngine::sync_destination)
            .transpose()
        {
            Ok(binding) => binding.flatten(),
            Err(error) => {
                self.settings_status = Some(error.to_string());
                return IcedTask::none();
            }
        };
        if current_binding
            .as_ref()
            .is_some_and(|existing| !existing.same_destination(&binding))
        {
            self.settings_status = Some(
                "This database is already bound to another sync destination. Its saved operations were left unchanged.".into(),
            );
            return IcedTask::none();
        }

        let config = match configure_sync_server_with_config(&candidate) {
            Ok(config) if config == candidate => config,
            Ok(_) => {
                self.settings_status =
                    Some("The sync destination changed while saving. No sync was enabled.".into());
                return IcedTask::none();
            }
            Err(error) => {
                self.settings_status = Some(error.to_string());
                return IcedTask::none();
            }
        };
        self.saved_sync_config = Some(config.clone());

        let local_session_is_open = self
            .engine
            .as_ref()
            .is_some_and(|engine| engine.session().has_recorded_time() && !engine.sync_enabled());
        if local_session_is_open {
            self.settings_status = Some(
                "Saved for restart. This window keeps its current local session here; close and reopen LBX Timer when you are ready to enable sync.".into(),
            );
            return IcedTask::none();
        }

        let client = match PocketBaseClient::from_config(config.clone()) {
            Ok(client) => client,
            Err(error) => {
                self.settings_status = Some(error.to_string());
                return IcedTask::none();
            }
        };
        if let Some(engine) = self.engine.as_mut() {
            if let Err(error) = engine.bind_sync_destination(&binding) {
                self.settings_status = Some(error.to_string());
                return IcedTask::none();
            }
        }
        self.sync_config = Some(config);
        self.sync_client = Some(client);
        self.sync_ui_enabled = true;
        self.sync_initial_check = false;
        self.settings_status = Some("Settings saved.".into());
        self.begin_sync_fetch()
    }

    fn handle_settings_connection_test(
        &mut self,
        request_id: u64,
        server_url: String,
        result: Result<SyncWorkspace, SyncClientError>,
    ) {
        if request_id != self.settings_test_request_id
            || !self.settings_open
            || self.settings_server_url.trim().trim_end_matches('/') != server_url
        {
            return;
        }
        self.settings_test_pending = false;
        match result {
            Ok(workspace) if workspace.workspace_id == PERSONAL_WORKSPACE_ID => {
                self.record_sync_recovery(
                    SyncDiagnosticStage::Settings,
                    SyncDiagnosticOperation::Fetch,
                );
                self.settings_tested_url = Some(server_url);
                self.settings_test_succeeded = true;
                self.settings_status =
                    Some("Connection successful. No account is required.".into());
            }
            Ok(_) => {
                self.settings_tested_url = None;
                self.settings_test_succeeded = false;
                self.record_sync_failure(
                    SyncDiagnosticStage::Settings,
                    SyncDiagnosticOperation::Fetch,
                    &SyncClientError::InvalidResponse,
                );
                self.settings_status = Some("The server returned a different workspace.".into());
            }
            Err(error) => {
                self.settings_tested_url = None;
                self.settings_test_succeeded = false;
                self.record_sync_failure(
                    SyncDiagnosticStage::Settings,
                    SyncDiagnosticOperation::Fetch,
                    &error,
                );
                self.settings_status = Some(error.to_string());
            }
        }
    }

    fn begin_sync_command(
        &mut self,
        command: SyncCommand,
        action: SyncCommandAction,
    ) -> IcedTask<Message> {
        let Some(client) = self.sync_client.clone() else {
            self.sync_error = Some(
                "Sync is not configured for this database. Set up a server URL and retry.".into(),
            );
            self.sync_status = "Sync failed".into();
            return IcedTask::none();
        };
        if self.sync_busy {
            return IcedTask::none();
        }
        if let Some(engine) = self.engine.as_mut() {
            if let Err(error) = engine.queue_sync_command(&command) {
                self.set_error(error);
                return IcedTask::none();
            }
        }
        let operation_id = command.operation_id().to_owned();
        self.sync_busy = true;
        self.sync_status = "Syncing…".into();
        IcedTask::perform(
            async move {
                match tokio::task::spawn_blocking(move || client.apply_command(&command)).await {
                    Ok(Ok(workspace)) => Ok(workspace),
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(SyncClientError::Transport),
                }
            },
            move |result| Message::SyncCommandFinished {
                action: Box::new(action),
                operation_id,
                result,
            },
        )
    }

    fn claim_for_start(&mut self, timer_id: String) -> IcedTask<Message> {
        if self.sync_busy {
            self.pending_sync_start = Some(timer_id);
            return IcedTask::none();
        }
        let Some(config) = self.sync_config.as_ref() else {
            self.sync_error = Some("Sync is not configured for this database.".into());
            return IcedTask::none();
        };
        let Some(workspace) = self.sync_workspace.as_ref() else {
            self.pending_sync_start = Some(timer_id);
            return self.begin_sync_fetch();
        };
        if workspace.owner_host_id.as_deref() == Some(config.host_id.as_str()) {
            return self.start_after_claim(timer_id);
        }
        if workspace.owner_host_id.is_some() {
            self.pending_sync_start = None;
            self.sync_error = Some(
                "Another host currently controls the workspace. Sync before starting a timer."
                    .into(),
            );
            self.sync_status_from_workspace();
            return IcedTask::none();
        }
        if workspace.active_session.is_some()
            && (!self.local_session_matches_remote_handoff()
                || !workspace
                    .active_session
                    .as_ref()
                    .is_some_and(|handoff| handoff.timers.iter().any(|timer| timer.id == timer_id)))
        {
            self.pending_sync_start = None;
            self.sync_error =
                Some("A paused shared session must be loaded here before starting a timer.".into());
            self.sync_status_from_workspace();
            return IcedTask::none();
        }
        if workspace.active_session.is_none() && self.local_history_needs_upload(&workspace.history)
        {
            self.pending_sync_start = Some(timer_id.clone());
            return self.begin_history_merge(Some(timer_id));
        }
        self.pending_sync_start = Some(timer_id.clone());
        let command = SyncCommand::Claim {
            expected_revision: workspace.revision,
            host_id: config.host_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
        };
        self.begin_sync_command(command, SyncCommandAction::ClaimForStart(timer_id))
    }

    fn claim_for_end(&mut self) -> IcedTask<Message> {
        if !self.can_claim_local_handoff() {
            self.sync_error = Some("Load the paused session here before ending it.".into());
            self.sync_status_from_workspace();
            return IcedTask::none();
        }
        let (Some(config), Some(workspace)) =
            (self.sync_config.as_ref(), self.sync_workspace.as_ref())
        else {
            return IcedTask::none();
        };
        let command = SyncCommand::Claim {
            expected_revision: workspace.revision,
            host_id: config.host_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
        };
        self.begin_sync_command(command, SyncCommandAction::ClaimForEnd)
    }

    fn resume_shared_session(&mut self) -> IcedTask<Message> {
        let Some(config) = self.sync_config.as_ref() else {
            return IcedTask::none();
        };
        let Some(workspace) = self.sync_workspace.clone() else {
            return self.begin_sync_fetch();
        };
        if workspace
            .owner_host_id
            .as_deref()
            .is_some_and(|owner| owner != config.host_id)
        {
            return self.begin_handoff_request();
        }
        let Some(handoff) = workspace.active_session.as_ref() else {
            self.sync_error = Some("There is no paused shared session to resume.".into());
            self.sync_status_from_workspace();
            return IcedTask::none();
        };
        self.cancel_hubstaff_auto_resume();
        self.hubstaff_startup_follow = None;
        if !self
            .engine
            .as_ref()
            .is_some_and(|engine| engine.can_restore_handoff(handoff).unwrap_or(false))
        {
            self.handoff_request_error = Some(
                "This computer has another unfinished session or a different local copy. Both are saved; review the local session before continuing.".into(),
            );
            self.sync_status = "Needs review".into();
            return IcedTask::none();
        }
        let (now, mono) = self.now_and_mono();
        let restored = self
            .engine
            .as_mut()
            .map(|engine| engine.restore_handoff(handoff, now, mono));
        if let Some(Err(_error)) = restored {
            self.handoff_request_error = Some(
                "This computer has another unfinished session or a different local copy. Both are saved; review the local session before continuing.".into(),
            );
            self.sync_status = "Needs review".into();
            return IcedTask::none();
        }
        if let Some(id) = self
            .engine
            .as_ref()
            .and_then(|engine| engine.timers().first().map(|timer| timer.id.clone()))
        {
            self.focus(id);
        }
        self.handoff_request_error = None;
        self.clear_handoff_request();
        self.refresh_history();
        self.refresh_events();
        self.sync_status_from_workspace();
        IcedTask::none()
    }

    fn begin_handoff_request(&mut self) -> IcedTask<Message> {
        let (Some(client), Some(config), Some(workspace)) = (
            self.sync_client.clone(),
            self.sync_config.as_ref(),
            self.sync_workspace.as_ref(),
        ) else {
            return self.begin_sync_fetch();
        };
        if self.handoff_request_busy {
            return IcedTask::none();
        }
        let Some(owner_host_id) = workspace
            .owner_host_id
            .as_ref()
            .filter(|owner| **owner != config.host_id)
            .cloned()
        else {
            return self.begin_sync_fetch();
        };
        if !self.can_accept_remote_handoff() {
            self.handoff_request_error = Some(
                "This computer has another unfinished session. Finish it here before continuing shared work.".into(),
            );
            self.sync_status = "Needs review".into();
            return IcedTask::none();
        }

        let request_id = self
            .handoff_request_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let generation = workspace.generation;
        let session_id = workspace
            .active_session
            .as_ref()
            .map(|handoff| handoff.session_id.clone());
        self.handoff_request_epoch = self.handoff_request_epoch.wrapping_add(1);
        let epoch = self.handoff_request_epoch;
        self.handoff_request_id = Some(request_id.clone());
        self.handoff_request_owner_id = Some(owner_host_id.clone());
        self.handoff_request_generation = Some(generation);
        self.handoff_request_session_id = session_id.clone();
        self.handoff_request = None;
        self.handoff_request_busy = true;
        self.handoff_request_next_poll = None;
        self.handoff_request_error = None;
        let task_request_id = request_id.clone();
        let task_owner_host_id = owner_host_id.clone();
        IcedTask::perform(
            async move {
                match tokio::task::spawn_blocking(move || {
                    client.request_handoff(&task_request_id, &task_owner_host_id, generation)
                })
                .await
                {
                    Ok(Ok(request)) => Ok(request),
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(SyncClientError::Transport),
                }
            },
            move |result| Message::HandoffRequestSent {
                epoch,
                request_id,
                owner_host_id,
                generation,
                session_id,
                result,
            },
        )
    }

    fn retry_handoff_request(&mut self) -> IcedTask<Message> {
        self.handoff_request_error = None;
        if self.handoff_request_id.is_some() {
            if self.handoff_request.is_some() {
                self.handoff_request_next_poll = Some(Instant::now());
                return self.poll_sync_handoff_requests();
            }
            return self.begin_handoff_request();
        }
        if self.remote_owner_active() {
            self.begin_handoff_request()
        } else {
            self.begin_sync_fetch()
        }
    }

    fn clear_handoff_request(&mut self) {
        self.handoff_request_epoch = self.handoff_request_epoch.wrapping_add(1);
        self.handoff_request = None;
        self.handoff_request_session_id = None;
        self.handoff_request_id = None;
        self.handoff_request_owner_id = None;
        self.handoff_request_generation = None;
        self.handoff_request_busy = false;
        self.handoff_request_next_poll = None;
    }

    fn poll_sync_handoff_requests(&mut self) -> IcedTask<Message> {
        if !self.sync_enabled() || self.sync_busy || self.handoff_request_busy {
            return IcedTask::none();
        }
        let mut tasks = Vec::new();
        if self.sync_control_held() && !self.owner_handoff_request_poll_pending {
            let due = self
                .owner_handoff_request_next_poll
                .is_none_or(|next| Instant::now() >= next);
            let no_pending_commands = self
                .engine
                .as_ref()
                .and_then(|engine| engine.pending_sync_commands().ok())
                .is_some_and(|commands| commands.is_empty());
            if due && no_pending_commands {
                if let (Some(client), Some(config), Some(workspace)) = (
                    self.sync_client.clone(),
                    self.sync_config.as_ref(),
                    self.sync_workspace.as_ref(),
                ) {
                    let owner_host_id = config.host_id.clone();
                    let task_owner_host_id = owner_host_id.clone();
                    let generation = workspace.generation;
                    self.owner_handoff_request_poll_pending = true;
                    self.owner_handoff_request_next_poll = None;
                    tasks.push(IcedTask::perform(
                        async move {
                            match tokio::task::spawn_blocking(move || {
                                client.fetch_handoff_request(&task_owner_host_id, generation)
                            })
                            .await
                            {
                                Ok(Ok(request)) => Ok(request),
                                Ok(Err(error)) => Err(error),
                                Err(_) => Err(SyncClientError::Transport),
                            }
                        },
                        move |result| Message::OwnerHandoffRequestFetched {
                            owner_host_id,
                            generation,
                            result,
                        },
                    ));
                }
            }
        }

        if self
            .handoff_request
            .as_ref()
            .is_some_and(|request| request.status == SyncHandoffRequestStatus::Pending)
            && self
                .handoff_request_next_poll
                .is_none_or(|next| Instant::now() >= next)
        {
            if let (Some(client), Some(request_id)) =
                (self.sync_client.clone(), self.handoff_request_id.clone())
            {
                let epoch = self.handoff_request_epoch;
                let requested_id = request_id.clone();
                self.handoff_request_busy = true;
                self.handoff_request_next_poll = None;
                tasks.push(IcedTask::perform(
                    async move {
                        match tokio::task::spawn_blocking(move || {
                            client.fetch_handoff_status(&request_id)
                        })
                        .await
                        {
                            Ok(Ok(request)) => Ok(request),
                            Ok(Err(error)) => Err(error),
                            Err(_) => Err(SyncClientError::Transport),
                        }
                    },
                    move |result| Message::HandoffRequestStatusFetched {
                        epoch,
                        request_id: requested_id,
                        result,
                    },
                ));
            }
        } else if self
            .handoff_request
            .as_ref()
            .is_some_and(|request| request.status == SyncHandoffRequestStatus::Acknowledged)
        {
            tasks.push(self.begin_sync_fetch());
        }
        IcedTask::batch(tasks)
    }

    fn handle_handoff_request_sent(
        &mut self,
        epoch: u64,
        request_id: String,
        owner_host_id: String,
        generation: u64,
        session_id: Option<String>,
        result: Result<SyncHandoffRequest, SyncClientError>,
    ) -> IcedTask<Message> {
        if epoch != self.handoff_request_epoch
            || self.handoff_request_id.as_deref() != Some(request_id.as_str())
            || !self.handoff_request_busy
        {
            return IcedTask::none();
        }
        self.handoff_request_busy = false;
        let request = match result {
            Ok(request)
                if request.request_id == request_id
                    && request.owner_host_id == owner_host_id
                    && request.generation == generation
                    && request.requester_host_id
                        == self
                            .sync_config
                            .as_ref()
                            .map(|config| config.host_id.as_str())
                            .unwrap_or_default() =>
            {
                request
            }
            Ok(_) => {
                self.record_sync_failure(
                    SyncDiagnosticStage::Runtime,
                    SyncDiagnosticOperation::HandoffRequest,
                    &SyncClientError::InvalidResponse,
                );
                self.handoff_request_error = Some(
                    "The pause request changed. Sync and check the shared session before retrying."
                        .into(),
                );
                return IcedTask::none();
            }
            Err(error) => {
                self.record_sync_failure(
                    SyncDiagnosticStage::Runtime,
                    SyncDiagnosticOperation::HandoffRequest,
                    &error,
                );
                self.handoff_request_error = Some("Could not send the request. Try again.".into());
                return IcedTask::none();
            }
        };
        self.record_sync_recovery(
            SyncDiagnosticStage::Runtime,
            SyncDiagnosticOperation::HandoffRequest,
        );
        self.handoff_request = Some(request.clone());
        self.handoff_request_session_id = session_id;
        self.handoff_request_error = None;
        if request.status == SyncHandoffRequestStatus::Acknowledged {
            self.begin_sync_fetch()
        } else if request.status == SyncHandoffRequestStatus::Pending {
            self.handoff_request_next_poll =
                Some(Instant::now() + SYNC_HANDOFF_REQUEST_POLL_INTERVAL);
            IcedTask::none()
        } else {
            self.expire_handoff_request();
            IcedTask::none()
        }
    }

    fn handle_handoff_request_status(
        &mut self,
        epoch: u64,
        request_id: String,
        result: Result<Option<SyncHandoffRequest>, SyncClientError>,
    ) -> IcedTask<Message> {
        if epoch != self.handoff_request_epoch
            || self.handoff_request_id.as_deref() != Some(request_id.as_str())
            || !self.handoff_request_busy
        {
            return IcedTask::none();
        }
        self.handoff_request_busy = false;
        match result {
            Ok(Some(request))
                if request.request_id == request_id
                    && self.handoff_request_owner_id.as_deref()
                        == Some(request.owner_host_id.as_str())
                    && self.handoff_request_generation == Some(request.generation)
                    && request.requester_host_id
                        == self
                            .sync_config
                            .as_ref()
                            .map(|config| config.host_id.as_str())
                            .unwrap_or_default() =>
            {
                self.handoff_request = Some(request.clone());
                self.handoff_request_error = None;
                match request.status {
                    SyncHandoffRequestStatus::Pending => {
                        self.handoff_request_next_poll =
                            Some(Instant::now() + SYNC_HANDOFF_REQUEST_POLL_INTERVAL);
                        IcedTask::none()
                    }
                    SyncHandoffRequestStatus::Acknowledged => {
                        self.record_sync_recovery(
                            SyncDiagnosticStage::Runtime,
                            SyncDiagnosticOperation::HandoffRequest,
                        );
                        self.begin_sync_fetch()
                    }
                    SyncHandoffRequestStatus::Expired => {
                        self.expire_handoff_request();
                        IcedTask::none()
                    }
                }
            }
            Ok(_) => {
                self.expire_handoff_request();
                IcedTask::none()
            }
            Err(error) => {
                self.record_sync_failure(
                    SyncDiagnosticStage::Runtime,
                    SyncDiagnosticOperation::HandoffRequest,
                    &error,
                );
                self.handoff_request_error = Some("Could not check yet. Try again.".into());
                self.handoff_request_next_poll =
                    Some(Instant::now() + SYNC_HANDOFF_REQUEST_POLL_INTERVAL);
                IcedTask::none()
            }
        }
    }

    fn expire_handoff_request(&mut self) {
        self.record_sync_diagnostic_failure(
            SyncDiagnosticStage::Runtime,
            SyncDiagnosticOperation::HandoffRequest,
            SyncDiagnosticError::with_reason(
                SyncDiagnosticClass::Timeout,
                SyncDiagnosticReason::HandoffRequestExpired,
            ),
        );
        self.clear_handoff_request();
        self.handoff_request_error = Some("No reply. Check the other computer and retry.".into());
    }

    fn handle_owner_handoff_request(
        &mut self,
        owner_host_id: String,
        generation: u64,
        result: Result<Option<SyncHandoffRequest>, SyncClientError>,
    ) -> IcedTask<Message> {
        self.owner_handoff_request_poll_pending = false;
        let still_owner = self.sync_control_held()
            && self
                .sync_config
                .as_ref()
                .is_some_and(|config| config.host_id == owner_host_id)
            && self
                .sync_workspace
                .as_ref()
                .is_some_and(|workspace| workspace.generation == generation);
        if !still_owner {
            return IcedTask::none();
        }
        let request = match result {
            Ok(Some(request))
                if request.owner_host_id == owner_host_id
                    && request.generation == generation
                    && request.status == SyncHandoffRequestStatus::Pending
                    && request.requester_host_id != owner_host_id =>
            {
                request
            }
            Ok(_) => {
                self.owner_handoff_request_next_poll =
                    Some(Instant::now() + SYNC_HANDOFF_REQUEST_POLL_INTERVAL);
                if self.handoff_request_error.take().is_some() {
                    self.record_sync_recovery(
                        SyncDiagnosticStage::Runtime,
                        SyncDiagnosticOperation::HandoffRequest,
                    );
                }
                return IcedTask::none();
            }
            Err(error) => {
                self.record_sync_failure(
                    SyncDiagnosticStage::Runtime,
                    SyncDiagnosticOperation::HandoffRequest,
                    &error,
                );
                self.handoff_request_error = Some("Could not check yet. Check sync.".into());
                self.owner_handoff_request_next_poll =
                    Some(Instant::now() + SYNC_HANDOFF_REQUEST_POLL_INTERVAL);
                return IcedTask::none();
            }
        };
        if self
            .engine
            .as_ref()
            .and_then(|engine| engine.pending_sync_commands().ok())
            .is_some_and(|commands| !commands.is_empty())
        {
            self.owner_handoff_request_next_poll = Some(Instant::now());
            return IcedTask::none();
        }
        if let Some(remote) = self
            .sync_workspace
            .as_ref()
            .and_then(|workspace| workspace.active_session.as_ref())
        {
            if self
                .engine
                .as_ref()
                .is_none_or(|engine| engine.session().id != remote.session_id)
            {
                self.record_sync_failure(
                    SyncDiagnosticStage::Runtime,
                    SyncDiagnosticOperation::HandoffRequest,
                    &SyncClientError::Conflict,
                );
                self.handoff_request_error = Some(
                    "The shared session changed before it could be paused. Sync and review the latest copy.".into(),
                );
                return IcedTask::none();
            }
        }
        self.cancel_hubstaff_auto_resume();
        self.hubstaff_startup_follow = None;
        let (now, mono) = self.now_and_mono();
        let handoff = match self
            .engine
            .as_mut()
            .map(|engine| engine.pause_for_handoff(now, mono))
        {
            Some(Ok(handoff)) => handoff,
            Some(Err(error)) => {
                self.set_error(error);
                return IcedTask::none();
            }
            None => return IcedTask::none(),
        };
        self.handoff_request_error = None;
        self.refresh_history();
        self.refresh_events();
        let _ = request;
        self.send_pause_command(handoff, None)
    }

    fn start_after_claim(&mut self, timer_id: String) -> IcedTask<Message> {
        match &self.observer_config {
            ObserverConfig::Hubstaff(_) => {
                let fresh_tracking =
                    matches!(self.hubstaff_status, Some(HubstaffStatus::Tracking { .. }))
                        && self
                            .hubstaff_last_success
                            .is_some_and(|at| at.elapsed() <= HUBSTAFF_FRESHNESS)
                        && !self.hubstaff_pause_retry;
                if fresh_tracking {
                    self.start_local_timer(timer_id);
                    IcedTask::none()
                } else {
                    self.begin_start_probe(timer_id)
                }
            }
            ObserverConfig::Unavailable(_) => IcedTask::none(),
            ObserverConfig::Standalone => {
                self.start_local_timer(timer_id);
                IcedTask::none()
            }
        }
    }

    fn start_local_timer(&mut self, timer_id: String) {
        if !self.sync_control_held() && self.sync_enabled() {
            self.sync_error = Some("This host has not claimed sync control.".into());
            self.sync_status_from_workspace();
            return;
        }
        let id = timer_id.clone();
        if self.run(move |engine, now, mono| engine.start(&id, now, mono)) {
            self.focus(timer_id);
        }
        self.pending_sync_start = None;
        self.refresh_history();
    }

    fn local_history_needs_upload(&self, remote: &lbx_timer::storage::PortableHistory) -> bool {
        let Some(engine) = self.engine.as_ref() else {
            return false;
        };
        let Ok(local) = engine.export_history() else {
            return false;
        };
        local
            .sessions
            .iter()
            .any(|record| !remote.sessions.iter().any(|other| other.id == record.id))
            || local
                .tasks
                .iter()
                .any(|record| !remote.tasks.iter().any(|other| other.id == record.id))
            || local.events.iter().any(|record| {
                !remote
                    .events
                    .iter()
                    .any(|other| other.sync_id == record.sync_id)
            })
            || local.verifications.iter().any(|record| {
                !remote
                    .verifications
                    .iter()
                    .any(|other| other.sync_id == record.sync_id)
            })
    }

    fn begin_history_merge(&mut self, continue_start: Option<String>) -> IcedTask<Message> {
        let Some(workspace) = self.sync_workspace.as_ref() else {
            return self.begin_sync_fetch();
        };
        let Some(engine) = self.engine.as_ref() else {
            return IcedTask::none();
        };
        let Ok(history) = engine.export_history() else {
            self.sync_error = Some("Local history could not be prepared for sync.".into());
            return IcedTask::none();
        };
        let command = SyncCommand::Merge {
            expected_revision: workspace.revision,
            operation_id: Uuid::new_v4().to_string(),
            history,
        };
        self.begin_sync_command(command, SyncCommandAction::MergeHistory(continue_start))
    }

    fn send_pause_command(
        &mut self,
        handoff: PortableHandoff,
        close_window: Option<iced::window::Id>,
    ) -> IcedTask<Message> {
        let (Some(config), Some(workspace), Some(engine)) = (
            self.sync_config.as_ref(),
            self.sync_workspace.as_ref(),
            self.engine.as_ref(),
        ) else {
            self.sync_error =
                Some("Sync ownership is unavailable; the paused checkpoint remains local.".into());
            if let Some(id) = close_window {
                return iced::window::close(id);
            }
            return IcedTask::none();
        };
        let history = match engine.export_history() {
            Ok(history) => history,
            Err(error) => {
                self.sync_error = Some(error.to_string());
                if let Some(id) = close_window {
                    return iced::window::close(id);
                }
                return IcedTask::none();
            }
        };
        let command = SyncCommand::Pause {
            expected_revision: workspace.revision,
            host_id: config.host_id.clone(),
            generation: workspace.generation,
            operation_id: Uuid::new_v4().to_string(),
            handoff: handoff.clone(),
            history,
        };
        self.begin_sync_command(
            command,
            SyncCommandAction::Pause {
                handoff,
                close_window,
            },
        )
    }

    fn handle_sync_fetched(
        &mut self,
        result: Result<SyncWorkspace, SyncClientError>,
    ) -> IcedTask<Message> {
        self.sync_busy = false;
        let workspace = match result {
            Ok(workspace) => workspace,
            Err(error) => {
                self.record_sync_failure(
                    SyncDiagnosticStage::Runtime,
                    SyncDiagnosticOperation::Fetch,
                    &error,
                );
                self.sync_error = Some(error.to_string());
                self.sync_status_from_workspace();
                return IcedTask::none();
            }
        };
        if self
            .sync_config
            .as_ref()
            .is_some_and(|config| config.workspace_id != workspace.workspace_id)
        {
            self.record_sync_failure(
                SyncDiagnosticStage::Runtime,
                SyncDiagnosticOperation::Fetch,
                &SyncClientError::InvalidResponse,
            );
            self.sync_error = Some("The server returned a different workspace.".into());
            self.sync_status_from_workspace();
            return IcedTask::none();
        }
        self.sync_workspace = Some(workspace.clone());
        self.sync_last_success = Some(Utc::now());
        self.sync_error = None;
        let mut checkpoint_mismatch_detected = false;
        let mut checkpoint_discarded = false;
        let mut checkpoint_recovered = false;
        if let Some(engine) = self.engine.as_mut() {
            let has_pending_outbox = engine
                .pending_sync_commands()
                .map(|commands| !commands.is_empty())
                .unwrap_or(true);
            match (!has_pending_outbox).then(|| engine.local_handoff()) {
                Some(Ok(Some((handoff, released))))
                    if !released && workspace.revision > handoff.revision =>
                {
                    let server_has_session = workspace
                        .active_session
                        .as_ref()
                        .is_some_and(|active| active.session_id == handoff.session_id)
                        || workspace
                            .history
                            .sessions
                            .iter()
                            .any(|session| session.id == handoff.session_id);
                    if server_has_session {
                        let reconciliation = workspace
                            .active_session
                            .as_ref()
                            .filter(|active| active.session_id == handoff.session_id)
                            .map(|active| {
                                engine.mark_handoff_released_from_remote(
                                    active,
                                    workspace.revision,
                                    workspace.generation,
                                )
                            })
                            .unwrap_or_else(|| {
                                engine.mark_handoff_released(
                                    &handoff.session_id,
                                    workspace.revision,
                                    workspace.generation,
                                )
                            });
                        if let Err(error) = reconciliation {
                            self.record_sync_failure(
                                SyncDiagnosticStage::Runtime,
                                SyncDiagnosticOperation::Checkpoint,
                                &SyncClientError::Conflict,
                            );
                            if matches!(
                                error,
                                lbx_timer::TimerError::Storage(AppError::SyncConflict(_))
                            ) {
                                self.sync_error = None;
                                self.handoff_request_error = Some(
                                    "Local changes are not confirmed on the shared copy. Both copies are saved; review before continuing.".into(),
                                );
                                self.sync_status = "Needs review".into();
                            } else {
                                self.sync_error = Some(error.to_string());
                            }
                        } else {
                            checkpoint_recovered = true;
                        }
                    } else {
                        checkpoint_mismatch_detected = true;
                        match engine
                            .clear_legacy_pristine_handoff_if_unreferenced(&handoff.session_id)
                        {
                            Ok(true) => checkpoint_discarded = true,
                            Ok(false) => {
                                self.sync_error = Some(
                                    "A newer workspace does not contain this local paused session. Its checkpoint remains saved here for review.".into(),
                                );
                            }
                            Err(error) => self.sync_error = Some(error.to_string()),
                        }
                    }
                }
                Some(Ok(Some((_, true)))) | Some(Ok(None)) => checkpoint_recovered = true,
                Some(Ok(_)) | None => {}
                Some(Err(error)) => self.sync_error = Some(error.to_string()),
            }
        }
        if checkpoint_mismatch_detected {
            let failure = SyncDiagnosticError::with_reason(
                SyncDiagnosticClass::Conflict,
                SyncDiagnosticReason::CheckpointMissingFromNewerWorkspace,
            );
            self.record_sync_diagnostic_failure(
                SyncDiagnosticStage::Runtime,
                SyncDiagnosticOperation::Checkpoint,
                failure,
            );
        }
        if checkpoint_discarded {
            self.record_sync_resolution(
                SyncDiagnosticStage::Runtime,
                SyncDiagnosticOperation::Checkpoint,
            );
        } else if checkpoint_recovered {
            self.record_sync_recovery(
                SyncDiagnosticStage::Runtime,
                SyncDiagnosticOperation::Checkpoint,
            );
        }
        if let Some(engine) = self.engine.as_mut() {
            if let Err(error) = engine.merge_synced_history(&workspace.history, workspace.revision)
            {
                self.sync_error = Some(error.to_string());
                self.sync_status_from_workspace();
                return IcedTask::none();
            }
        }
        self.refresh_history();
        self.refresh_events();
        self.record_sync_recovery(SyncDiagnosticStage::Runtime, SyncDiagnosticOperation::Fetch);

        let pending = self
            .engine
            .as_ref()
            .and_then(|engine| engine.pending_sync_commands().ok())
            .unwrap_or_default();
        if let Some(command) = pending.into_iter().next() {
            return self.begin_sync_command(command.clone(), SyncCommandAction::Replay(command));
        }

        if let Some(request) = self
            .handoff_request
            .as_ref()
            .cloned()
            .filter(|request| request.status == SyncHandoffRequestStatus::Acknowledged)
        {
            let expected_owner = self.handoff_request_owner_id.as_deref();
            let expected_session = self.handoff_request_session_id.as_deref();
            let current_host = self
                .sync_config
                .as_ref()
                .map(|config| config.host_id.as_str());
            let handoff = workspace.active_session.as_ref();
            let handoff_is_current = current_host.is_some_and(|host| {
                expected_owner == Some(request.owner_host_id.as_str())
                    && request.requester_host_id == host
                    && self.handoff_request_generation == Some(request.generation)
                    && workspace.generation == request.generation
                    && workspace.owner_host_id.is_none()
                    && handoff.is_some_and(|handoff| {
                        handoff.generation == request.generation
                            && expected_session.is_none_or(|id| handoff.session_id == id)
                            && handoff.validate().is_ok()
                    })
            });
            if !handoff_is_current {
                self.record_sync_failure(
                    SyncDiagnosticStage::Runtime,
                    SyncDiagnosticOperation::HandoffRequest,
                    &SyncClientError::Conflict,
                );
                self.clear_handoff_request();
                self.handoff_request_error =
                    Some("Session changed. Review the latest copy.".into());
                self.sync_status = "Needs review".into();
                return IcedTask::none();
            }

            let handoff = handoff.expect("validated acknowledged handoff");
            if !self
                .engine
                .as_ref()
                .is_some_and(|engine| engine.can_restore_handoff(handoff).unwrap_or(false))
            {
                self.record_sync_failure(
                    SyncDiagnosticStage::Runtime,
                    SyncDiagnosticOperation::HandoffRequest,
                    &SyncClientError::Conflict,
                );
                self.clear_handoff_request();
                self.handoff_request_error = Some(
                    "This computer has another unfinished session or a different local copy. Both are saved; review the local session before continuing.".into(),
                );
                self.sync_status = "Needs review".into();
                return IcedTask::none();
            }

            self.cancel_hubstaff_auto_resume();
            self.hubstaff_startup_follow = None;
            let (now, mono) = self.now_and_mono();
            if let Some(engine) = self.engine.as_mut() {
                if let Err(error) = engine.restore_handoff(handoff, now, mono) {
                    self.record_sync_failure(
                        SyncDiagnosticStage::Runtime,
                        SyncDiagnosticOperation::HandoffRequest,
                        &SyncClientError::Conflict,
                    );
                    self.clear_handoff_request();
                    self.handoff_request_error = Some(
                        "This computer has another unfinished session or a different local copy. Both are saved; review the local session before continuing.".into(),
                    );
                    self.sync_status = "Needs review".into();
                    let _ = error;
                    return IcedTask::none();
                }
            }
            if let Some(id) = self
                .engine
                .as_ref()
                .and_then(|engine| engine.timers().first().map(|timer| timer.id.clone()))
            {
                self.focus(id);
            }
            self.clear_handoff_request();
            self.handoff_request_error = None;
            self.refresh_history();
            self.refresh_events();
            self.sync_status_from_workspace();
            return IcedTask::none();
        }

        let local_owner = self.sync_config.as_ref().is_some_and(|config| {
            workspace.owner_host_id.as_deref() == Some(config.host_id.as_str())
        });
        if local_owner {
            self.owner_handoff_request_next_poll = Some(Instant::now());
            if let Some(handoff) = workspace.active_session.as_ref() {
                let is_running = self
                    .engine
                    .as_ref()
                    .is_some_and(|engine| engine.running_timers().next().is_some());
                if !is_running {
                    let (now, mono) = self.now_and_mono();
                    if let Some(engine) = self.engine.as_mut() {
                        if let Err(error) = engine.restore_handoff(handoff, now, mono) {
                            self.sync_error = Some(error.to_string());
                            self.sync_status_from_workspace();
                            return IcedTask::none();
                        }
                    }
                    self.hubstaff_startup_follow = None;
                    self.cancel_hubstaff_auto_resume();
                    self.refresh_history();
                    self.refresh_events();
                }
            }
        }

        if let Some(timer_id) = self.pending_sync_start.clone() {
            if self.sync_control_held() {
                return self.start_after_claim(timer_id);
            }
            if workspace.owner_host_id.is_none()
                && workspace.active_session.is_some()
                && self.local_session_matches_remote_handoff()
            {
                return self.claim_for_start(timer_id);
            }
            if workspace.owner_host_id.is_none() && workspace.active_session.is_none() {
                if self.local_history_needs_upload(&workspace.history) {
                    return self.begin_history_merge(Some(timer_id));
                }
                return self.claim_for_start(timer_id);
            }
            self.pending_sync_start = None;
            self.sync_error = Some(
                "The workspace is owned elsewhere or a paused shared session needs an explicit resume.".into(),
            );
        } else if workspace.owner_host_id.is_none()
            && workspace.active_session.is_none()
            && self.local_history_needs_upload(&workspace.history)
        {
            return self.begin_history_merge(None);
        }

        self.sync_status_from_workspace();
        IcedTask::none()
    }

    fn handle_sync_command_finished(
        &mut self,
        action: SyncCommandAction,
        operation_id: String,
        result: Result<SyncWorkspace, SyncClientError>,
    ) -> IcedTask<Message> {
        self.sync_busy = false;
        let diagnostic_operation = action_diagnostic_operation(&action);
        let workspace = match result {
            Ok(workspace) => workspace,
            Err(error) => {
                self.record_sync_failure(
                    SyncDiagnosticStage::Runtime,
                    diagnostic_operation,
                    &error,
                );
                if error == SyncClientError::Conflict {
                    if let Some(engine) = self.engine.as_mut() {
                        if let Err(remove_error) = engine.remove_sync_command(&operation_id) {
                            self.set_error(remove_error);
                        } else {
                            self.record_sync_resolution(
                                SyncDiagnosticStage::Runtime,
                                diagnostic_operation,
                            );
                        }
                    }
                    self.sync_error = Some(
                        "A saved sync operation was rejected as stale. Local data remains saved; checking the latest workspace before retrying.".into(),
                    );
                    self.sync_status_from_workspace();
                    if let SyncCommandAction::Pause {
                        close_window: Some(id),
                        ..
                    } = &action
                    {
                        return iced::window::close(*id);
                    }
                    return self.begin_sync_fetch();
                }
                self.sync_error = Some(error.to_string());
                self.sync_status_from_workspace();
                if let SyncCommandAction::Pause {
                    close_window: Some(id),
                    ..
                } = action
                {
                    return iced::window::close(id);
                }
                return IcedTask::none();
            }
        };
        if self
            .sync_config
            .as_ref()
            .is_some_and(|config| config.workspace_id != workspace.workspace_id)
        {
            self.record_sync_failure(
                SyncDiagnosticStage::Runtime,
                diagnostic_operation,
                &SyncClientError::InvalidResponse,
            );
            self.sync_error = Some("The server returned a different workspace.".into());
            self.sync_status_from_workspace();
            return IcedTask::none();
        }
        self.record_sync_recovery(SyncDiagnosticStage::Runtime, diagnostic_operation);
        self.sync_workspace = Some(workspace.clone());
        self.sync_last_success = Some(Utc::now());
        self.sync_error = None;
        if let Some(engine) = self.engine.as_mut() {
            if let Err(error) = engine.remove_sync_command(&operation_id) {
                self.set_error(error);
            }
        }

        let follow_up = match action {
            SyncCommandAction::ClaimForStart(timer_id) => {
                if workspace.owner_host_id.as_deref()
                    == self
                        .sync_config
                        .as_ref()
                        .map(|config| config.host_id.as_str())
                {
                    let restore = workspace.active_session.as_ref().and_then(|handoff| {
                        let (now, mono) = self.now_and_mono();
                        self.engine
                            .as_mut()
                            .map(|engine| engine.restore_handoff(handoff, now, mono))
                    });
                    if let Some(Err(error)) = restore {
                        self.sync_error = Some(error.to_string());
                        self.sync_status_from_workspace();
                        IcedTask::none()
                    } else {
                        self.refresh_history();
                        self.refresh_events();
                        self.start_after_claim(timer_id)
                    }
                } else {
                    self.pending_sync_start = None;
                    IcedTask::none()
                }
            }
            SyncCommandAction::ClaimForEnd => {
                let own_host = self.sync_config.as_ref().is_some_and(|config| {
                    workspace.owner_host_id.as_deref() == Some(config.host_id.as_str())
                });
                let matches_local = workspace.active_session.as_ref().is_some_and(|handoff| {
                    self.engine.as_ref().is_some_and(|engine| {
                        engine.session().has_recorded_time()
                            && engine.session().id == handoff.session_id
                    })
                });
                if !own_host || !matches_local {
                    self.sync_error = Some(
                        "The paused session changed before it could be ended. Sync and review the latest copy.".into(),
                    );
                    IcedTask::none()
                } else {
                    let handoff = workspace.active_session.as_ref().unwrap();
                    let (now, mono) = self.now_and_mono();
                    let restore = self
                        .engine
                        .as_mut()
                        .map(|engine| engine.restore_handoff(handoff, now, mono));
                    if let Some(Err(error)) = restore {
                        self.sync_error = Some(error.to_string());
                        IcedTask::none()
                    } else {
                        self.refresh_history();
                        self.refresh_events();
                        return self.update(Message::EndSession);
                    }
                }
            }
            SyncCommandAction::Pause {
                handoff,
                close_window,
            } => {
                if let Some(engine) = self.engine.as_mut() {
                    if let Err(error) = engine.mark_handoff_released(
                        &handoff.session_id,
                        workspace.revision,
                        workspace.generation,
                    ) {
                        self.sync_error = Some(error.to_string());
                    }
                }
                if let Some(id) = close_window {
                    return iced::window::close(id);
                }
                IcedTask::none()
            }
            SyncCommandAction::EndSession(session_id) => {
                if let Some(engine) = self.engine.as_mut() {
                    if let Err(error) = engine.clear_local_handoff(&session_id) {
                        self.sync_error = Some(error.to_string());
                    }
                }
                IcedTask::none()
            }
            SyncCommandAction::MergeHistory(continue_start) => {
                if let Some(timer_id) = continue_start {
                    self.claim_for_start(timer_id)
                } else {
                    IcedTask::none()
                }
            }
            SyncCommandAction::Replay(command) => {
                match command {
                    SyncCommand::Claim { .. } => {
                        if let Some(handoff) = workspace.active_session.as_ref() {
                            if workspace.owner_host_id.as_deref()
                                == self
                                    .sync_config
                                    .as_ref()
                                    .map(|config| config.host_id.as_str())
                            {
                                let (now, mono) = self.now_and_mono();
                                if let Some(engine) = self.engine.as_mut() {
                                    if let Err(error) = engine.restore_handoff(handoff, now, mono) {
                                        self.sync_error = Some(error.to_string());
                                    }
                                }
                            }
                        }
                    }
                    SyncCommand::Pause { handoff, .. } => {
                        if let Some(engine) = self.engine.as_mut() {
                            if let Err(error) = engine.mark_handoff_released(
                                &handoff.session_id,
                                workspace.revision,
                                workspace.generation,
                            ) {
                                self.sync_error = Some(error.to_string());
                            }
                        }
                    }
                    SyncCommand::EndSession { history, .. } => {
                        if let Some(session) = history.sessions.last() {
                            if let Some(engine) = self.engine.as_mut() {
                                let _ = engine.clear_local_handoff(&session.id);
                            }
                        }
                    }
                    SyncCommand::Merge { .. } => {}
                }
                self.begin_sync_fetch()
            }
        };
        self.sync_status_from_workspace();
        follow_up
    }

    fn sync_status_from_workspace(&mut self) {
        if self.sync_error.is_some() {
            self.sync_status = "Sync failed".into();
            return;
        }
        if self.sync_busy {
            self.sync_status = "Syncing…".into();
            return;
        }
        if !self.sync_enabled() {
            self.sync_status = if self.sync_ui_enabled {
                "Set up sync".into()
            } else {
                "Sync off".into()
            };
            return;
        }
        if self.sync_client.is_none() {
            self.sync_status = "Sync failed".into();
            return;
        }
        let pending = self
            .engine
            .as_ref()
            .and_then(|engine| engine.pending_sync_commands().ok())
            .is_some_and(|commands| !commands.is_empty());
        if pending {
            self.sync_status = "Syncing…".into();
            return;
        }
        let Some(workspace) = self.sync_workspace.as_ref() else {
            self.sync_status = "Checking…".into();
            return;
        };
        self.sync_status = if self.sync_control_held() {
            "In use here".into()
        } else if self.remote_handoff_available() {
            "Paused session".into()
        } else if workspace.owner_host_id.is_some() {
            "In use elsewhere".into()
        } else {
            "Ready to start".into()
        };
    }

    fn parallel_timers(&self) -> bool {
        self.engine
            .as_ref()
            .is_some_and(|engine| engine.session().parallel)
    }

    pub(crate) fn can_start_timer(&self) -> bool {
        if self.sync_enabled() {
            if self.sync_error.is_some()
                || self.sync_client.is_none()
                || self.sync_busy
                || self.sync_workspace.is_none()
            {
                return false;
            }
            if self
                .engine
                .as_ref()
                .and_then(|engine| engine.pending_sync_commands().ok())
                .is_some_and(|commands| !commands.is_empty())
            {
                return false;
            }
            if self.remote_handoff_available() && !self.local_session_matches_remote_handoff() {
                return false;
            }
            if self.sync_workspace.as_ref().is_some_and(|workspace| {
                workspace.owner_host_id.is_some() && !self.sync_control_held()
            }) {
                return false;
            }
        }
        match &self.observer_config {
            ObserverConfig::Standalone => true,
            ObserverConfig::Unavailable(_) => false,
            ObserverConfig::Hubstaff(_) => {
                matches!(self.hubstaff_status, Some(HubstaffStatus::Tracking { .. }))
                    && self
                        .hubstaff_last_success
                        .is_some_and(|updated| updated.elapsed() <= HUBSTAFF_FRESHNESS)
                    && !self.hubstaff_pause_retry
                    && self.pending_start.is_none()
            }
        }
    }

    fn cancel_pending_start(&mut self) {
        self.start_intent_generation = self.start_intent_generation.wrapping_add(1);
        self.pending_start = None;
    }

    fn begin_start_probe(&mut self, timer_id: String) -> IcedTask<Message> {
        self.cancel_pending_start();
        let intent = self.start_intent_generation;
        self.pending_start = Some((timer_id, intent));
        self.hubstaff_status = Some(HubstaffStatus::Checking);
        self.begin_hubstaff_poll(Some(intent))
    }

    fn begin_hubstaff_poll(&mut self, start_intent: Option<u64>) -> IcedTask<Message> {
        let ObserverConfig::Hubstaff(path) = &self.observer_config else {
            return IcedTask::none();
        };
        if self.hubstaff_poll_pending {
            return IcedTask::none();
        }
        let path = path.clone();
        self.hubstaff_poll_pending = true;
        self.hubstaff_poll_id = self.hubstaff_poll_id.wrapping_add(1);
        self.hubstaff_last_poll_started = Some(Instant::now());
        if start_intent.is_some() {
            self.hubstaff_status = Some(HubstaffStatus::Checking);
        }
        let request_id = self.hubstaff_poll_id;
        let check_readiness = !self.hubstaff_ready;
        if check_readiness || start_intent.is_some() || self.hubstaff_startup_follow.is_some() {
            self.diagnose(format_args!(
                "poll_begin request={request_id} check_readiness={check_readiness} manual_intent={start_intent:?} startup_armed={}",
                self.hubstaff_startup_follow.is_some(),
            ));
        }
        IcedTask::perform(
            async move {
                if check_readiness {
                    provider::poll(&path).await
                } else {
                    provider::poll_status(&path).await
                }
            },
            move |result| Message::HubstaffPolled {
                request_id,
                start_intent,
                result,
            },
        )
    }

    fn poll_hubstaff_if_due(&mut self) -> IcedTask<Message> {
        if self.hubstaff_poll_pending
            || !matches!(self.observer_config, ObserverConfig::Hubstaff(_))
        {
            return IcedTask::none();
        }
        if self.pending_start.is_none()
            && self
                .hubstaff_retry_after
                .is_some_and(|deadline| Instant::now() < deadline)
        {
            return IcedTask::none();
        }
        let due = self
            .hubstaff_last_poll_started
            .is_none_or(|started| started.elapsed() >= HUBSTAFF_POLL_INTERVAL);
        if !due {
            return IcedTask::none();
        }
        let pending_intent = self.pending_start.as_ref().map(|(_, intent)| *intent);
        self.begin_hubstaff_poll(pending_intent)
    }

    fn handle_hubstaff_poll(
        &mut self,
        request_id: u64,
        start_intent: Option<u64>,
        result: Result<HubstaffSnapshot, ProviderError>,
    ) -> IcedTask<Message> {
        if request_id != self.hubstaff_poll_id || !self.hubstaff_poll_pending {
            return IcedTask::none();
        }
        self.hubstaff_poll_pending = false;
        if result.is_ok()
            && self
                .time_verifications
                .iter()
                .any(|interval| interval.ended_at.is_none())
        {
            self.verification_last_check = None;
        }
        let approved_tracking = result.as_ref().is_ok_and(|snapshot| snapshot.tracking);
        let duration_ms = self
            .hubstaff_last_poll_started
            .map(|at| at.elapsed().as_millis());
        match &result {
            Ok(snapshot)
                if !self.hubstaff_ready
                    || self.hubstaff_startup_follow.is_some()
                    || start_intent.is_some()
                    || approved_tracking
                        != matches!(
                            self.hubstaff_status,
                            Some(HubstaffStatus::Tracking { .. })
                        ) =>
            {
                self.diagnose(format_args!(
                    "poll_result request={request_id} duration_ms={duration_ms:?} tracking={} manual_intent={start_intent:?} startup_armed={}",
                    snapshot.tracking,
                    self.hubstaff_startup_follow.is_some(),
                ));
            }
            Err(error) => {
                let failures = self.hubstaff_poll_failures.saturating_add(1);
                self.diagnose(format_args!(
                    "poll_result request={request_id} duration_ms={duration_ms:?} error={:?} failures={failures} retry_ms={} manual_intent={start_intent:?} startup_armed={}",
                    error.0,
                    provider::retry_delay(failures).as_millis(),
                    self.hubstaff_startup_follow.is_some(),
                ));
            }
            Ok(_) => {}
        }
        let pause_reason = match result {
            Ok(snapshot) => {
                self.hubstaff_ready = true;
                self.hubstaff_poll_failures = 0;
                self.hubstaff_retry_after = None;
                self.hubstaff_last_success = Some(Instant::now());
                if snapshot.tracking {
                    self.hubstaff_status = Some(HubstaffStatus::Tracking {
                        project: snapshot.project,
                    });
                    None
                } else {
                    self.hubstaff_status = Some(HubstaffStatus::Stopped {
                        project: snapshot.project,
                    });
                    if (start_intent.is_none() && self.pending_start.is_none())
                        || self.parallel_timers()
                    {
                        self.remember_hubstaff_resume_candidate();
                    }
                    Some("Hubstaff reported tracking stopped.".to_owned())
                }
            }
            Err(error) => {
                self.hubstaff_ready = false;
                self.hubstaff_poll_failures = self.hubstaff_poll_failures.saturating_add(1);
                self.hubstaff_retry_after =
                    Some(Instant::now() + provider::retry_delay(self.hubstaff_poll_failures));
                self.hubstaff_last_success = None;
                let reason = error.0;
                self.hubstaff_status = Some(HubstaffStatus::Unavailable {
                    reason: reason.clone(),
                });
                self.mark_hubstaff_unverified(&reason);
                None
            }
        };

        if let Some(reason) = pause_reason {
            self.pause_for_hubstaff(&reason);
        }

        if self.hubstaff_last_success.is_some() {
            if approved_tracking && !self.hubstaff_pause_retry {
                let (now, mono) = self.now_and_mono();
                if let Some(engine) = self.engine.as_mut() {
                    match engine.verified_checkpoints(now, mono) {
                        Ok(checkpoints) => self.hubstaff_verified_checkpoints = checkpoints,
                        Err(error) => self.set_error(error),
                    }
                }
            } else {
                self.hubstaff_verified_checkpoints.clear();
            }
        }

        let start_matches = self
            .pending_start
            .as_ref()
            .is_some_and(|(_, intent)| Some(*intent) == start_intent);
        let mut sync_start_task = IcedTask::none();
        if start_matches {
            if approved_tracking && !self.hubstaff_pause_retry {
                if let Some((timer_id, _)) = self.pending_start.take() {
                    if self.in_current_session(&timer_id) {
                        if self.sync_enabled() && !self.sync_control_held() {
                            sync_start_task = self.claim_for_start(timer_id);
                        } else {
                            let id = timer_id.clone();
                            let started =
                                self.run(move |engine, now, mono| engine.start(&id, now, mono));
                            self.diagnose(format_args!(
                                "manual_start_result request={request_id} timer={timer_id} started={started}"
                            ));
                            if started {
                                self.focus(timer_id);
                                self.refresh_history();
                            }
                        }
                    }
                }
            } else {
                self.pending_start = None;
            }
        } else if let Some((_, pending_intent)) = self.pending_start.as_ref() {
            // An older poll cannot authorize a Start click made after it began.
            let pending_intent = *pending_intent;
            self.hubstaff_status = Some(HubstaffStatus::Checking);
            self.refresh_events();
            return self.begin_hubstaff_poll(Some(pending_intent));
        }

        if start_intent.is_none() && approved_tracking {
            let startup_task = self.follow_hubstaff_startup();
            sync_start_task = IcedTask::batch([sync_start_task, startup_task]);
            self.resume_hubstaff_target(request_id);
        }
        if approved_tracking {
            if let Some(engine) = &self.engine {
                self.hubstaff_verified_checkpoints.retain(|(id, _, _)| {
                    engine
                        .timer(id)
                        .is_some_and(|timer| timer.state == TimerState::Running)
                });
                for timer in engine.running_timers() {
                    if !self
                        .hubstaff_verified_checkpoints
                        .iter()
                        .any(|(id, _, _)| id == &timer.id)
                    {
                        self.hubstaff_verified_checkpoints.push((
                            timer.id.clone(),
                            Utc::now(),
                            timer.raw_elapsed_ms(),
                        ));
                    }
                }
            }
        }
        self.refresh_history();
        self.refresh_events();
        IcedTask::batch([sync_start_task, self.check_time_verifications()])
    }

    fn mark_hubstaff_unverified(&mut self, reason: &str) {
        if self.hubstaff_pause_retry {
            return;
        }
        let (now, mono) = self.now_and_mono();
        if let Some(engine) = self.engine.as_mut() {
            if let Err(error) = engine.mark_timers_unverified(
                &self.hubstaff_verified_checkpoints,
                reason,
                now,
                mono,
            ) {
                // If uncertainty cannot be saved, retain the existing durable
                // pause/retry boundary rather than counting unmarked time.
                self.remember_hubstaff_resume_candidate();
                self.pause_for_hubstaff("Could not save the unverified interval.");
                self.set_error(error);
            }
        }
        self.refresh_history();
        self.refresh_events();
    }

    pub(crate) fn verification_label(&self, task_id: Option<&str>) -> Option<&'static str> {
        let intervals = || {
            self.time_verifications
                .iter()
                .filter(|interval| task_id.is_none_or(|id| interval.task_id == id))
        };
        if intervals().any(|interval| interval.state == VerificationState::Unverified) {
            Some("Unverified")
        } else {
            None
        }
    }

    fn check_time_verifications(&mut self) -> IcedTask<Message> {
        if self.verification_check_pending
            || !matches!(self.observer_config, ObserverConfig::Hubstaff(_))
            || self
                .hubstaff_last_success
                .is_none_or(|at| at.elapsed() > HUBSTAFF_FRESHNESS)
            || self
                .verification_last_check
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(5))
        {
            return IcedTask::none();
        }
        let tracking = match self.hubstaff_status {
            Some(HubstaffStatus::Tracking { .. }) => true,
            Some(HubstaffStatus::Stopped { .. }) => false,
            _ => return IcedTask::none(),
        };
        let intervals: Vec<_> = self
            .time_verifications
            .iter()
            .filter(|interval| {
                interval.ended_at.is_some() && interval.state == VerificationState::Unverified
            })
            .cloned()
            .collect();
        if intervals.is_empty() {
            return IcedTask::none();
        }
        self.verification_check_pending = true;
        self.verification_last_check = Some(Instant::now());
        let path = self.hubstaff_audit_path.clone();
        IcedTask::perform(
            verification::check_audit(path, intervals, Utc::now(), tracking),
            Message::HubstaffVerificationChecked,
        )
    }

    fn cancel_hubstaff_auto_resume(&mut self) {
        self.hubstaff_resume_candidate = None;
        self.hubstaff_resume_target = None;
    }

    fn cancel_local_hubstaff_automation(&mut self, action: &str) {
        if self.hubstaff_resume_target.is_some() || self.hubstaff_resume_candidate.is_some() {
            self.diagnose(format_args!("resume_cancelled action={action}"));
        }
        self.cancel_hubstaff_auto_resume();
        if self.hubstaff_startup_follow.take().is_some() {
            self.diagnose(format_args!("startup_cancelled action={action}"));
        }
    }

    fn disarm_hubstaff_timer(&mut self, id: &str) {
        if let Some(candidate) = &mut self.hubstaff_resume_candidate {
            candidate.timer_ids.retain(|timer| timer != id);
            if candidate.timer_ids.is_empty() {
                self.hubstaff_resume_candidate = None;
            }
        }
        if let Some(target) = &mut self.hubstaff_resume_target {
            target.timer_ids.retain(|timer| timer != id);
            if target.timer_ids.is_empty() {
                self.hubstaff_resume_target = None;
            }
        }
    }

    fn remember_hubstaff_resume_candidate(&mut self) {
        if self.hubstaff_pause_retry
            || self.hubstaff_resume_candidate.is_some()
            || self.hubstaff_resume_target.is_some()
        {
            return;
        }
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let timer_ids: Vec<_> = engine
            .running_timers()
            .map(|timer| timer.id.clone())
            .collect();
        if !timer_ids.is_empty() {
            self.hubstaff_resume_candidate = Some(HubstaffResumeCandidate {
                session_id: engine.session().id.clone(),
                timer_ids,
            });
        }
    }

    fn arm_hubstaff_resume_candidate(&mut self) {
        let Some(candidate) = self.hubstaff_resume_candidate.take() else {
            return;
        };
        let Some(engine) = self
            .engine
            .as_ref()
            .filter(|engine| engine.session().id == candidate.session_id)
        else {
            return;
        };
        let mut timer_ids = Vec::new();
        for id in candidate.timer_ids {
            // A sleep pause still requires a manual resume.
            if !engine
                .timer(&id)
                .is_some_and(|timer| timer.state == TimerState::Paused)
            {
                continue;
            }
            match engine.events(&id) {
                Ok(events)
                    if events
                        .last()
                        .is_some_and(|event| event.kind == lbx_timer::EventKind::Pause) =>
                {
                    timer_ids.push(id);
                }
                Ok(_) => {}
                Err(error) => {
                    self.set_error(error);
                    return;
                }
            }
        }
        if !timer_ids.is_empty() {
            self.diagnose(format_args!(
                "resume_armed source=automatic_pause timers={timer_ids:?} after_request={}",
                self.hubstaff_poll_id,
            ));
            self.hubstaff_resume_target = Some(HubstaffResumeTarget {
                session_id: candidate.session_id,
                timer_ids,
                armed_after_poll_id: self.hubstaff_poll_id,
                reason: "Triggered by Hubstaff: tracking confirmed after an automatic pause.",
            });
        }
    }

    fn resume_hubstaff_target(&mut self, request_id: u64) {
        if self.sync_enabled() && !self.sync_control_held() {
            return;
        }
        let eligible = self
            .hubstaff_resume_target
            .as_ref()
            .is_some_and(|target| request_id != target.armed_after_poll_id);
        if !eligible || self.hubstaff_pause_retry || self.pending_start.is_some() {
            return;
        }
        let Some(target) = self.hubstaff_resume_target.take() else {
            return;
        };
        let preserve_focus = target.timer_ids.len() > 1;
        let mut failure = None;
        for timer_id in target.timer_ids {
            let is_resumable = self.engine.as_ref().is_some_and(|engine| {
                engine.session().id == target.session_id
                    && engine.timer(&timer_id).is_some_and(|timer| {
                        matches!(timer.state, TimerState::Paused | TimerState::Unstarted)
                    })
            });
            if !is_resumable {
                self.diagnose(format_args!(
                    "resume_skipped request={request_id} timer={timer_id} reason=target_no_longer_resumable"
                ));
                continue;
            }
            let started = self.run(|engine, now, mono| {
                engine.start_with_reason(&timer_id, now, mono, target.reason)
            });
            self.diagnose(format_args!(
                "resume_result request={request_id} timer={timer_id} started={started} error={:?}",
                self.error_message,
            ));
            if !started {
                failure = self.error_message.clone();
            } else if !preserve_focus {
                self.focus(timer_id);
            }
        }
        if let Some(error) = failure {
            self.error_message = Some(error);
        }
    }

    fn arm_hubstaff_selected_target(&mut self, timer_id: &str, source: &str) {
        let is_fresh_stopped = matches!(
            self.hubstaff_status.as_ref(),
            Some(HubstaffStatus::Stopped { .. })
        ) && self
            .hubstaff_last_success
            .is_some_and(|updated| updated.elapsed() <= HUBSTAFF_FRESHNESS);
        if !matches!(&self.observer_config, ObserverConfig::Hubstaff(_)) || !is_fresh_stopped {
            return;
        }
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let Some(timer) = engine
            .timer(timer_id)
            .filter(|timer| matches!(timer.state, TimerState::Paused | TimerState::Unstarted))
        else {
            return;
        };
        self.diagnose(format_args!(
            "resume_armed source={source} timer={timer_id} after_request={}",
            self.hubstaff_poll_id,
        ));
        self.hubstaff_resume_target = Some(HubstaffResumeTarget {
            session_id: engine.session().id.clone(),
            timer_ids: vec![timer.id.clone()],
            armed_after_poll_id: self.hubstaff_poll_id,
            reason:
                "Triggered by Hubstaff: tracking confirmed after choosing this timer while stopped.",
        });
    }

    fn follow_hubstaff_startup(&mut self) -> IcedTask<Message> {
        let Some(session_id) = self.hubstaff_startup_follow.take() else {
            return IcedTask::none();
        };
        if self.hubstaff_pause_retry || self.pending_start.is_some() {
            self.diagnose(format_args!(
                "startup_deferred pause_retry={} manual_pending={}",
                self.hubstaff_pause_retry,
                self.pending_start.is_some(),
            ));
            self.hubstaff_startup_follow = Some(session_id);
            return IcedTask::none();
        }
        if !self
            .engine
            .as_ref()
            .is_some_and(|engine| engine.session().id == session_id)
        {
            self.diagnose(format_args!("startup_skipped reason=session_changed"));
            return IcedTask::none();
        }
        let Some(timer_id) = self
            .focused_timer()
            .filter(|timer| timer.state == TimerState::Unstarted)
            .map(|timer| timer.id.clone())
        else {
            self.diagnose(format_args!(
                "startup_skipped reason=no_unstarted_timer focused_state={:?}",
                self.focused_timer().map(|timer| timer.state),
            ));
            return IcedTask::none();
        };
        if self.sync_enabled() && !self.sync_control_held() {
            if self.sync_workspace.as_ref().is_some_and(|workspace| {
                workspace.owner_host_id.is_some() || workspace.active_session.is_some()
            }) {
                self.diagnose(format_args!("startup_skipped reason=workspace_not_idle"));
                return IcedTask::none();
            }
            return self.claim_for_start(timer_id);
        }
        if !self.can_start_timer() {
            self.hubstaff_startup_follow = Some(session_id);
            return IcedTask::none();
        }
        let id = timer_id.clone();
        let started = self.run(move |engine, now, mono| {
            engine.start_with_reason(
                &id,
                now,
                mono,
                "Triggered by Hubstaff: tracking confirmed at launch.",
            )
        });
        self.diagnose(format_args!(
            "startup_result session={session_id} timer={timer_id} started={started} error={:?}",
            self.error_message,
        ));
        if started {
            self.focus(timer_id);
            self.refresh_history();
        }
        IcedTask::none()
    }

    fn pause_for_hubstaff(&mut self, reason: &str) {
        let is_running = self
            .engine
            .as_ref()
            .is_some_and(|engine| engine.running().is_some());
        if !is_running && !self.hubstaff_pause_retry {
            return;
        }
        if !is_running {
            self.hubstaff_pause_retry = false;
            self.hubstaff_pause_reason = None;
            self.hubstaff_pause_boundary = None;
            return;
        }
        if self.hubstaff_pause_reason.is_none() {
            self.hubstaff_pause_reason = Some(format!(
                "Triggered by Hubstaff. {} The timer paused when this state was observed; polling and CLI response time can delay detection.",
                reason
            ));
        }
        if self.hubstaff_pause_boundary.is_none() {
            self.hubstaff_pause_boundary = Some(self.now_and_mono());
        }
        let (detected_at, detected_mono) = *self
            .hubstaff_pause_boundary
            .as_ref()
            .expect("Hubstaff pause boundary is set");
        let details = self.hubstaff_pause_reason.clone().unwrap_or_default();
        if self
            .run(|engine, _, _| engine.pause_all_with_reason(detected_at, detected_mono, &details))
        {
            self.hubstaff_pause_retry = false;
            self.hubstaff_pause_reason = None;
            self.hubstaff_pause_boundary = None;
            self.arm_hubstaff_resume_candidate();
            self.refresh_history();
            self.refresh_events();
        } else {
            self.hubstaff_pause_retry = true;
        }
    }

    fn flush_pending_hubstaff_pause(&mut self) -> bool {
        if !self.hubstaff_pause_retry {
            return true;
        }
        let reason = self
            .hubstaff_pause_reason
            .clone()
            .unwrap_or_else(|| "Hubstaff pause is still waiting to be saved.".to_owned());
        self.pause_for_hubstaff(&reason);
        !self.hubstaff_pause_retry
    }

    fn expire_hubstaff_state(&mut self) -> bool {
        let stale = self
            .hubstaff_last_success
            .is_some_and(|updated| updated.elapsed() > HUBSTAFF_FRESHNESS);
        if !stale || !matches!(self.observer_config, ObserverConfig::Hubstaff(_)) {
            return false;
        }
        self.hubstaff_last_success = None;
        self.hubstaff_ready = false;
        self.diagnose(format_args!("status_expired"));
        let reason = "Hubstaff status is stale.".to_owned();
        self.hubstaff_status = Some(HubstaffStatus::Unavailable {
            reason: reason.clone(),
        });
        self.mark_hubstaff_unverified(&reason);
        true
    }

    pub(crate) fn update(&mut self, message: Message) -> IcedTask<Message> {
        match message {
            Message::OpenSettings => self.open_settings(),
            Message::CloseSettings => {
                self.settings_open = false;
                self.settings_test_request_id = self.settings_test_request_id.wrapping_add(1);
                self.settings_test_pending = false;
            }
            Message::SettingsServerChanged(server_url) => {
                self.settings_server_url = server_url;
                self.settings_test_request_id = self.settings_test_request_id.wrapping_add(1);
                self.settings_test_pending = false;
                self.settings_tested_url = None;
                self.settings_test_succeeded = false;
                self.settings_status = None;
            }
            Message::TestSettingsConnection => return self.test_settings_connection(),
            Message::SettingsConnectionTested {
                request_id,
                server_url,
                result,
            } => self.handle_settings_connection_test(request_id, server_url, result),
            Message::SaveEnableSync => return self.save_and_enable_sync(),
            Message::SyncNow => return self.begin_sync_fetch(),
            Message::ResumeSharedSession => return self.resume_shared_session(),
            Message::RetryHandoffRequest => return self.retry_handoff_request(),
            Message::HandoffRequestSent {
                epoch,
                request_id,
                owner_host_id,
                generation,
                session_id,
                result,
            } => {
                return self.handle_handoff_request_sent(
                    epoch,
                    request_id,
                    owner_host_id,
                    generation,
                    session_id,
                    result,
                );
            }
            Message::HandoffRequestStatusFetched {
                epoch,
                request_id,
                result,
            } => return self.handle_handoff_request_status(epoch, request_id, result),
            Message::OwnerHandoffRequestFetched {
                owner_host_id,
                generation,
                result,
            } => return self.handle_owner_handoff_request(owner_host_id, generation, result),
            Message::SyncFetched(result) => return self.handle_sync_fetched(result),
            Message::SyncCommandFinished {
                action,
                operation_id,
                result,
            } => return self.handle_sync_command_finished(*action, operation_id, result),
            Message::ToggleMiniMode => {
                self.mini_mode = true;
                return iced::window::oldest().and_then(|id| {
                    iced::window::size(id).then(move |size| {
                        iced::window::is_maximized(id)
                            .map(move |maximized| Message::MiniWindowReady(id, size, maximized))
                    })
                });
            }
            Message::ToggleMiniTimerPicker => self.mini_picker_open = !self.mini_picker_open,
            Message::ExitMiniMode => {
                self.mini_mode = false;
                self.mini_picker_open = false;
                if let Some((id, size, maximized)) = self.full_window.take() {
                    return replace_window(id, size, maximized).1;
                }
            }
            Message::MiniWindowReady(id, size, maximized) => {
                if self.mini_mode {
                    let (mini, switch) = replace_window(id, MINI_WINDOW_SIZE.into(), false);
                    self.full_window = Some((mini, size, maximized));
                    return switch;
                }
            }
            Message::CloseRequested(id) => {
                self.cancel_pending_start();
                self.cancel_local_hubstaff_automation("window_close");
                if !self.flush_pending_hubstaff_pause() {
                    return IcedTask::none();
                }
                if !self.save_details() {
                    return IcedTask::none();
                }
                if self.sync_enabled() {
                    let (now, mono) = self.now_and_mono();
                    let handoff = match self
                        .engine
                        .as_mut()
                        .map(|engine| engine.pause_for_close_handoff(now, mono))
                    {
                        Some(Ok(Some(handoff))) => handoff,
                        Some(Ok(None)) => return iced::window::close(id),
                        Some(Err(error)) => {
                            self.set_error(error);
                            return IcedTask::none();
                        }
                        None => return IcedTask::none(),
                    };
                    self.refresh_history();
                    self.refresh_events();
                    if self.sync_control_held() {
                        return self.send_pause_command(handoff, Some(id));
                    }
                    return iced::window::close(id);
                }
                if !self.run(|engine, now, mono| engine.pause_for_close(now, mono)) {
                    return IcedTask::none();
                }
                return iced::window::close(id);
            }
            Message::Tick => {
                self.tick();
                let sync = if self.sync_initial_check {
                    self.sync_initial_check = false;
                    self.begin_sync_fetch()
                } else {
                    IcedTask::none()
                };
                let handoff = self.poll_sync_handoff_requests();
                return IcedTask::batch([
                    sync,
                    handoff,
                    self.poll_hubstaff_if_due(),
                    self.check_time_verifications(),
                ]);
            }
            Message::HubstaffVerificationChecked(results) => {
                self.verification_check_pending = false;
                if let Some(engine) = self.engine.as_mut() {
                    if let Err(error) = engine.save_verification_results(&results) {
                        self.set_error(error);
                    }
                }
                self.refresh_history();
            }
            Message::HubstaffPolled {
                request_id,
                start_intent,
                result,
            } => {
                return self.handle_hubstaff_poll(request_id, start_intent, result);
            }
            Message::Start(timer_id) => {
                self.diagnose(format_args!("manual_start_requested timer={timer_id}"));
                self.cancel_local_hubstaff_automation("manual_start");
                if !self.save_details() {
                    return IcedTask::none();
                }
                if self.sync_enabled() && !self.sync_control_held() {
                    match &self.observer_config {
                        ObserverConfig::Hubstaff(_) => {
                            let task = self.begin_start_probe(timer_id);
                            self.refresh_events();
                            return task;
                        }
                        ObserverConfig::Unavailable(_) => {
                            self.cancel_pending_start();
                            return IcedTask::none();
                        }
                        ObserverConfig::Standalone => return self.claim_for_start(timer_id),
                    }
                }
                match &self.observer_config {
                    ObserverConfig::Hubstaff(_) => {
                        let task = self.begin_start_probe(timer_id);
                        self.refresh_events();
                        return task;
                    }
                    ObserverConfig::Unavailable(_) => {
                        self.cancel_pending_start();
                        return IcedTask::none();
                    }
                    ObserverConfig::Standalone => {}
                }
                let id = timer_id.clone();
                if self.run(move |engine, now, mono| engine.start(&id, now, mono)) {
                    self.focus(timer_id);
                }
                self.refresh_history();
            }
            Message::SetParallel(parallel) => {
                if !self.require_sync_session_editable() {
                    return IcedTask::none();
                }
                if self.run(|engine, _, _| engine.set_parallel(parallel)) {
                    if !parallel
                        && self
                            .hubstaff_resume_target
                            .as_ref()
                            .is_some_and(|target| target.timer_ids.len() > 1)
                    {
                        self.cancel_hubstaff_auto_resume();
                    }
                    self.refresh_history();
                }
            }
            Message::Pause(timer_id) => {
                if let Some(id) = timer_id.as_deref().filter(|_| self.parallel_timers()) {
                    if self
                        .pending_start
                        .as_ref()
                        .is_some_and(|(pending, _)| pending == id)
                    {
                        self.cancel_pending_start();
                    }
                    self.disarm_hubstaff_timer(id);
                } else {
                    self.cancel_pending_start();
                    self.cancel_local_hubstaff_automation("pause");
                }
                if !self.flush_pending_hubstaff_pause() {
                    return IcedTask::none();
                }
                let paused = self.run(|engine, now, mono| match &timer_id {
                    Some(id) => engine.pause_timer(id, now, mono),
                    None => engine.pause(now, mono),
                });
                if paused
                    && self.sync_control_held()
                    && self
                        .engine
                        .as_ref()
                        .is_some_and(|engine| engine.running_timers().next().is_none())
                {
                    let (now, mono) = self.now_and_mono();
                    let handoff = match self
                        .engine
                        .as_mut()
                        .map(|engine| engine.pause_for_handoff(now, mono))
                    {
                        Some(Ok(handoff)) => Some(handoff),
                        Some(Err(error)) => {
                            self.set_error(error);
                            None
                        }
                        None => None,
                    };
                    if let Some(handoff) = handoff {
                        self.refresh_history();
                        self.refresh_events();
                        return self.send_pause_command(handoff, None);
                    }
                }
                self.refresh_history();
            }
            Message::EndSession => {
                if self.sync_enabled() && !self.sync_control_held() {
                    return self.claim_for_end();
                }
                self.cancel_pending_start();
                self.cancel_local_hubstaff_automation("end_session");
                if !self.flush_pending_hubstaff_pause() {
                    return IcedTask::none();
                }
                if !self.save_details() {
                    return IcedTask::none();
                }
                let ending = self.current_session_id().map(str::to_owned);
                if self.run(|engine, now, mono| engine.end_session(now, mono).map(|_| ())) {
                    // A fresh session: Details, notices, and pending dialogs
                    // about the ended one no longer apply.
                    self.reset_to_current_session();
                    if self.sync_enabled() {
                        if let (Some(session_id), Some(workspace), Some(config), Some(engine)) = (
                            ending,
                            self.sync_workspace.as_ref(),
                            self.sync_config.as_ref(),
                            self.engine.as_ref(),
                        ) {
                            let history = match engine.export_history() {
                                Ok(history) => history,
                                Err(error) => {
                                    self.sync_error = Some(error.to_string());
                                    return IcedTask::none();
                                }
                            };
                            let command = SyncCommand::EndSession {
                                expected_revision: workspace.revision,
                                host_id: config.host_id.clone(),
                                generation: workspace.generation,
                                operation_id: Uuid::new_v4().to_string(),
                                history,
                            };
                            return self.begin_sync_command(
                                command,
                                SyncCommandAction::EndSession(session_id),
                            );
                        }
                    }
                }
                self.refresh_history();
            }
            Message::AddTimer => {
                if !self.require_sync_session_editable() {
                    return IcedTask::none();
                }
                self.cancel_pending_start();
                let result = self.engine.as_mut().map(TimerEngine::add_timer);
                if let Some(Err(error)) = result {
                    self.set_error(error);
                }
            }
            Message::RemoveTimer(timer_id) => {
                if !self.require_sync_session_editable() {
                    return IcedTask::none();
                }
                self.cancel_local_hubstaff_automation("remove_timer");
                if self.pending_start.is_some() {
                    self.cancel_pending_start();
                }
                let result = self
                    .engine
                    .as_mut()
                    .map(|engine| engine.remove_timer(&timer_id));
                match result {
                    Some(Ok(())) => {
                        if self.focused_id.as_deref() == Some(timer_id.as_str()) {
                            self.focused_id = None;
                            if let Some(id) = self.focused_timer().map(|timer| timer.id.clone()) {
                                self.focus(id);
                            }
                        } else if self.selected_id.as_deref() == Some(timer_id.as_str()) {
                            self.selected_id = self.focused_id.clone();
                            self.load_selected();
                        }
                    }
                    Some(Err(error)) => self.set_error(error),
                    None => {}
                }
            }
            Message::FocusTimer(timer_id) => {
                self.mini_picker_open = false;
                if !self.parallel_timers() {
                    self.cancel_pending_start();
                    self.cancel_local_hubstaff_automation("focus_timer");
                }
                if self.save_details() && self.in_current_session(&timer_id) {
                    self.focus(timer_id.clone());
                    if !self.parallel_timers() {
                        self.arm_hubstaff_selected_target(&timer_id, "selection");
                    }
                }
            }
            Message::SelectTask(task_id) => {
                let in_session = self.in_current_session(&task_id);
                if !in_session || !self.parallel_timers() {
                    self.cancel_pending_start();
                    self.cancel_local_hubstaff_automation("select_task");
                }
                if self.save_details() {
                    if in_session {
                        self.focus(task_id.clone());
                        if !self.parallel_timers() {
                            self.arm_hubstaff_selected_target(&task_id, "selection");
                        }
                    } else if self.history_task(&task_id).is_some() {
                        self.selected_id = Some(task_id);
                        self.load_selected();
                    }
                }
            }
            Message::RevealSession(id) => {
                self.expanded_sessions.insert(id);
                self.refresh_history();
            }
            Message::ResumeSession(id) => {
                if !self.require_sync_session_editable() {
                    return IcedTask::none();
                }
                self.cancel_pending_start();
                self.cancel_local_hubstaff_automation("resume_session");
                let has_time = self
                    .engine
                    .as_ref()
                    .is_some_and(|engine| engine.session().has_recorded_time());
                if has_time {
                    // Ask whether to add to or end the current session.
                    self.pending_resume = Some(id);
                } else {
                    self.load_into_session(id, LoadMode::AddToCurrent);
                }
            }
            Message::ConfirmResume(mode) => {
                if !self.require_sync_session_editable() {
                    return IcedTask::none();
                }
                self.cancel_pending_start();
                self.cancel_local_hubstaff_automation("confirm_resume");
                if let Some(id) = self.pending_resume.take() {
                    self.load_into_session(id, mode);
                }
            }
            Message::CancelResume => {
                self.pending_resume = None;
            }
            Message::RequestTimerMove(id) => {
                if self.can_move_timer(&id) {
                    self.pending_timer_move = Some(id);
                }
            }
            Message::ConfirmTimerMove => {
                if !self.require_sync_session_editable() {
                    return IcedTask::none();
                }
                if let Some(id) = self.pending_timer_move.take() {
                    self.move_timer_to_own_session(id);
                }
            }
            Message::CancelTimerMove => self.pending_timer_move = None,
            Message::OpenReport(source_id) => self.open_report(source_id, false),
            Message::RefreshReport => {
                if let Some(report) = self.report.take() {
                    self.open_report(report.source_id, report.show_recordings);
                }
            }
            Message::CloseReport => self.report = None,
            Message::CopyReport => {
                if let Some(text) = self.report_text() {
                    return iced::clipboard::write(text);
                }
            }
            Message::ToggleReportRecordings => {
                if let Some(report) = self.report.as_mut() {
                    report.show_recordings = !report.show_recordings;
                }
            }
            Message::ToggleSession(key) => {
                if !self.expanded_sessions.remove(&key) {
                    self.expanded_sessions.insert(key);
                }
                self.refresh_history();
            }
            Message::NameChanged(value) => self.edit_details(|app| app.name = value),
            Message::NotesEdited(action) => {
                if action.is_edit() {
                    self.edit_details(|app| app.notes.perform(action));
                } else if self.details_editable() {
                    self.notes.perform(action);
                }
            }
            Message::SaveDetails => {
                if self.save_details() {
                    self.load_selected();
                    self.refresh_history();
                }
            }
            Message::ToggleDetails => {
                self.details_expanded = !self.details_expanded;
            }
            Message::ToggleHistory => {
                self.history_expanded = !self.history_expanded;
                if self.history_expanded {
                    self.refresh_history();
                }
            }
            Message::DismissNotice => {
                self.notice = None;
                if let Some(engine) = self.engine.as_mut() {
                    engine.clear_notice();
                }
            }
        }
        self.refresh_events();
        IcedTask::none()
    }

    /// Advance the running timer. Only what a tick can change is refreshed:
    /// an idle app does no work, and the event log is reloaded only when the
    /// tick recorded an event (a pause after sleep).
    fn tick(&mut self) {
        let expired = self.expire_hubstaff_state();
        if !expired {
            match self.hubstaff_status.as_ref() {
                Some(HubstaffStatus::Stopped { .. }) => {
                    self.pause_for_hubstaff("Hubstaff reports tracking stopped.");
                }
                _ if self.hubstaff_pause_retry => {
                    let reason = self
                        .hubstaff_pause_reason
                        .clone()
                        .unwrap_or_else(|| "Hubstaff status could not be saved.".to_owned());
                    self.pause_for_hubstaff(&reason);
                }
                _ => {}
            }
        }
        let (now, mono) = self.now_and_mono();
        let Some(engine) = self.engine.as_mut() else {
            return;
        };
        if self.hubstaff_pause_retry
            || matches!(self.hubstaff_status, Some(HubstaffStatus::Stopped { .. }))
        {
            return;
        }
        let was_running = engine.running().is_some();
        let result = engine.tick(now, mono);
        let still_running = engine.running().is_some();
        self.notice = engine.notice().map(str::to_owned);
        if let Err(error) = result {
            self.set_error(error);
        }
        if was_running {
            // History shows the running timer's time, also while its
            // disclosure is collapsed (the wide layout always shows it).
            self.refresh_history();
        }
        if was_running && !still_running {
            self.refresh_events();
        }
    }

    fn move_timer_to_own_session(&mut self, id: String) {
        if !self.require_sync_session_editable() {
            return;
        }
        if !self.save_details() {
            return;
        }
        let was_focused = self.focused_id.as_deref() == Some(id.as_str());
        let mut destination = None;
        if !self.run(|engine, _, _| {
            destination = Some(engine.move_timer_to_own_session(&id)?);
            Ok(())
        }) {
            return;
        }
        if self
            .pending_start
            .as_ref()
            .is_some_and(|(timer, _)| timer == &id)
        {
            self.cancel_pending_start();
        }
        self.disarm_hubstaff_timer(&id);
        if was_focused {
            self.focused_id = self.focused_timer().map(|timer| timer.id.clone());
        }
        self.expanded_sessions.extend(destination);
        self.refresh_history();
        self.refresh_events();
    }

    /// Apply an edit to the Details form and save it. Past timers are
    /// read-only, so edits to them are ignored.
    fn edit_details(&mut self, edit: impl FnOnce(&mut Self)) {
        if !self.details_editable() {
            return;
        }
        edit(self);
        if self.save_details() {
            self.refresh_history();
        }
    }

    pub(crate) fn subscription(&self) -> Subscription<Message> {
        let tick = if self.engine.is_some() {
            time::every(TICK_INTERVAL).map(|_| Message::Tick)
        } else {
            Subscription::none()
        };
        let exit_mini = if self.mini_mode {
            iced::event::listen_with(|event, _, _| match event {
                iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
                    repeat: false,
                    ..
                }) => Some(Message::ExitMiniMode),
                _ => None,
            })
        } else {
            Subscription::none()
        };
        Subscription::batch([
            tick,
            exit_mini,
            iced::window::close_requests().map(Message::CloseRequested),
        ])
    }
}

pub(crate) fn database_path_from_args() -> std::path::PathBuf {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--db" {
            if let Some(path) = args.next() {
                return path.into();
            }
        }
    }
    default_database_path()
}

fn sync_startup_decision(
    explicit_database: bool,
    explicitly_enabled: bool,
    config_available: bool,
    database_has_sync_state: bool,
) -> Result<bool, &'static str> {
    if explicit_database && !explicitly_enabled {
        return if database_has_sync_state {
            Err("This database contains sync state. Reopen with --sync to use its configured workspace.")
        } else {
            Ok(false)
        };
    }
    if config_available {
        return Ok(true);
    }
    if database_has_sync_state {
        Err("This database contains sync state but no valid sync configuration is available. Restore the matching server URL and workspace configuration before opening it.")
    } else if explicitly_enabled {
        Err("Sync was requested with --sync, but no sync configuration is available. Run --sync-server URL first.")
    } else {
        Ok(false)
    }
}
