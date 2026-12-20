//! UI tests: real widget interactions through `iced_test::Simulator`.

mod screenshots;

use super::format::*;
use super::*;
use chrono::TimeZone;
use iced::Theme;
use lbx_timer::provider::{HubstaffSnapshot, HubstaffStatus, ObserverConfig, ProviderError};
use lbx_timer::storage::{
    PortableEvent, PortableHistory, PortableSession, PortableTask, PortableVerification, SessionEnd,
};
use lbx_timer::sync::{HandoffTimerState, PortableHandoffTimer, SyncCommand};
use lbx_timer::sync_diagnostics::{append_path_suffix, SyncDiagnosticReason};
use lbx_timer::verification::VerificationState;
use lbx_timer::{Event, EventCause, EventKind, TaskState, TimerState, MAX_TIMERS};
use std::time::{Duration, Instant};

static SETTINGS_CONFIG_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct SyncConfigEnv(Option<std::ffi::OsString>);

impl SyncConfigEnv {
    fn point_to(path: &std::path::Path) -> Self {
        let previous = std::env::var_os("LBX_TIMER_SYNC_CONFIG");
        std::env::set_var("LBX_TIMER_SYNC_CONFIG", path);
        Self(previous)
    }
}

impl Drop for SyncConfigEnv {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            std::env::set_var("LBX_TIMER_SYNC_CONFIG", value);
        } else {
            std::env::remove_var("LBX_TIMER_SYNC_CONFIG");
        }
    }
}

const SIZE: (f32, f32) = WINDOW_SIZE;
/// Viewport for driving clicks: tall enough that targets a user would
/// scroll to are on screen. Geometry checks use the real window `SIZE`.
const TALL: (f32, f32) = (WINDOW_SIZE.0, 2_000.0);

struct TempDb(std::path::PathBuf);

impl TempDb {
    fn new(name: &str) -> Self {
        Self(std::env::temp_dir().join(format!("lbx-ui-{name}-{}.db", uuid::Uuid::new_v4())))
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in [
            "",
            ".lock",
            "-wal",
            "-shm",
            ".hubstaff.log",
            ".hubstaff.log.1",
            ".sync.log",
            ".sync.log.1",
            ".sync.log.lock",
        ] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

fn at(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms)
        .single()
        .expect("valid timestamp")
}

fn synthetic_shared_history() -> PortableHistory {
    let sessions = (0..12)
        .map(|index| PortableSession {
            parallel: false,
            id: format!("synthetic-session-{index}"),
            started_at: at(0),
            ended_at: at(100_000),
            end_reason: SessionEnd::User,
        })
        .collect::<Vec<_>>();

    let tasks = (0..23)
        .map(|index| {
            let session_index = index / 2;
            let id = format!("synthetic-timer-{index}");
            let continues_task_id = ((2..20).contains(&index) && index % 2 == 0)
                .then(|| format!("synthetic-timer-{}", index - 2));
            let series_id = continues_task_id
                .as_ref()
                .map(|_| "synthetic-timer-0".to_owned())
                .unwrap_or_else(|| id.clone());
            PortableTask {
                id,
                session_id: format!("synthetic-session-{session_index}"),
                position: index % 2 + 1,
                series_id,
                continues_task_id,
                name: format!("Synthetic task {index}"),
                notes: "synthetic test fixture".into(),
                state: TaskState::Completed,
                created_at: at(0),
                updated_at: at(100_000),
                completed_at: Some(at(100_000)),
                elapsed_ms: 1_000,
            }
        })
        .collect::<Vec<_>>();

    let mut next_position = [0_i64; 12];
    let events = (0..255)
        .map(|index| {
            let task_index = index % tasks.len();
            let session_index = task_index / 2;
            let session_position = next_position[session_index];
            next_position[session_index] += 1;
            PortableEvent {
                sync_id: format!("synthetic-event-{index}"),
                session_position,
                task_id: tasks[task_index].id.clone(),
                kind: if index % 2 == 0 {
                    EventKind::Start
                } else {
                    EventKind::Pause
                },
                occurred_at: at(1_000 + index as i64),
                elapsed_ms: 1_000,
                details: Some("synthetic test fixture".into()),
                cause: None,
                related_task_id: None,
            }
        })
        .collect::<Vec<_>>();

    let verifications = (0..100)
        .map(|index| PortableVerification {
            sync_id: format!("synthetic-verification-{index}"),
            task_id: tasks[index % tasks.len()].id.clone(),
            started_at: at(1_000),
            ended_at: Some(at(2_000)),
            elapsed_start_ms: 0,
            elapsed_end_ms: Some(0),
            state: VerificationState::Confirmed,
            reason: "synthetic test fixture".into(),
            evidence: String::new(),
            excluded_ranges: Vec::new(),
            excluded_ms: 0,
        })
        .collect();

    PortableHistory {
        format_version: 1,
        sessions,
        tasks,
        events,
        verifications,
    }
}

fn history_counts(history: &PortableHistory) -> (usize, usize, usize, usize, usize) {
    (
        history.sessions.len(),
        history.tasks.len(),
        history.events.len(),
        history
            .tasks
            .iter()
            .filter(|task| task.continues_task_id.is_some())
            .count(),
        history.verifications.len(),
    )
}

fn deliver(app: &mut App, messages: Vec<Message>) {
    for message in messages {
        let _ = app.update(message);
    }
}

fn click_text(app: &mut App, label: &str) {
    let size = if app.mini_mode {
        MINI_WINDOW_SIZE
    } else {
        TALL
    };
    let messages = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), size, app.view());
        ui.click(label)
            .unwrap_or_else(|error| panic!("could not click {label:?}: {error}"));
        ui.into_messages().collect::<Vec<_>>()
    };
    deliver(app, messages);
}

fn click_id(app: &mut App, id: &str) {
    let size = if app.mini_mode {
        MINI_WINDOW_SIZE
    } else {
        TALL
    };
    let messages = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), size, app.view());
        ui.click(iced_test::selector::id(id.to_owned()))
            .unwrap_or_else(|error| panic!("could not click widget {id:?}: {error}"));
        ui.into_messages().collect::<Vec<_>>()
    };
    deliver(app, messages);
}

fn type_settings_url(app: &mut App, value: &str) {
    let messages = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
        ui.click(iced_test::selector::id("sync-server-url".to_owned()))
            .expect("sync server URL input should be present");
        let _ = ui.typewrite(value);
        ui.into_messages().collect::<Vec<_>>()
    };
    deliver(app, messages);
}

fn has_text(app: &App, label: &str) -> bool {
    iced_test::Simulator::with_size(Default::default(), SIZE, app.view())
        .find(label)
        .is_ok()
}

fn has_id_at(app: &App, id: &str, size: (f32, f32)) -> bool {
    iced_test::Simulator::with_size(Default::default(), size, app.view())
        .find(iced_test::selector::id(id.to_owned()))
        .is_ok()
}

fn has_id(app: &App, id: &str) -> bool {
    iced_test::Simulator::with_size(Default::default(), SIZE, app.view())
        .find(iced_test::selector::id(id.to_owned()))
        .is_ok()
}

fn assert_text(app: &App, label: &str) {
    assert!(
        has_text(app, label),
        "expected the rendered view to contain {label:?}"
    );
}

fn bounds_at(app: &App, id: &str, size: (f32, f32)) -> iced::Rectangle {
    let mut ui = iced_test::Simulator::with_size(Default::default(), size, app.view());
    ui.find(iced_test::selector::id(id.to_owned()))
        .unwrap_or_else(|error| panic!("expected widget {id:?}: {error}"))
        .bounds()
}

fn bounds_for(app: &App, id: &str) -> iced::Rectangle {
    bounds_at(app, id, SIZE)
}

#[test]
fn sync_status_and_manual_action_have_stable_default_window_geometry() {
    let db = TempDb::new("sync-ui");
    let app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    assert_text(&app, "Set up sync");
    assert_text(
        &app,
        "Sync is off. Set it up in Settings if you want to share timer history.",
    );
    let status = bounds_for(&app, "sync-status");
    let action = bounds_for(&app, "clock-guidance-action");
    assert!(status.x >= 0.0 && status.x + status.width <= SIZE.0);
    assert!(action.x >= 0.0 && action.x + action.width <= SIZE.0);
    assert!(
        action.y > bounds_for(&app, "title-bar").y,
        "setup action should stay next to the timer controls"
    );
}

#[test]
fn idle_shared_workspace_explains_readiness_near_start_and_settings() {
    let db = TempDb::new("sync-idle-guidance");
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "personal").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config.clone());
    app.sync_workspace = Some(SyncWorkspace::empty(config.workspace_id));
    app.sync_status_from_workspace();

    assert_text(&app, "Ready to start");
    assert_text(&app, "Timers are up to date. You can start here.");
    assert!(!has_text(&app, "No host currently controls the workspace."));
    assert!(app.can_start_timer());
    assert_text(&app, "Sync now");
    {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
        ui.click(iced_test::selector::id("clock-guidance-action".to_owned()))
            .unwrap();
        assert!(matches!(ui.into_messages().next(), Some(Message::SyncNow)));
    }

    let title = bounds_for(&app, "title-bar");
    let settings = bounds_for(&app, "settings-button");
    let card = bounds_for(&app, "active-panel");
    let guidance = bounds_for(&app, "clock-guidance");
    let primary = bounds_for(&app, "primary-action");
    assert!(
        settings.y < card.y,
        "Settings should live in the app header"
    );
    assert!(title.y <= settings.y && settings.y + settings.height <= title.y + title.height);
    assert!(guidance.y >= card.y && guidance.y + guidance.height <= primary.y);
    assert!(primary.y - (guidance.y + guidance.height) >= 6.0);
    assert!(
        guidance.x >= 0.0 && guidance.x + guidance.width <= SIZE.0,
        "sync guidance overflows the default window: {guidance:?}"
    );
}

fn app_with_sync_workspace(name: &str, workspace: SyncWorkspace) -> (TempDb, App) {
    let db = TempDb::new(name);
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "personal").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config);
    app.sync_workspace = Some(workspace);
    app.sync_status_from_workspace();
    (db, app)
}

#[test]
fn remote_use_and_paused_handoff_show_their_next_action_near_start() {
    let mut in_use = SyncWorkspace::empty("personal");
    in_use.owner_host_id = Some("another-host".into());
    let (_db, app) = app_with_sync_workspace("sync-remote-use-guidance", in_use);
    assert_text(&app, "In use elsewhere");
    assert_text(&app, "Continuing pauses the other computer.");
    assert_text(&app, "Continue on this computer");
    let message = iced_test::Simulator::with_size(Default::default(), SIZE, app.view())
        .find("Continuing pauses the other computer.")
        .unwrap()
        .bounds();
    assert!(
        message.height <= 2.5 * TEXT_META,
        "handoff guidance must stay within two lines at 480 pixels: {message:?}"
    );
    let primary = bounds_for(&app, "primary-action");
    assert!(primary.y - (message.y + message.height) >= 6.0);
    assert!(!app.can_start_timer());
    let guidance = bounds_for(&app, "clock-guidance");
    let primary = bounds_for(&app, "primary-action");
    assert!(guidance.y + guidance.height <= primary.y);
    {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
        ui.click(iced_test::selector::id("primary-action".to_owned()))
            .unwrap();
        assert!(
            ui.into_messages().next().is_none(),
            "blocked Start must stay inactive"
        );
    }

    let mut paused = SyncWorkspace::empty("personal");
    paused.active_session = Some(paused_test_handoff("shared-session", "shared-timer"));
    let (_db, app) = app_with_sync_workspace("sync-paused-guidance", paused);
    assert_text(&app, "Paused session");
    assert_text(&app, "Ready to continue.");
    assert!(!has_text(&app, "Idle"), "paused handoff must not look idle");
    let message = iced_test::Simulator::with_size(Default::default(), SIZE, app.view())
        .find("Ready to continue.")
        .unwrap()
        .bounds();
    assert!(
        message.height < 2.0 * TEXT_META,
        "paused-session guidance should stay on one line at the default width: {message:?}"
    );
    {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
        ui.click(iced_test::selector::id("clock-guidance-action".to_owned()))
            .unwrap();
        assert!(matches!(
            ui.into_messages().next(),
            Some(Message::ResumeSharedSession)
        ));
    }

    let (_db, mut loaded) = app_with_sync_workspace(
        "sync-loaded-paused-guidance",
        SyncWorkspace::empty("personal"),
    );
    let timer = timer_ids(&loaded)[0].clone();
    let (started_at, started_mono) = loaded.now_and_mono();
    engine_mut(&mut loaded)
        .start(&timer, started_at, started_mono)
        .unwrap();
    let (paused_at, paused_mono) = loaded.now_and_mono();
    let handoff = engine_mut(&mut loaded)
        .pause_for_handoff(paused_at, paused_mono)
        .unwrap();
    let mut workspace = SyncWorkspace::empty("personal");
    workspace.active_session = Some(handoff);
    loaded.sync_workspace = Some(workspace);
    loaded.sync_status_from_workspace();

    assert_text(&loaded, "Paused");
    assert_text(&loaded, "Session is ready.");
    assert_text(&loaded, "Sync now");
    assert!(!has_text(&loaded, "Continue on this computer"));
    assert!(loaded.can_start_timer());
    let ready_guidance = bounds_for(&loaded, "clock-guidance");
    let sync_now = bounds_for(&loaded, "clock-guidance-action");
    let primary = bounds_for(&loaded, "primary-action");
    assert!(ready_guidance.y + ready_guidance.height <= primary.y);
    assert!(primary.y - (ready_guidance.y + ready_guidance.height) >= 6.0);
    assert!(sync_now.x >= 0.0 && sync_now.x + sync_now.width <= SIZE.0);
    let ready_text = iced_test::Simulator::with_size(Default::default(), SIZE, loaded.view())
        .find("Session is ready.")
        .unwrap()
        .bounds();
    assert!(ready_text.height < 2.0 * TEXT_META);
    {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, loaded.view());
        ui.click(iced_test::selector::id("clock-guidance-action".to_owned()))
            .unwrap();
        assert!(matches!(ui.into_messages().next(), Some(Message::SyncNow)));
    }
    {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, loaded.view());
        ui.click("Resume").unwrap();
        assert!(matches!(
            ui.into_messages().next(),
            Some(Message::Start(id)) if id == timer
        ));
    }
    let _ = loaded.update(Message::ToggleMiniMode);
    assert!(!has_text(&loaded, "Continue on this computer"));
    assert!(!has_text(&loaded, "Open Full view to load it"));
    assert_text(&loaded, "Resume");
    {
        let mut ui =
            iced_test::Simulator::with_size(Default::default(), MINI_WINDOW_SIZE, loaded.view());
        ui.click(iced_test::selector::id("mini-primary-action".to_owned()))
            .unwrap();
        assert!(matches!(
            ui.into_messages().next(),
            Some(Message::Start(id)) if id == timer
        ));
    }
}

#[test]
fn owner_handoff_poll_failure_is_visible_with_a_recovery_action() {
    let config = SyncConfig::new("http://127.0.0.1:8090", "personal").unwrap();
    let mut workspace = SyncWorkspace::empty("personal");
    workspace.owner_host_id = Some(config.host_id.clone());
    let (_db, mut app) = app_with_sync_workspace("owner-handoff-poll-error", workspace);
    app.sync_config = Some(config);
    app.handoff_request_error = Some("Could not check yet. Check sync.".into());

    assert_text(&app, "Could not check yet. Check sync.");
    assert_text(&app, "Check sync");
}

#[test]
fn expired_handoff_request_has_short_guidance_and_a_distinct_timeout_diagnostic() {
    let mut workspace = SyncWorkspace::empty("personal");
    workspace.owner_host_id = Some("other-host".into());
    let (db, mut app) = app_with_sync_workspace("expired-handoff-request", workspace);

    app.expire_handoff_request();

    assert_text(&app, "No reply. Check the other computer and retry.");
    assert_text(&app, "Continue on this computer");
    let message = iced_test::Simulator::with_size(Default::default(), SIZE, app.view())
        .find("No reply. Check the other computer and retry.")
        .unwrap()
        .bounds();
    assert!(
        message.height <= 2.5 * TEXT_META,
        "timeout guidance must stay within two lines at 480 pixels: {message:?}"
    );
    let primary = bounds_for(&app, "primary-action");
    assert!(primary.y - (message.y + message.height) >= 6.0);
    let log = std::fs::read_to_string(append_path_suffix(&db.0, "sync.log")).unwrap();
    assert!(log.contains("class=timeout reason=handoff_request_expired"));
}

#[test]
fn sync_failure_has_a_visible_retry_in_timer_settings_and_mini() {
    let (_db, mut app) =
        app_with_sync_workspace("sync-error-guidance", SyncWorkspace::empty("personal"));
    app.sync_error = Some("sync server returned HTTP 400".into());
    app.sync_status_from_workspace();
    assert_text(&app, "Sync failed");
    assert_text(&app, "Local history is saved. Retry sync.");
    assert_text(&app, "Retry sync");
    let guidance = bounds_for(&app, "clock-guidance");
    let primary = bounds_for(&app, "primary-action");
    assert!(primary.y - (guidance.y + guidance.height) >= 6.0);
    {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
        ui.click(iced_test::selector::id("clock-guidance-action".to_owned()))
            .unwrap();
        assert!(matches!(ui.into_messages().next(), Some(Message::SyncNow)));
    }

    let _ = app.update(Message::OpenSettings);
    assert_text(&app, "Local history is saved. Retry sync.");
    assert_text(&app, "Retry sync");
    assert!(!has_text(&app, "Save & Enable sync"));
    assert!(!has_text(&app, "Test connection"));

    app.settings_open = false;
    let _ = app.update(Message::ToggleMiniMode);
    assert_text(&app, "Sync failed");
    assert_text(
        &app,
        "Sync failed. Open Full view to retry sync. Your local history is saved.",
    );
    assert_text(&app, "Full view");
    let guidance = bounds_at(&app, "mini-guidance", MINI_WINDOW_SIZE);
    assert!(guidance.x >= 0.0 && guidance.x + guidance.width <= MINI_WINDOW_SIZE.0);
}

#[test]
fn failed_shared_start_retry_says_that_it_will_start_the_timer() {
    let (_db, mut app) = app_with_sync_workspace(
        "sync-failed-start-guidance",
        SyncWorkspace::empty("personal"),
    );
    let timer = timer_ids(&app)[0].clone();
    app.pending_sync_start = Some(timer);
    app.sync_error = Some("sync server returned HTTP 409".into());
    app.sync_status_from_workspace();

    assert_text(&app, "Timer hasn’t started. Retry sync to start it.");
    assert_text(&app, "Retry sync");
    let guidance = bounds_for(&app, "clock-guidance");
    let primary = bounds_for(&app, "primary-action");
    assert!(primary.y - (guidance.y + guidance.height) >= 6.0);

    let _ = app.update(Message::ToggleMiniMode);
    assert_text(
        &app,
        "Timer hasn’t started. Open Full view to retry sync and start it.",
    );
}

#[test]
fn hubstaff_start_gate_has_visible_cause_in_full_and_mini() {
    let (_db, mut app) = hubstaff_app("hubstaff-start-guidance");
    assert_text(&app, "Checking Hubstaff before starting a timer.");
    assert!(!app.can_start_timer());

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert_text(
        &app,
        "Start tracking in Hubstaff before starting this timer.",
    );
    assert!(!app.can_start_timer());
    let guidance = bounds_for(&app, "clock-guidance");
    let primary = bounds_for(&app, "primary-action");
    assert!(guidance.y + guidance.height <= primary.y);

    let _ = app.update(Message::ToggleMiniMode);
    assert_text(&app, "Hubstaff · Stopped");
    assert_text(
        &app,
        "Start tracking in Hubstaff before starting this timer.",
    );
    assert!(has_id_at(&app, "mini-guidance", MINI_WINDOW_SIZE));
}

#[test]
fn local_only_title_has_no_sync_controls() {
    let db = TempDb::new("local-only-title");
    let app = App::at_path(db.0.clone());
    assert_text(&app, "LBX Timer");
    assert_text(&app, "Settings");
    let settings = bounds_for(&app, "settings-button");
    assert!(settings.x >= 0.0 && settings.x + settings.width <= SIZE.0);
    let title = bounds_for(&app, "title-bar");
    assert!(settings.y >= title.y && settings.y + settings.height <= title.y + title.height);
    assert!(
        !has_id(&app, "sync-status"),
        "local-only mode should not show sync status"
    );
}

#[test]
fn timer_controls_stay_on_one_line_at_the_default_width_with_sync_and_hubstaff() {
    let (_db, mut app) = hubstaff_app("settings-controls-480");
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_config = Some(config);
    app.sync_status = "Ready".into();
    let size = (480.0, 720.0);
    let mut ui = iced_test::Simulator::with_size(Default::default(), size, app.view());
    let settings = ui
        .find(iced_test::selector::id("settings-button".to_owned()))
        .unwrap()
        .bounds();
    let parallel = ui.find("Parallel timers").unwrap().bounds();
    let mini = ui.find("Mini mode").unwrap().bounds();
    for (name, bounds) in [
        ("Settings", settings),
        ("Parallel timers", parallel),
        ("Mini mode", mini),
    ] {
        assert!(
            bounds.x >= 0.0 && bounds.x + bounds.width <= size.0,
            "{name} overflows the default window: {bounds:?}"
        );
    }
    assert!(mini.height <= 24.0, "Mini mode wrapped: {mini:?}");
}

#[test]
fn settings_page_exposes_url_only_sync_setup_and_fit_geometry() {
    let db = TempDb::new("sync-settings-page");
    let mut app = App::at_path(db.0.clone());

    let settings_button = bounds_for(&app, "settings-button");
    assert!(settings_button.x >= 0.0 && settings_button.x + settings_button.width <= SIZE.0);
    click_text(&mut app, "Settings");

    assert_text(&app, "Settings");
    assert_text(&app, "PocketBase server URL");
    assert_text(&app, "Test connection");
    assert_text(&app, "Save & Enable sync");
    assert_text(
        &app,
        "Sync uploads your full timer history, including session times, timer names, notes, and events. Anyone who can reach this server can read or change your timer history.",
    );
    let size = (480.0, 720.0);
    for id in [
        "settings-title",
        "sync-server-url",
        "test-sync-connection",
        "save-enable-sync",
        "settings-back",
    ] {
        let bounds = bounds_at(&app, id, size);
        assert!(
            bounds.x >= 0.0 && bounds.x + bounds.width <= size.0,
            "{id} overflows width: {bounds:?}"
        );
        assert!(
            bounds.y >= 0.0 && bounds.y + bounds.height <= size.1,
            "{id} overflows height: {bounds:?}"
        );
    }

    click_text(&mut app, "Back");
    assert_text(&app, "LBX Timer");
    assert!(!has_id(&app, "settings-title"));
}

#[test]
fn settings_shows_build_version_in_setup_and_connected_states() {
    let db = TempDb::new("settings-build-version");
    let mut app = App::at_path(db.0.clone());
    let _ = app.update(Message::OpenSettings);
    let expected_version = format!("Version {}", env!("CARGO_PKG_VERSION"));

    assert_text(&app, &expected_version);
    let setup_bounds = bounds_for(&app, "settings-version");
    assert!(
        setup_bounds.x >= 0.0 && setup_bounds.x + setup_bounds.width <= SIZE.0,
        "setup version label overflows width: {setup_bounds:?}"
    );
    assert!(
        setup_bounds.y >= 0.0 && setup_bounds.y + setup_bounds.height <= SIZE.1,
        "setup version label overflows height: {setup_bounds:?}"
    );

    app.sync_config = Some(
        SyncConfig::new("https://sync.example.test", "workspace-a")
            .expect("valid test sync config"),
    );
    assert_text(&app, &expected_version);
    assert_text(&app, "Sync is enabled");
    let connected_bounds = bounds_for(&app, "settings-version");
    assert!(
        connected_bounds.x >= 0.0 && connected_bounds.x + connected_bounds.width <= SIZE.0,
        "connected version label overflows width: {connected_bounds:?}"
    );
    assert!(
        connected_bounds.y >= 0.0 && connected_bounds.y + connected_bounds.height <= SIZE.1,
        "connected version label overflows height: {connected_bounds:?}"
    );
}

#[test]
fn settings_save_keeps_an_active_local_session_here_and_discards_stale_tests() {
    let _lock = SETTINGS_CONFIG_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let db = TempDb::new("sync-settings-active-session");
    let config_path = db.0.with_extension("settings-sync.json");
    let _config_env = SyncConfigEnv::point_to(&config_path);
    let url = "https://sync.example.test";
    let mut app = App::at_path(db.0.clone());

    let _ = app.update(Message::OpenSettings);
    type_settings_url(&mut app, url);
    let no_save = {
        let messages = {
            let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
            ui.click("Save & Enable sync")
                .expect("save button should be rendered");
            ui.into_messages().collect::<Vec<_>>()
        };
        messages
    };
    assert!(
        no_save.is_empty(),
        "save stays disabled before a successful test"
    );
    assert!(!config_path.exists());
    let current_request = app.settings_test_request_id;
    let _ = app.update(Message::SettingsConnectionTested {
        request_id: current_request,
        server_url: url.into(),
        result: Ok(SyncWorkspace::empty("personal")),
    });
    assert!(app.settings_test_succeeded);
    assert_eq!(
        app.settings_status.as_deref(),
        Some("Connection successful. No account is required.")
    );

    let session_id = engine(&app).session().id.clone();
    let timer_id = engine(&app).timers()[0].id.clone();
    let _ = app.update(Message::Start(timer_id));
    assert!(engine(&app).running().is_some());

    click_text(&mut app, "Save & Enable sync");
    assert!(config_path.is_file(), "explicit opt-in should be saved");
    assert!(
        app.sync_config.is_none(),
        "active local session must stay local"
    );
    assert!(!engine(&app).sync_enabled());
    assert_eq!(engine(&app).sync_destination().unwrap(), None);
    assert_eq!(engine(&app).session().id, session_id);
    assert!(engine(&app).running().is_some());
    assert!(app
        .settings_status
        .as_deref()
        .is_some_and(|status| status.contains("keeps its current local session here")));

    let stale_request = app.settings_test_request_id;
    let _ = app.update(Message::SettingsServerChanged(
        "https://other.example.test".into(),
    ));
    let _ = app.update(Message::SettingsConnectionTested {
        request_id: stale_request,
        server_url: url.into(),
        result: Ok(SyncWorkspace::empty("personal")),
    });
    assert!(!app.settings_test_succeeded);
    assert_eq!(app.settings_tested_url, None);

    drop(app);
    let _ = std::fs::remove_file(config_path);
}

#[test]
fn settings_save_enables_a_pristine_engine_without_replacing_its_session() {
    let _lock = SETTINGS_CONFIG_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let db = TempDb::new("sync-settings-pristine-session");
    let config_path = db.0.with_extension("settings-sync.json");
    let _config_env = SyncConfigEnv::point_to(&config_path);
    let url = "https://sync.example.test";
    let mut app = App::at_path(db.0.clone());
    let session_id = engine(&app).session().id.clone();

    let _ = app.update(Message::OpenSettings);
    type_settings_url(&mut app, url);
    let request_id = app.settings_test_request_id;
    let _ = app.update(Message::SettingsConnectionTested {
        request_id,
        server_url: url.into(),
        result: Ok(SyncWorkspace::empty("personal")),
    });
    click_text(&mut app, "Save & Enable sync");

    assert!(app.sync_config.is_some());
    assert!(app.sync_client.is_some());
    assert!(engine(&app).sync_enabled());
    assert_eq!(engine(&app).session().id, session_id);
    let binding = engine(&app).sync_destination().unwrap().unwrap();
    assert_eq!(binding.server_url, url);
    assert_eq!(binding.workspace_id, "personal");
    assert!(config_path.is_file());
    assert!(app.sync_busy, "save starts an asynchronous workspace check");
    assert_text(&app, "Sync is enabled");
    assert!(
        !has_text(&app, "Save & Enable sync"),
        "enabled sync should not offer setup a second time"
    );
    assert_eq!(app.settings_status.as_deref(), Some("Settings saved."));

    drop(app);
    let _ = std::fs::remove_file(config_path);
}

#[test]
fn hubstaff_and_sync_controls_fit_a_480_pixel_window() {
    let (_db, mut app) = hubstaff_app("hubstaff-sync-480");
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config.clone());
    let mut workspace = SyncWorkspace::empty("workspace-a");
    workspace.active_session = Some(paused_test_handoff("shared-session", "shared-timer"));
    app.sync_workspace = Some(workspace);
    app.sync_status = "Paused session".into();
    let size = (480.0, 720.0);
    let mut ui = iced_test::Simulator::with_size(Default::default(), size, app.view());
    let title = ui.find("LBX Timer").unwrap().bounds();
    let status_text = ui.find("Paused session").unwrap().bounds();
    let action_text = ui.find("Continue on this computer").unwrap().bounds();
    let status = bounds_at(&app, "sync-status", size);
    let settings = bounds_at(&app, "settings-button", size);
    let action = bounds_at(&app, "clock-guidance-action", size);
    let hubstaff = bounds_at(&app, "hubstaff-status", size);
    for (name, bounds) in [
        ("title", title),
        ("sync status", status),
        ("Settings", settings),
        ("Hubstaff status", hubstaff),
    ] {
        assert!(
            bounds.x >= 0.0 && bounds.x + bounds.width <= size.0,
            "{name} overflows the 480 pixel window: {bounds:?}"
        );
        assert!(
            bounds.y >= PAD_PAGE && bounds.y + bounds.height <= PAD_PAGE + TITLE_BAR_HEIGHT,
            "{name} escaped the title row: {bounds:?}"
        );
    }
    assert!(title.x + title.width <= status.x);
    assert!(status.x + status.width <= settings.x);
    assert!(settings.x + settings.width <= hubstaff.x);
    assert!(action_text.x + action_text.width <= action.x + action.width);
    assert!(action.y >= bounds_for(&app, "active-panel").y);
    assert!(status_text.x <= action.x);
    let selected = ui.find("Selected").unwrap().bounds();
    let first_row = bounds_for(&app, &format!("timer-row-{}", timer_ids(&app)[0]));
    let selected_bottom_gap = first_row.y + first_row.height - (selected.y + selected.height);
    assert!(
        selected_bottom_gap >= 2.0,
        "selected caption should have bottom breathing room: {selected:?}, row={first_row:?}"
    );
    snapshot(&app, size, "lbx-timer-sync-hubstaff-480");
}

#[test]
fn synced_timer_start_waits_for_control_claim() {
    let db = TempDb::new("sync-start-claim");
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config);
    app.sync_workspace = Some(SyncWorkspace::empty("workspace-a"));
    let timer = engine(&app).timers()[0].id.clone();

    let _task = app.update(Message::Start(timer.clone()));

    assert!(engine(&app).running_timers().next().is_none());
    assert_eq!(app.pending_sync_start.as_deref(), Some(timer.as_str()));
    assert!(app.sync_busy, "the control claim should be in flight");
    assert_eq!(engine(&app).pending_sync_commands().unwrap().len(), 1);
}

#[test]
fn sync_startup_policy_requires_opt_in_for_alternate_databases_and_fails_closed() {
    assert_eq!(
        sync_startup_decision(true, false, true, false),
        Ok(false),
        "an alternate database must not inherit the global sync destination"
    );
    assert!(sync_startup_decision(true, false, true, true).is_err());
    assert!(sync_startup_decision(false, false, false, true).is_err());
    assert!(sync_startup_decision(true, true, false, false).is_err());
    assert_eq!(sync_startup_decision(false, false, true, false), Ok(true));
}

fn paused_test_handoff(session_id: &str, timer_id: &str) -> PortableHandoff {
    PortableHandoff {
        format_version: 1,
        revision: 4,
        generation: 2,
        session_id: session_id.into(),
        started_at: at(0),
        parallel: false,
        persisted: true,
        timers: vec![PortableHandoffTimer {
            id: timer_id.into(),
            position: 1,
            created_at: Some(at(0)),
            updated_at: Some(at(5_000)),
            completed_at: None,
            name: "Shared task".into(),
            notes: "shared note".into(),
            state: HandoffTimerState::Paused,
            elapsed_ms: 5_000,
            raw_elapsed_ms: 5_000,
            excluded_ms: 0,
            series_id: timer_id.into(),
            continues_task_id: None,
            prior_total_ms: 0,
            prior_sessions: 0,
        }],
        events: Vec::new(),
        verifications: Vec::new(),
    }
}

fn paused_local_sync_app(name: &str) -> (TempDb, App, String) {
    let db = TempDb::new(name);
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config);
    let timer_id = timer_ids(&app)[0].clone();
    let (started_at, started_mono) = app.now_and_mono();
    app.engine
        .as_mut()
        .unwrap()
        .start(&timer_id, started_at, started_mono)
        .unwrap();
    let mut handoff = app
        .engine
        .as_mut()
        .unwrap()
        .pause_for_handoff(
            started_at + chrono::Duration::seconds(1),
            started_mono + 1_000,
        )
        .unwrap();
    handoff.revision = 4;
    handoff.generation = 2;
    let mut workspace = SyncWorkspace::empty("workspace-a");
    workspace.revision = handoff.revision;
    workspace.generation = handoff.generation;
    workspace.active_session = Some(handoff.clone());
    app.engine
        .as_mut()
        .unwrap()
        .mark_handoff_released(
            &handoff.session_id,
            workspace.revision,
            workspace.generation,
        )
        .unwrap();
    app.sync_workspace = Some(workspace);
    app.sync_status = "Paused".into();
    (db, app, timer_id)
}

#[test]
fn continue_paused_session_loads_without_claiming_until_the_user_starts() {
    let db = TempDb::new("sync-load-paused");
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config.clone());
    let handoff = paused_test_handoff("shared-session", "shared-timer");
    let mut remote = SyncWorkspace::empty("workspace-a");
    remote.revision = 4;
    remote.generation = 2;
    remote.active_session = Some(handoff.clone());
    app.sync_workspace = Some(remote.clone());
    assert_eq!(
        app.sync_guidance().unwrap().1.unwrap().0,
        "Continue on this computer"
    );

    let _task = app.update(Message::ResumeSharedSession);
    assert!(engine(&app).pending_sync_commands().unwrap().is_empty());
    assert_eq!(engine(&app).session().id, handoff.session_id);
    assert_eq!(
        engine(&app).timer("shared-timer").unwrap().state,
        TimerState::Paused
    );
    assert!(engine(&app).matches_handoff(&handoff).unwrap());

    let _task = app.update(Message::Start("shared-timer".into()));
    let command = engine(&app).pending_sync_commands().unwrap().remove(0);
    assert!(matches!(command, SyncCommand::Claim { .. }));
    let operation_id = command.operation_id().to_owned();
    remote.apply(&command).unwrap();
    let _task = app.update(Message::SyncCommandFinished {
        action: Box::new(SyncCommandAction::ClaimForStart("shared-timer".into())),
        operation_id,
        result: Ok(remote),
    });

    assert_eq!(engine(&app).session().id, handoff.session_id);
    assert_eq!(
        engine(&app).timer("shared-timer").unwrap().name,
        "Shared task"
    );
    assert_eq!(
        engine(&app).timer("shared-timer").unwrap().state,
        TimerState::Running
    );
    assert!(engine(&app).running_timers().next().is_some());
}

#[test]
fn acknowledged_handoff_request_loads_paused_session_without_claiming_or_starting() {
    let db = TempDb::new("sync-request-acknowledged-load");
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config.clone());
    let handoff = paused_test_handoff("shared-session", "shared-timer");
    let mut in_use = SyncWorkspace::empty("workspace-a");
    in_use.generation = handoff.generation;
    in_use.owner_host_id = Some("other-host".into());
    in_use.active_session = Some(handoff.clone());
    app.sync_workspace = Some(in_use);

    let _task = app.update(Message::ResumeSharedSession);
    let request_id = app.handoff_request_id.clone().unwrap();
    let request_epoch = app.handoff_request_epoch;
    let _task = app.update(Message::HandoffRequestSent {
        epoch: request_epoch,
        request_id: request_id.clone(),
        owner_host_id: "other-host".into(),
        generation: handoff.generation,
        session_id: Some(handoff.session_id.clone()),
        result: Ok(SyncHandoffRequest {
            request_id,
            requester_host_id: config.host_id,
            owner_host_id: "other-host".into(),
            generation: handoff.generation,
            status: SyncHandoffRequestStatus::Acknowledged,
            expires_at: chrono::Utc::now() + chrono::Duration::seconds(30),
        }),
    });

    let mut released = SyncWorkspace::empty("workspace-a");
    released.revision = handoff.revision;
    released.generation = handoff.generation;
    released.active_session = Some(handoff.clone());
    let _task = app.update(Message::SyncFetched(Ok(released)));

    assert_eq!(engine(&app).session().id, handoff.session_id);
    assert_eq!(
        engine(&app).timer("shared-timer").unwrap().state,
        TimerState::Paused
    );
    assert!(engine(&app).running_timers().next().is_none());
    assert!(engine(&app).pending_sync_commands().unwrap().is_empty());
    assert!(app.pending_sync_start.is_none());
    assert!(app.handoff_request_id.is_none());
}

#[test]
fn acknowledged_request_with_a_different_remote_session_keeps_local_state_and_explains_conflict() {
    let db = TempDb::new("sync-request-stale-session");
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config.clone());
    let requested = paused_test_handoff("requested-session", "requested-timer");
    let mut in_use = SyncWorkspace::empty("workspace-a");
    in_use.generation = requested.generation;
    in_use.owner_host_id = Some("other-host".into());
    in_use.active_session = Some(requested.clone());
    app.sync_workspace = Some(in_use);
    let local_session_id = engine(&app).session().id.clone();

    let _task = app.update(Message::ResumeSharedSession);
    let request_id = app.handoff_request_id.clone().unwrap();
    let _task = app.update(Message::HandoffRequestSent {
        epoch: app.handoff_request_epoch,
        request_id: request_id.clone(),
        owner_host_id: "other-host".into(),
        generation: requested.generation,
        session_id: Some(requested.session_id.clone()),
        result: Ok(SyncHandoffRequest {
            request_id,
            requester_host_id: config.host_id,
            owner_host_id: "other-host".into(),
            generation: requested.generation,
            status: SyncHandoffRequestStatus::Acknowledged,
            expires_at: chrono::Utc::now() + chrono::Duration::seconds(30),
        }),
    });

    let mut changed = SyncWorkspace::empty("workspace-a");
    changed.revision = requested.revision;
    changed.generation = requested.generation;
    changed.active_session = Some(paused_test_handoff("newer-session", "newer-timer"));
    let _task = app.update(Message::SyncFetched(Ok(changed)));

    assert_eq!(engine(&app).session().id, local_session_id);
    assert!(engine(&app).pending_sync_commands().unwrap().is_empty());
    assert!(app.handoff_request_id.is_none());
    assert_text(&app, "Session changed. Review the latest copy.");
    assert_text(&app, "Continue on this computer");
}

#[test]
fn acknowledged_reverse_handoff_replaces_older_same_id_totals_and_details() {
    let db = TempDb::new("sync-request-newer-same-id");
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config.clone());
    let older = paused_test_handoff("shared-session", "shared-timer");
    let (now, mono) = app.now_and_mono();
    engine_mut(&mut app)
        .restore_handoff(&older, now, mono)
        .unwrap();
    engine_mut(&mut app)
        .mark_handoff_released(&older.session_id, older.revision, older.generation)
        .unwrap();
    let mut in_use = SyncWorkspace::empty("workspace-a");
    in_use.revision = older.revision;
    in_use.generation = older.generation;
    in_use.owner_host_id = Some("other-host".into());
    in_use.active_session = Some(older.clone());
    app.sync_workspace = Some(in_use);

    let _task = app.update(Message::ResumeSharedSession);
    let request_id = app.handoff_request_id.clone().unwrap();
    let _task = app.update(Message::HandoffRequestSent {
        epoch: app.handoff_request_epoch,
        request_id: request_id.clone(),
        owner_host_id: "other-host".into(),
        generation: older.generation,
        session_id: Some(older.session_id.clone()),
        result: Ok(SyncHandoffRequest {
            request_id,
            requester_host_id: config.host_id,
            owner_host_id: "other-host".into(),
            generation: older.generation,
            status: SyncHandoffRequestStatus::Acknowledged,
            expires_at: chrono::Utc::now() + chrono::Duration::seconds(30),
        }),
    });

    let mut newer = older.clone();
    newer.revision += 3;
    newer.timers[0].elapsed_ms = 9_000;
    newer.timers[0].raw_elapsed_ms = 9_000;
    newer.timers[0].updated_at = Some(at(9_000));
    newer.timers[0].name = "Latest remote name".into();
    newer.timers[0].notes = "latest remote notes".into();
    assert!(engine(&app).can_restore_handoff(&newer).unwrap());
    let mut released = SyncWorkspace::empty("workspace-a");
    released.revision = newer.revision;
    released.generation = newer.generation;
    released.active_session = Some(newer);
    let _task = app.update(Message::SyncFetched(Ok(released)));

    let timer = engine(&app).timer("shared-timer").unwrap();
    assert_eq!(timer.elapsed_ms, 9_000);
    assert_eq!(timer.name, "Latest remote name");
    assert_eq!(timer.notes, "latest remote notes");
    assert_eq!(timer.state, TimerState::Paused);
    assert!(engine(&app).running_timers().next().is_none());
    assert!(engine(&app).pending_sync_commands().unwrap().is_empty());
}

#[test]
fn newer_remote_snapshot_does_not_reconcile_while_local_outbox_is_pending() {
    let db = TempDb::new("sync-newer-snapshot-outbox-preserved");
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config.clone());
    let timer_id = engine(&app).timers()[0].id.clone();
    let (started_at, started_mono) = app.now_and_mono();
    engine_mut(&mut app)
        .start(&timer_id, started_at, started_mono)
        .unwrap();
    let (paused_at, paused_mono) = app.now_and_mono();
    let local = engine_mut(&mut app)
        .pause_for_handoff(paused_at, paused_mono)
        .unwrap();
    let history = engine(&app).export_history().unwrap();
    let command = SyncCommand::Pause {
        expected_revision: local.revision,
        host_id: config.host_id.clone(),
        generation: local.generation,
        operation_id: "pending-local-pause".into(),
        handoff: local.clone(),
        history,
    };
    engine_mut(&mut app).queue_sync_command(&command).unwrap();

    let mut newer = local.clone();
    newer.revision += 1;
    newer.timers[0].elapsed_ms += 2_000;
    newer.timers[0].raw_elapsed_ms += 2_000;
    newer.timers[0].updated_at = Some(paused_at + chrono::Duration::seconds(2));
    let mut workspace = SyncWorkspace::empty("workspace-a");
    workspace.revision = newer.revision;
    workspace.generation = newer.generation;
    workspace.active_session = Some(newer);
    app.sync_workspace = Some(SyncWorkspace::empty("workspace-a"));

    let _task = app.update(Message::SyncFetched(Ok(workspace)));

    assert_eq!(engine(&app).pending_sync_commands().unwrap(), vec![command]);
    assert!(engine(&app)
        .local_handoff()
        .unwrap()
        .is_some_and(|(handoff, released)| handoff == local && !released));
}

#[test]
fn divergent_remote_same_id_does_not_replace_an_unacknowledged_local_checkpoint() {
    let db = TempDb::new("sync-divergent-pending-checkpoint");
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config);
    let local = paused_test_handoff("shared-session", "shared-timer");
    let (now, mono) = app.now_and_mono();
    engine_mut(&mut app)
        .restore_handoff(&local, now, mono)
        .unwrap();

    let mut remote = local.clone();
    remote.revision += 1;
    remote.timers[0].elapsed_ms += 2_000;
    remote.timers[0].raw_elapsed_ms += 2_000;
    remote.timers[0].name = "Unconfirmed remote edit".into();
    let mut workspace = SyncWorkspace::empty("workspace-a");
    workspace.revision = remote.revision;
    workspace.generation = remote.generation;
    workspace.active_session = Some(remote);

    let _task = app.update(Message::SyncFetched(Ok(workspace)));

    assert_eq!(
        engine(&app).timer("shared-timer").unwrap().elapsed_ms,
        5_000
    );
    assert_eq!(
        engine(&app).timer("shared-timer").unwrap().name,
        "Shared task"
    );
    assert!(engine(&app)
        .local_handoff()
        .unwrap()
        .is_some_and(|(handoff, released)| handoff == local && !released));
    assert!(engine(&app).pending_sync_commands().unwrap().is_empty());
    assert!(app.sync_error.is_none());
    assert_text(
        &app,
        "Local changes are not confirmed on the shared copy. Both copies are saved; review before continuing.",
    );
    assert!(!app.can_start_timer());
}

#[test]
fn owner_pauses_only_for_a_request_from_the_current_generation() {
    fn owner_app(name: &str) -> (TempDb, App, String, SyncConfig) {
        let db = TempDb::new(name);
        let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
        let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
        app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
        app.sync_config = Some(config.clone());
        let timer_id = engine(&app).timers()[0].id.clone();
        assert!(app.run(|engine, now, mono| engine.start(&timer_id, now, mono)));
        let mut workspace = SyncWorkspace::empty("workspace-a");
        workspace.generation = 7;
        workspace.owner_host_id = Some(config.host_id.clone());
        app.sync_workspace = Some(workspace);
        (db, app, timer_id, config)
    }

    let (_db, mut owner, timer_id, config) = owner_app("owner-accepts-current-request");
    let _task = owner.update(Message::OwnerHandoffRequestFetched {
        owner_host_id: config.host_id.clone(),
        generation: 7,
        result: Ok(Some(SyncHandoffRequest {
            request_id: "request-current".into(),
            requester_host_id: "other-host".into(),
            owner_host_id: config.host_id,
            generation: 7,
            status: SyncHandoffRequestStatus::Pending,
            expires_at: chrono::Utc::now() + chrono::Duration::seconds(30),
        })),
    });
    assert_eq!(state_of(&owner, &timer_id), TimerState::Paused);
    assert!(matches!(
        engine(&owner).pending_sync_commands().unwrap().first(),
        Some(SyncCommand::Pause { .. })
    ));

    let (_db, mut stale, stale_timer_id, stale_config) = owner_app("owner-rejects-stale-request");
    let _task = stale.update(Message::OwnerHandoffRequestFetched {
        owner_host_id: stale_config.host_id.clone(),
        generation: 8,
        result: Ok(Some(SyncHandoffRequest {
            request_id: "request-stale".into(),
            requester_host_id: "other-host".into(),
            owner_host_id: stale_config.host_id,
            generation: 8,
            status: SyncHandoffRequestStatus::Pending,
            expires_at: chrono::Utc::now() + chrono::Duration::seconds(30),
        })),
    });
    assert_eq!(state_of(&stale, &stale_timer_id), TimerState::Running);
    assert!(engine(&stale).pending_sync_commands().unwrap().is_empty());
}

#[test]
fn resume_after_local_sync_pause_claims_the_handoff_before_starting() {
    let (_db, mut app, timer_id) = paused_local_sync_app("sync-local-resume");
    let messages = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
        ui.click("Resume").unwrap();
        ui.into_messages().collect::<Vec<_>>()
    };
    assert!(
        matches!(messages.as_slice(), [Message::Start(id)] if id == &timer_id),
        "Resume should remain actionable for the locally paused handoff"
    );

    let _task = app.update(messages.into_iter().next().unwrap());
    let command = engine(&app).pending_sync_commands().unwrap().remove(0);
    assert!(matches!(command, SyncCommand::Claim { .. }));
    let operation_id = command.operation_id().to_owned();
    let mut remote = app.sync_workspace.clone().unwrap();
    remote.apply(&command).unwrap();
    let _task = app.update(Message::SyncCommandFinished {
        action: Box::new(SyncCommandAction::ClaimForStart(timer_id.clone())),
        operation_id,
        result: Ok(remote),
    });
    assert_eq!(state_of(&app, &timer_id), TimerState::Running);
}

#[test]
fn ending_a_locally_paused_sync_session_claims_control_first() {
    let (_db, mut app, _timer_id) = paused_local_sync_app("sync-local-end");
    let session_id = engine(&app).session().id.clone();
    let messages = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
        ui.click("End session").unwrap();
        ui.into_messages().collect::<Vec<_>>()
    };
    assert!(matches!(messages.as_slice(), [Message::EndSession]));
    let _task = app.update(messages.into_iter().next().unwrap());
    let command = engine(&app).pending_sync_commands().unwrap().remove(0);
    assert!(matches!(command, SyncCommand::Claim { .. }));
    assert!(
        engine(&app)
            .session_history()
            .unwrap()
            .iter()
            .any(|summary| summary.id() == engine(&app).session().id
                && summary.session.ended_at.is_none()),
        "the local session must remain open until the claim succeeds"
    );
    let claim_operation = command.operation_id().to_owned();
    let mut remote = app.sync_workspace.clone().unwrap();
    remote.apply(&command).unwrap();
    let _task = app.update(Message::SyncCommandFinished {
        action: Box::new(SyncCommandAction::ClaimForEnd),
        operation_id: claim_operation,
        result: Ok(remote.clone()),
    });
    let end_command = engine(&app).pending_sync_commands().unwrap().remove(0);
    assert!(matches!(end_command, SyncCommand::EndSession { .. }));
    assert!(engine(&app)
        .session_history()
        .unwrap()
        .iter()
        .any(|summary| summary.id() == session_id && summary.session.ended_at.is_some()));
    remote.apply(&end_command).unwrap();
    let _task = app.update(Message::SyncCommandFinished {
        action: Box::new(SyncCommandAction::EndSession(session_id.clone())),
        operation_id: end_command.operation_id().to_owned(),
        result: Ok(remote.clone()),
    });
    assert!(remote.active_session.is_none());
    assert_eq!(
        engine(&app)
            .session_history()
            .unwrap()
            .iter()
            .find(|summary| summary.id() == session_id)
            .unwrap()
            .session
            .end_reason,
        Some(lbx_timer::SessionEnd::User)
    );
}

#[test]
fn closing_a_synced_window_pauses_every_timer_and_keeps_the_session_open() {
    let db = TempDb::new("sync-close-pauses");
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config.clone());
    let mut workspace = SyncWorkspace::empty("workspace-a");
    workspace.revision = 4;
    workspace.generation = 2;
    workspace.owner_host_id = Some(config.host_id);
    app.sync_workspace = Some(workspace.clone());

    let first = timer_ids(&app)[0].clone();
    let second = app.engine.as_mut().unwrap().add_timer().unwrap();
    app.engine.as_mut().unwrap().set_parallel(true).unwrap();
    let session_id = engine(&app).session().id.clone();
    let _task = app.update(Message::Start(first.clone()));
    let _task = app.update(Message::Start(second.clone()));
    assert_eq!(engine(&app).running_timers().count(), 2);

    let close_id = iced::window::Id::unique();
    let _task = app.update(Message::CloseRequested(close_id));
    assert!(engine(&app).running_timers().next().is_none());
    assert_eq!(state_of(&app, &first), TimerState::Paused);
    assert_eq!(state_of(&app, &second), TimerState::Paused);
    let command = engine(&app).pending_sync_commands().unwrap().remove(0);
    let handoff = match &command {
        SyncCommand::Pause { handoff, .. } => handoff.clone(),
        _ => panic!("window close should enqueue a paused handoff"),
    };
    let action = SyncCommandAction::Pause {
        handoff,
        close_window: Some(close_id),
    };
    workspace.apply(&command).unwrap();
    let _task = app.update(Message::SyncCommandFinished {
        action: Box::new(action),
        operation_id: command.operation_id().to_owned(),
        result: Ok(workspace.clone()),
    });
    assert_eq!(engine(&app).session().id, session_id);
    assert!(engine(&app)
        .session_history()
        .unwrap()
        .iter()
        .any(|summary| summary.id() == session_id && summary.session.ended_at.is_none()));
    assert!(workspace.active_session.is_some());
    assert_eq!(workspace.owner_host_id, None);
}

#[test]
fn closing_after_failed_claim_keeps_empty_placeholder_and_outbox_without_handoff() {
    let db = TempDb::new("sync-empty-close-after-claim-failure");
    let config = SyncConfig::new("http://127.0.0.1:8090", "personal").unwrap();
    let claim = SyncCommand::Claim {
        expected_revision: 0,
        host_id: config.host_id.clone(),
        operation_id: "failed-claim-outbox".into(),
    };
    {
        let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
        app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
        app.sync_config = Some(config);
        app.sync_workspace = Some(SyncWorkspace::empty("personal"));
        app.sync_error = Some("sync server returned HTTP 400".into());
        app.engine
            .as_mut()
            .unwrap()
            .queue_sync_command(&claim)
            .unwrap();

        let _task = app.update(Message::CloseRequested(iced::window::Id::unique()));
        assert!(engine(&app).local_handoff().unwrap().is_none());
        assert_eq!(
            engine(&app).pending_sync_commands().unwrap(),
            vec![claim.clone()]
        );
    }
    let db_state = AppData::open(&db.0).unwrap();
    assert!(db_state.local_handoff().unwrap().is_none());
    assert_eq!(db_state.pending_sync_commands().unwrap(), vec![claim]);
    drop(db_state);
}

#[test]
fn legacy_pristine_handoff_missing_from_newer_workspace_is_skipped_without_losing_history() {
    let db = TempDb::new("sync-legacy-pristine-handoff");
    let config = SyncConfig::new("http://127.0.0.1:8090", "personal").unwrap();
    let history = synthetic_shared_history();
    let history_before = history_counts(&history);
    assert_eq!(history_before, (12, 23, 255, 9, 100));
    let mut stored = AppData::open(&db.0).unwrap();
    stored.merge_history(&history).unwrap();
    drop(stored);
    let stale_session_id;
    {
        let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
        app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
        app.sync_config = Some(config.clone());
        assert_eq!(
            history_counts(&engine(&app).export_history().unwrap()),
            history_before
        );

        let (now, mono) = app.now_and_mono();
        let handoff = app
            .engine
            .as_mut()
            .unwrap()
            .pause_for_handoff(now, mono)
            .unwrap();
        stale_session_id = handoff.session_id.clone();
        assert!(!handoff.persisted);
        assert_eq!(handoff.timers.len(), 1);
        assert_eq!(handoff.timers[0].position, 1);
        assert_eq!(handoff.timers[0].id, handoff.timers[0].series_id);
        assert!(handoff.timers[0].created_at.is_none());
        assert!(handoff.timers[0].updated_at.is_none());
        assert_eq!(handoff.events.len(), 0);
        assert_eq!(handoff.verifications.len(), 0);
        assert_eq!(engine(&app).pending_sync_commands().unwrap().len(), 0);
    }

    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config.clone());
    let mut remote = SyncWorkspace::empty("personal");
    remote.revision = 1;
    remote.history = engine(&app).export_history().unwrap();

    let _task = app.update(Message::SyncFetched(Ok(remote.clone())));

    assert!(
        app.sync_error.is_none(),
        "an unmodified legacy placeholder should not block sync"
    );
    assert!(engine(&app).local_handoff().unwrap().is_none());
    assert_ne!(engine(&app).session().id, stale_session_id);
    assert_eq!(
        history_counts(&engine(&app).export_history().unwrap()),
        history_before,
        "pre-existing local history must remain intact"
    );
    assert_eq!(app.sync_status, "Ready to start");
    assert_text(&app, "Ready to start");
    let status = bounds_for(&app, "sync-status");
    assert!(status.x >= 0.0 && status.x + status.width <= SIZE.0);

    let log_path = append_path_suffix(&db.0, "sync.log");
    let first_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(first_log.contains("event=failure stage=runtime operation=checkpoint"));
    assert!(first_log.contains("reason=checkpoint_missing_from_newer_workspace"));
    assert!(first_log.contains("event=resolved stage=runtime operation=checkpoint"));
    assert!(!first_log.contains(&stale_session_id));
    assert!(!first_log.contains("personal"));

    let _task = app.update(Message::SyncFetched(Ok(remote)));
    let repeated_log = std::fs::read_to_string(log_path).unwrap();
    assert_eq!(
        repeated_log
            .matches("event=failure stage=runtime operation=checkpoint")
            .count(),
        1
    );
    assert_eq!(
        repeated_log
            .matches("event=resolved stage=runtime operation=checkpoint")
            .count(),
        1
    );
}

#[test]
fn edited_legacy_handoff_conflict_is_logged_once_and_recovers_when_remote_contains_it() {
    let db = TempDb::new("sync-edited-legacy-handoff");
    let config = SyncConfig::new("http://127.0.0.1:8090", "personal").unwrap();
    let checkpoint;
    {
        let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
        app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
        app.sync_config = Some(config.clone());
        let timer_id = timer_ids(&app)[0].clone();
        app.engine
            .as_mut()
            .unwrap()
            .update_name_notes(&timer_id, "draft title", "private draft notes")
            .unwrap();
        let (now, mono) = app.now_and_mono();
        checkpoint = app
            .engine
            .as_mut()
            .unwrap()
            .pause_for_handoff(now, mono)
            .unwrap();
        assert!(!checkpoint.is_pristine_placeholder());
    }

    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config.clone());
    let mut remote = SyncWorkspace::empty("personal");
    remote.revision = 1;

    let _task = app.update(Message::SyncFetched(Ok(remote.clone())));
    assert!(app
        .sync_error
        .as_deref()
        .is_some_and(|error| error.contains("newer workspace does not contain")));
    assert!(engine(&app)
        .local_handoff()
        .unwrap()
        .is_some_and(
            |(handoff, released)| handoff.session_id == checkpoint.session_id && !released
        ));
    assert_text(&app, "Sync failed");

    let log_path = append_path_suffix(&db.0, "sync.log");
    let first_log = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(
        first_log
            .matches("event=failure stage=runtime operation=checkpoint")
            .count(),
        1
    );
    assert!(first_log.contains("reason=checkpoint_missing_from_newer_workspace"));
    assert!(!first_log.contains("event=recovered stage=runtime operation=checkpoint"));
    assert!(!first_log.contains("event=resolved stage=runtime operation=checkpoint"));
    assert!(!first_log.contains(&checkpoint.session_id));
    assert!(!first_log.contains("draft title"));
    assert!(!first_log.contains("private draft notes"));

    let _task = app.update(Message::SyncFetched(Ok(remote.clone())));
    let repeated_log = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(
        repeated_log
            .matches("event=failure stage=runtime operation=checkpoint")
            .count(),
        1
    );
    assert!(!repeated_log.contains("event=recovered stage=runtime operation=checkpoint"));
    assert!(!repeated_log.contains("event=resolved stage=runtime operation=checkpoint"));

    remote.revision = 2;
    remote.active_session = Some(checkpoint);
    let _task = app.update(Message::SyncFetched(Ok(remote)));
    assert!(app.sync_error.is_none());
    assert!(engine(&app)
        .local_handoff()
        .unwrap()
        .is_some_and(|(_, released)| released));
    assert_text(&app, "Paused session");
    let resolved_log = std::fs::read_to_string(log_path).unwrap();
    assert_eq!(
        resolved_log
            .matches("event=failure stage=runtime operation=checkpoint")
            .count(),
        1
    );
    assert_eq!(
        resolved_log
            .matches("event=recovered stage=runtime operation=checkpoint")
            .count(),
        1
    );
    assert!(!resolved_log.contains("event=resolved stage=runtime operation=checkpoint"));
}

#[test]
fn legacy_pristine_handoff_with_pending_outbox_is_preserved_and_replayed() {
    let db = TempDb::new("sync-legacy-pristine-handoff-outbox");
    let config = SyncConfig::new("http://127.0.0.1:8090", "personal").unwrap();
    let command = SyncCommand::Claim {
        expected_revision: 0,
        host_id: config.host_id.clone(),
        operation_id: "legacy-placeholder-claim".into(),
    };
    {
        let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
        app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
        app.sync_config = Some(config.clone());
        engine_mut(&mut app).queue_sync_command(&command).unwrap();
        let (now, mono) = app.now_and_mono();
        engine_mut(&mut app).pause_for_handoff(now, mono).unwrap();
    }

    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config);
    let mut remote = SyncWorkspace::empty("personal");
    remote.revision = 1;
    let _task = app.update(Message::SyncFetched(Ok(remote)));

    assert!(app.sync_error.is_none());
    assert!(app.sync_busy, "the saved outbox operation should replay");
    assert!(engine(&app).local_handoff().unwrap().is_some());
    assert_eq!(engine(&app).pending_sync_commands().unwrap(), vec![command]);
    assert!(!append_path_suffix(&db.0, "sync.log").exists());
}

#[test]
fn parallel_and_linked_legacy_handoffs_are_kept_when_missing_from_newer_workspace() {
    for case in ["parallel", "linked"] {
        let db = TempDb::new(&format!("sync-legacy-{case}-handoff"));
        let config = SyncConfig::new("http://127.0.0.1:8090", "personal").unwrap();
        {
            let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
            app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
            app.sync_config = Some(config.clone());
            if case == "parallel" {
                engine_mut(&mut app).set_parallel(true).unwrap();
            } else {
                let timer_id = timer_ids(&app)[0].clone();
                let (started_at, started_mono) = app.now_and_mono();
                engine_mut(&mut app)
                    .start(&timer_id, started_at, started_mono)
                    .unwrap();
                let source_session = engine_mut(&mut app)
                    .end_session(
                        started_at + chrono::Duration::seconds(5),
                        started_mono + 5_000,
                    )
                    .unwrap()
                    .expect("recorded session should be in history");
                let (now, mono) = app.now_and_mono();
                let loaded = engine_mut(&mut app)
                    .load_session(&source_session, LoadMode::AddToCurrent, now, mono)
                    .unwrap();
                assert_eq!(loaded.len(), 1);
                assert!(engine(&app)
                    .timer(&loaded[0])
                    .unwrap()
                    .continues_task_id
                    .is_some());
            }
            let (now, mono) = app.now_and_mono();
            let handoff = engine_mut(&mut app).pause_for_handoff(now, mono).unwrap();
            assert!(!handoff.is_pristine_placeholder());
        }

        let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
        app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
        app.sync_config = Some(config);
        let mut remote = SyncWorkspace::empty("personal");
        remote.revision = 1;
        remote.history = engine(&app).export_history().unwrap();
        let _task = app.update(Message::SyncFetched(Ok(remote)));

        assert!(app
            .sync_error
            .as_deref()
            .is_some_and(|error| error.contains("newer workspace does not contain")));
        assert!(engine(&app).local_handoff().unwrap().is_some());
        assert_text(&app, "Sync failed");
        let log = std::fs::read_to_string(append_path_suffix(&db.0, "sync.log")).unwrap();
        assert!(log.contains("event=failure stage=runtime operation=checkpoint"));
        assert!(!log.contains("event=resolved stage=runtime operation=checkpoint"));
    }
}

#[test]
fn sync_now_does_not_replace_a_live_local_timer_with_a_stale_handoff() {
    let db = TempDb::new("sync-live-not-overwritten");
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_config = Some(config.clone());
    let timer_id = engine(&app).timers()[0].id.clone();
    assert!(app.run(|engine, now, mono| engine.start(&timer_id, now, mono)));
    let session_id = engine(&app).session().id.clone();
    let elapsed = engine(&app).timer(&timer_id).unwrap().elapsed_ms;
    let mut remote = SyncWorkspace::empty("workspace-a");
    remote.owner_host_id = Some(config.host_id.clone());
    remote.active_session = Some(paused_test_handoff("stale-session", "stale-timer"));

    let _task = app.update(Message::SyncFetched(Ok(remote)));

    assert_eq!(engine(&app).session().id, session_id);
    assert_eq!(
        engine(&app).timer(&timer_id).unwrap().state,
        TimerState::Running
    );
    assert_eq!(engine(&app).timer(&timer_id).unwrap().elapsed_ms, elapsed);
    assert!(app.sync_error.is_none());
}

#[test]
fn rejected_stale_outbox_operation_is_removed_and_workspace_is_refetched() {
    let db = TempDb::new("sync-stale-outbox");
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "workspace-a").unwrap();
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_config = Some(config.clone());
    app.sync_workspace = Some(SyncWorkspace::empty("workspace-a"));
    let command = SyncCommand::Claim {
        expected_revision: 0,
        host_id: config.host_id,
        operation_id: "stale-claim-op".into(),
    };
    app.engine
        .as_mut()
        .unwrap()
        .queue_sync_command(&command)
        .unwrap();

    let _task = app.update(Message::SyncCommandFinished {
        action: Box::new(SyncCommandAction::Replay(command)),
        operation_id: "stale-claim-op".into(),
        result: Err(SyncClientError::Conflict),
    });

    assert!(engine(&app).pending_sync_commands().unwrap().is_empty());
    assert!(app.sync_busy, "fetching the current workspace should start");
    assert!(app.sync_error.is_some());
    let log = std::fs::read_to_string(append_path_suffix(&db.0, "sync.log")).unwrap();
    assert!(log.contains("event=failure stage=runtime operation=claim"));
    assert!(log.contains("event=resolved stage=runtime operation=claim"));
}

#[test]
fn sync_command_failure_and_retry_write_redacted_recovery_diagnostics() {
    let db = TempDb::new("sync-diagnostics-recovery");
    let mut app = App::at_path_with_sync(db.0.clone(), ObserverConfig::Standalone, true);
    let config = SyncConfig::new("http://127.0.0.1:8090", "personal").unwrap();
    app.sync_config = Some(config.clone());
    app.sync_client = Some(PocketBaseClient::new(config.clone()).unwrap());
    app.sync_workspace = Some(SyncWorkspace::empty("personal"));
    let command = SyncCommand::Claim {
        expected_revision: 0,
        host_id: config.host_id.clone(),
        operation_id: "private-operation-id".into(),
    };

    let _ = app.update(Message::SyncCommandFinished {
        action: Box::new(SyncCommandAction::Replay(command.clone())),
        operation_id: command.operation_id().into(),
        result: Err(SyncClientError::HttpStatusReason {
            status: 400,
            reason: SyncDiagnosticReason::HistoryEventDetailsTooLong,
        }),
    });
    assert!(app.sync_error.is_some());

    let log_path = append_path_suffix(&db.0, "sync.log");
    let failure_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(failure_log.contains("event=failure stage=runtime operation=claim status=400"));
    assert!(failure_log.contains("reason=history_event_details_too_long"));
    assert!(!failure_log.contains(&config.host_id));
    assert!(!failure_log.contains("private-operation-id"));

    let mut workspace = SyncWorkspace::empty("personal");
    workspace.revision = 1;
    workspace.generation = 1;
    workspace.owner_host_id = Some(config.host_id);
    let fetched_workspace = workspace.clone();
    let _ = app.update(Message::SyncCommandFinished {
        action: Box::new(SyncCommandAction::Replay(command.clone())),
        operation_id: command.operation_id().into(),
        result: Ok(workspace),
    });
    assert!(app.sync_error.is_none());
    assert!(
        app.sync_busy,
        "successful replay should refresh workspace state"
    );
    let _ = app.update(Message::SyncFetched(Ok(fetched_workspace)));
    assert!(app.sync_error.is_none());
    assert_eq!(app.sync_status, "In use here");

    let log = std::fs::read_to_string(log_path).unwrap();
    assert!(log.contains("event=recovered stage=runtime operation=claim"));
    assert_eq!(log.matches("event=failure").count(), 1);
}

#[test]
fn settings_connection_test_failure_is_persistent_and_recovers() {
    let db = TempDb::new("sync-settings-diagnostics");
    let mut app = App::at_path(db.0.clone());
    app.settings_open = true;
    app.settings_server_url = "http://127.0.0.1:8090".into();
    app.settings_test_request_id = 7;
    let failed_test = Message::SettingsConnectionTested {
        request_id: 7,
        server_url: app.settings_server_url.clone(),
        result: Err(SyncClientError::HttpStatusReason {
            status: 400,
            reason: SyncDiagnosticReason::HistoryEventDetailsTooLong,
        }),
    };
    let _ = app.update(failed_test.clone());
    let _ = app.update(failed_test);

    let log_path = append_path_suffix(&db.0, "sync.log");
    let failed_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(failed_log.contains("event=failure stage=settings operation=fetch status=400"));
    assert_eq!(failed_log.matches("event=failure").count(), 1);

    let _ = app.update(Message::SettingsConnectionTested {
        request_id: 7,
        server_url: app.settings_server_url.clone(),
        result: Ok(SyncWorkspace::empty("personal")),
    });
    let log = std::fs::read_to_string(log_path).unwrap();
    assert!(log.contains("event=recovered stage=settings operation=fetch"));
}

fn snapshot(app: &App, size: (f32, f32), name: &str) {
    let mut ui = iced_test::Simulator::with_size(Default::default(), size, app.view());
    assert!(ui
        .snapshot(&Theme::Dark)
        .unwrap()
        .matches_image(format!("target/ui-snapshots/{name}.png"))
        .unwrap());
}

fn type_name(app: &mut App, value: &str) {
    let messages = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), TALL, app.view());
        ui.click(iced_test::selector::id("task-name"))
            .expect("task name input should be present");
        let _ = ui.typewrite(value);
        ui.into_messages().collect::<Vec<_>>()
    };
    deliver(app, messages);
}

fn paste_notes(app: &mut App, value: &str) {
    let _ = app.update(Message::NotesEdited(text_editor::Action::SelectAll));
    let _ = app.update(Message::NotesEdited(text_editor::Action::Edit(
        text_editor::Edit::Paste(std::sync::Arc::new(value.to_owned())),
    )));
}

/// Stored events of the timer shown in Details.
fn selected_events(app: &App) -> Vec<Event> {
    app.selected_id
        .as_deref()
        .map(|id| engine(app).events(id).unwrap())
        .unwrap_or_default()
}

fn engine(app: &App) -> &TimerEngine {
    app.engine.as_ref().expect("engine is open")
}

fn engine_mut(app: &mut App) -> &mut TimerEngine {
    app.engine.as_mut().expect("engine is open")
}

fn timer_ids(app: &App) -> Vec<String> {
    engine(app).timers().iter().map(|t| t.id.clone()).collect()
}

fn state_of(app: &App, id: &str) -> TimerState {
    engine(app).timer(id).expect("timer exists").state
}

fn hubstaff_app(name: &str) -> (TempDb, App) {
    let db = TempDb::new(name);
    let app = App::at_path_with_observer(
        db.0.clone(),
        ObserverConfig::Hubstaff(std::path::PathBuf::from("/fake/HubstaffCLI.bin.x86_64")),
    );
    (db, app)
}

fn report_hubstaff(
    app: &mut App,
    start_intent: Option<u64>,
    result: Result<HubstaffSnapshot, ProviderError>,
) {
    app.hubstaff_poll_id = app.hubstaff_poll_id.wrapping_add(1);
    let request_id = app.hubstaff_poll_id;
    app.hubstaff_poll_pending = true;
    let _ = app.update(Message::HubstaffPolled {
        request_id,
        start_intent,
        result,
    });
}

fn start_hubstaff_timer(app: &mut App, id: &str) -> u64 {
    let _ = app.update(Message::Start(id.to_owned()));
    assert!(
        state_of(app, id) != TimerState::Running,
        "the direct Start message must wait for fresh Hubstaff state"
    );
    let intent = app
        .pending_start
        .as_ref()
        .map(|(_, intent)| *intent)
        .expect("start intent waits for a fresh query");
    let request_id = app.hubstaff_poll_id;
    assert!(app.hubstaff_poll_pending);
    assert!(matches!(
        app.hubstaff_status,
        Some(HubstaffStatus::Checking)
    ));
    let elapsed_before_confirmation = engine(app).timer(id).unwrap().elapsed_ms;
    let _ = app.update(Message::HubstaffPolled {
        request_id,
        start_intent: Some(intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".to_owned()),
        }),
    });
    assert_eq!(state_of(app, id), TimerState::Running);
    assert_eq!(
        engine(app).timer(id).unwrap().elapsed_ms,
        elapsed_before_confirmation,
        "time spent waiting for Hubstaff confirmation is not backdated"
    );
    intent
}

#[test]
fn hubstaff_routine_checks_wait_two_seconds_and_never_overlap() {
    let (_db, mut app) = hubstaff_app("hubstaff-poll-cadence");
    assert!(!app.hubstaff_ready);
    let _ = app.poll_hubstaff_if_due();
    let first_poll = app.hubstaff_poll_id;
    assert!(app.hubstaff_poll_pending);
    let _ = app.poll_hubstaff_if_due();
    assert_eq!(app.hubstaff_poll_id, first_poll);
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: None,
        }),
    );
    assert!(app.hubstaff_ready);
    app.hubstaff_last_poll_started = Some(Instant::now() - Duration::from_secs(1));
    let previous = app.hubstaff_poll_id;
    let _ = app.poll_hubstaff_if_due();
    assert!(!app.hubstaff_poll_pending);
    assert_eq!(app.hubstaff_poll_id, previous);
    app.hubstaff_last_poll_started = Some(Instant::now() - HUBSTAFF_POLL_INTERVAL);
    let _ = app.poll_hubstaff_if_due();
    assert!(app.hubstaff_poll_pending);
    assert_eq!(app.hubstaff_poll_id, previous + 1);
}

#[test]
fn hubstaff_failures_delay_background_retries_but_explicit_starts_are_immediate() {
    let (_db, mut app) = hubstaff_app("hubstaff-poll-backoff");
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: None,
        }),
    );
    assert!(app.hubstaff_ready);
    for failures in 1..=6 {
        let before = Instant::now();
        report_hubstaff(&mut app, None, Err(ProviderError("CLI unavailable".into())));
        assert!(!app.hubstaff_ready);
        assert_eq!(app.hubstaff_poll_failures, failures);
        assert!(app.hubstaff_retry_after.unwrap() >= before + provider::retry_delay(failures));
        app.hubstaff_last_poll_started = Some(Instant::now() - Duration::from_secs(60));
        let previous = app.hubstaff_poll_id;
        let _ = app.poll_hubstaff_if_due();
        assert!(!app.hubstaff_poll_pending);
        assert_eq!(app.hubstaff_poll_id, previous);
    }
    // An expired delay authorizes a single recovery batch.
    app.hubstaff_retry_after = Some(Instant::now() - Duration::from_secs(1));
    let _ = app.poll_hubstaff_if_due();
    assert!(app.hubstaff_poll_pending);
    report_hubstaff(&mut app, None, Err(ProviderError("CLI unavailable".into())));
    assert!(app.hubstaff_retry_after.unwrap() > Instant::now());
    let id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &id);
    assert!(app.hubstaff_ready);
    assert_eq!(app.hubstaff_poll_failures, 0);
    assert!(app.hubstaff_retry_after.is_none());
}

#[test]
fn hubstaff_freshness_allows_the_routine_interval_and_query_timeout() {
    let (_db, mut app) = hubstaff_app("hubstaff-poll-freshness");
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: None,
        }),
    );
    app.hubstaff_last_success = Some(Instant::now() - Duration::from_secs(5));
    assert!(!app.expire_hubstaff_state());
    assert!(app.hubstaff_ready);
    app.hubstaff_last_success = Some(Instant::now() - HUBSTAFF_FRESHNESS - Duration::from_secs(1));
    assert!(app.expire_hubstaff_state());
    assert!(!app.hubstaff_ready);
    assert_eq!(state_of(&app, &timer_ids(&app)[0]), TimerState::Running);
}

fn hubstaff_app_with_auto_resume_target(name: &str) -> (TempDb, App, String, String) {
    let (db, mut app) = hubstaff_app(name);
    let timer_id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &timer_id);
    let other_id = app.engine.as_mut().unwrap().add_timer().unwrap();
    let _ = app.update(Message::FocusTimer(other_id.clone()));
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &timer_id), TimerState::Paused);
    assert!(app.hubstaff_resume_target.is_some());
    (db, app, timer_id, other_id)
}

fn hubstaff_app_with_failed_pause(name: &str) -> (TempDb, App, String, rusqlite::Connection) {
    let (db, mut app) = hubstaff_app(name);
    let timer_id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &timer_id);
    let conn = rusqlite::Connection::open(&db.0).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_hubstaff_pause BEFORE INSERT ON events
         WHEN NEW.kind = 'pause'
         BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;",
    )
    .unwrap();
    (db, app, timer_id, conn)
}

/// Pin wall-clock timestamps so review snapshots are reproducible.
fn stabilize_visual_timestamps(app: &mut App) {
    let fixed = at(1_700_000_000_000);
    for summary in &mut app.history {
        summary.session.started_at = fixed;
        summary.session.ended_at = summary.session.ended_at.map(|_| fixed);
        for task in &mut summary.tasks {
            task.created_at = fixed;
            task.updated_at = fixed;
            task.completed_at = task.completed_at.map(|_| fixed);
        }
    }
    for segments in app.breakdowns.values_mut() {
        for segment in segments {
            segment.started_at = fixed;
        }
    }
    for entry in &mut app.selected_log {
        entry.occurred_at = fixed;
    }
}

#[test]
fn hubstaff_start_waits_for_fresh_confirmation_and_status_fits_the_default_window() {
    let (_db, mut app) = hubstaff_app("hubstaff-start");
    let id = timer_ids(&app)[0].clone();

    let start_button_messages = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
        ui.click("Start")
            .expect("disabled Start remains discoverable");
        ui.into_messages().collect::<Vec<_>>()
    };
    assert!(
        start_button_messages.is_empty(),
        "Start is disabled while Hubstaff readiness is checking"
    );
    let row_toggle_messages = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
        ui.click(iced_test::selector::id(format!("timer-toggle-{id}")))
            .expect("timer row toggle remains discoverable");
        ui.into_messages().collect::<Vec<_>>()
    };
    assert!(
        row_toggle_messages.is_empty(),
        "timer row Start is disabled while Hubstaff readiness is checking"
    );
    let checking_status = bounds_for(&app, "hubstaff-status");
    assert_text(&app, "Hubstaff · Checking");
    assert!(checking_status.x >= 0.0);
    assert!(checking_status.y >= 0.0);
    assert!(checking_status.x + checking_status.width <= SIZE.0);
    assert!(checking_status.y + checking_status.height <= SIZE.1);
    let checking_primary = bounds_for(&app, "primary-action");

    // A forged Start message also waits for a fresh read-only query.
    let _ = app.update(Message::Start(id.clone()));
    assert!(app.hubstaff_startup_follow.is_none());
    assert!(engine(&app).running().is_none());
    assert!(matches!(
        app.hubstaff_status,
        Some(HubstaffStatus::Checking)
    ));
    let intent = app
        .pending_start
        .as_ref()
        .map(|(_, intent)| *intent)
        .unwrap();
    let request_id = app.hubstaff_poll_id;
    let _ = app.update(Message::HubstaffPolled {
        request_id,
        start_intent: Some(intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("A very long project name that must not escape the title area".into()),
        }),
    });
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert_eq!(engine(&app).timer(&id).unwrap().elapsed_ms, 0);
    assert_eq!(checking_primary, bounds_for(&app, "primary-action"));

    for status in [
        HubstaffStatus::Tracking {
            project: Some("A very long project name that must not escape the title area".into()),
        },
        HubstaffStatus::Stopped {
            project: Some("A very long project name that must not escape the title area".into()),
        },
        HubstaffStatus::Unavailable {
            reason: "CLI timed out".into(),
        },
        HubstaffStatus::Checking,
    ] {
        app.hubstaff_status = Some(status);
        app.hubstaff_last_success = Some(Instant::now());
        let badge = bounds_for(&app, "hubstaff-status");
        assert!(badge.x >= 0.0 && badge.x + badge.width <= SIZE.0);
        assert!(badge.y >= PAD_PAGE && badge.y + badge.height <= PAD_PAGE + TITLE_BAR_HEIGHT);
        assert_eq!(checking_primary, bounds_for(&app, "primary-action"));
    }
}

#[test]
fn hubstaff_long_project_snapshots_keep_title_and_four_timer_rows_visible() {
    let (_db, mut app) = hubstaff_app("hubstaff-visual-review");
    let mut ids = timer_ids(&app);
    for _ in 0..3 {
        ids.push(app.engine.as_mut().unwrap().add_timer().unwrap());
    }

    // This is a fixture copied from a Hubstaff status example; no Hubstaff CLI
    // is contacted while the snapshot is rendered.
    let project = "Code Behaviors  [cmu304plh04xm07y9197mgvjs]".to_owned();
    app.hubstaff_status = Some(HubstaffStatus::Tracking {
        project: Some(project.clone()),
    });
    app.hubstaff_last_success = Some(Instant::now());

    let title = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
        ui.find("LBX Timer").unwrap().bounds()
    };
    let badge = bounds_for(&app, "hubstaff-status");
    let active_panel = bounds_for(&app, "active-panel");
    assert!(
        title.x + title.width + SPACE_S <= badge.x,
        "title and Hubstaff badge overlap: title={title:?}, badge={badge:?}"
    );
    assert!(badge.x + badge.width <= SIZE.0);
    for id in &ids {
        let row = bounds_for(&app, &format!("timer-row-{id}"));
        assert!(row.x >= 0.0 && row.x + row.width <= SIZE.0);
        assert!(row.y >= 0.0 && row.y + row.height <= SIZE.1);
    }
    snapshot(&app, SIZE, "lbx-timer-hubstaff-tracking-four-timers");

    app.hubstaff_status = Some(HubstaffStatus::Stopped {
        project: Some(project),
    });
    app.hubstaff_last_success = Some(Instant::now());
    let stopped_badge = bounds_for(&app, "hubstaff-status");
    assert!(stopped_badge.x + stopped_badge.width <= SIZE.0);
    assert_eq!(bounds_for(&app, "active-panel"), active_panel);
    snapshot(&app, SIZE, "lbx-timer-hubstaff-stopped-four-timers");
}

#[test]
fn hubstaff_stop_pauses_once_and_tracking_return_resumes_that_timer_once() {
    let (_db, mut app) = hubstaff_app("hubstaff-stop");
    let id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &id);
    let other = app.engine.as_mut().unwrap().add_timer().unwrap();
    let _ = app.update(Message::FocusTimer(other.clone()));
    assert_eq!(app.focused_id.as_deref(), Some(other.as_str()));

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &id), TimerState::Paused);
    let events = engine(&app).events(&id).unwrap();
    assert_eq!(events.len(), 2);
    assert!(events[1]
        .details
        .as_deref()
        .unwrap()
        .contains("polling and CLI response time can delay detection"));
    assert!(engine(&app)
        .event_log(&id)
        .unwrap()
        .last()
        .unwrap()
        .text
        .contains("Hubstaff reported"));

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(engine(&app).events(&id).unwrap().len(), 2);

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert_eq!(state_of(&app, &other), TimerState::Unstarted);
    assert_eq!(app.focused_id.as_deref(), Some(id.as_str()));
    assert_eq!(
        engine(&app)
            .events(&id)
            .unwrap()
            .iter()
            .map(|event| event.kind)
            .collect::<Vec<_>>(),
        [EventKind::Start, EventKind::Pause, EventKind::Resume]
    );

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(
        engine(&app)
            .events(&id)
            .unwrap()
            .iter()
            .map(|event| event.kind)
            .collect::<Vec<_>>(),
        [EventKind::Start, EventKind::Pause, EventKind::Resume]
    );
}

#[test]
fn hubstaff_startup_tracking_starts_the_current_timer_once_from_zero() {
    let (_db, mut app) = hubstaff_app("hubstaff-idle-launch");
    let id = timer_ids(&app)[0].clone();
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_text(&app, "Hubstaff · Tracking");
    assert_eq!(
        engine(&app).running().map(|timer| timer.id.as_str()),
        Some(id.as_str())
    );
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert_eq!(engine(&app).timer(&id).unwrap().elapsed_ms, 0);
    assert_eq!(engine(&app).events(&id).unwrap()[0].kind, EventKind::Start);

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(engine(&app).events(&id).unwrap().len(), 1);

    let second = app.engine.as_mut().unwrap().add_timer().unwrap();
    click_id(&mut app, &format!("timer-row-{second}"));
    assert_eq!(app.focused_id.as_deref(), Some(second.as_str()));
    assert_eq!(
        engine(&app).running().map(|timer| timer.id.as_str()),
        Some(id.as_str())
    );
    assert_eq!(state_of(&app, &second), TimerState::Unstarted);
}

#[test]
fn hubstaff_startup_stopped_waits_then_starts_once_when_tracking_returns() {
    let (_db, mut app) = hubstaff_app("hubstaff-idle-launch-stopped");
    let id = timer_ids(&app)[0].clone();
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert!(engine(&app).running().is_none());
    assert_eq!(state_of(&app, &id), TimerState::Unstarted);

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert_eq!(engine(&app).timer(&id).unwrap().elapsed_ms, 0);
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(engine(&app).events(&id).unwrap().len(), 1);
}

#[test]
fn selecting_timer_two_while_startup_is_stopped_starts_it_when_hubstaff_tracks() {
    let (_db, mut app) = hubstaff_app("hubstaff-startup-select-second");
    let ids = timer_ids(&app);
    let first = ids[0].clone();
    let second = app.engine.as_mut().unwrap().add_timer().unwrap();
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert_text(&app, "Hubstaff · Stopped");
    let status = bounds_for(&app, "hubstaff-status");
    let second_row = bounds_for(&app, &format!("timer-row-{second}"));
    assert!(status.x >= 0.0 && status.x + status.width <= SIZE.0);
    assert!(second_row.y + second_row.height <= SIZE.1);
    let toggle_messages = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
        ui.click(iced_test::selector::id(format!("timer-toggle-{second}")))
            .expect("disabled Timer 2 Start remains discoverable");
        ui.into_messages().collect::<Vec<_>>()
    };
    assert!(toggle_messages.is_empty());

    click_id(&mut app, &format!("timer-row-{second}"));
    assert_eq!(app.focused_id.as_deref(), Some(second.as_str()));
    assert!(engine(&app).running().is_none());
    assert_eq!(state_of(&app, &second), TimerState::Unstarted);

    let session_id = engine(&app).session().id.clone();
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(engine(&app).session().id, session_id);
    assert_eq!(state_of(&app, &first), TimerState::Unstarted);
    assert_eq!(state_of(&app, &second), TimerState::Running);
    assert_eq!(engine(&app).events(&second).unwrap().len(), 1);
}

#[test]
fn selecting_current_task_while_stopped_arms_that_timer_for_tracking() {
    let (_db, mut app) = hubstaff_app("hubstaff-select-current-task");
    let first = timer_ids(&app)[0].clone();
    let second = app.engine.as_mut().unwrap().add_timer().unwrap();
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );

    let _ = app.update(Message::SelectTask(second.clone()));
    assert_eq!(app.focused_id.as_deref(), Some(second.as_str()));
    assert_eq!(
        app.hubstaff_resume_target.as_ref().unwrap().timer_ids[0],
        second
    );
    assert!(engine(&app).running().is_none());
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &first), TimerState::Unstarted);
    assert_eq!(state_of(&app, &second), TimerState::Running);
}

#[test]
fn selecting_paused_timer_two_while_stopped_replaces_the_resume_target() {
    let (_db, mut app) = hubstaff_app("hubstaff-select-paused-second");
    let first = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &first);
    let second = app.engine.as_mut().unwrap().add_timer().unwrap();
    let _ = app.update(Message::Start(second.clone()));
    let intent = app.pending_start.as_ref().unwrap().1;
    let request_id = app.hubstaff_poll_id;
    let _ = app.update(Message::HubstaffPolled {
        request_id,
        start_intent: Some(intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    });
    let _ = app.update(Message::Start(first.clone()));
    let intent = app.pending_start.as_ref().unwrap().1;
    let request_id = app.hubstaff_poll_id;
    let _ = app.update(Message::HubstaffPolled {
        request_id,
        start_intent: Some(intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    });
    let session_id = engine(&app).session().id.clone();

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &first), TimerState::Paused);
    assert_eq!(state_of(&app, &second), TimerState::Paused);
    assert_eq!(
        app.hubstaff_resume_target.as_ref().unwrap().timer_ids[0],
        first
    );

    let second_row = bounds_for(&app, &format!("timer-row-{second}"));
    assert!(second_row.y >= 0.0 && second_row.y + second_row.height <= SIZE.1);
    click_id(&mut app, &format!("timer-row-{second}"));
    assert!(engine(&app).running().is_none());
    assert_eq!(
        app.hubstaff_resume_target.as_ref().unwrap().timer_ids[0],
        second
    );

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(engine(&app).session().id, session_id);
    assert_eq!(state_of(&app, &first), TimerState::Paused);
    assert_eq!(state_of(&app, &second), TimerState::Running);
    assert_eq!(
        engine(&app)
            .events(&second)
            .unwrap()
            .iter()
            .map(|event| event.kind)
            .collect::<Vec<_>>(),
        [EventKind::Start, EventKind::Pause, EventKind::Resume]
    );
}

#[test]
fn selection_under_checking_unavailable_or_stale_status_does_not_arm_auto_start() {
    for (name, status, updated) in [
        ("checking", HubstaffStatus::Checking, None),
        (
            "unavailable",
            HubstaffStatus::Unavailable {
                reason: "CLI unavailable".into(),
            },
            None,
        ),
        (
            "stale",
            HubstaffStatus::Stopped {
                project: Some("Review".into()),
            },
            Some(Instant::now() - HUBSTAFF_FRESHNESS - Duration::from_secs(1)),
        ),
    ] {
        let (_db, mut app) = hubstaff_app(&format!("hubstaff-select-{name}"));
        let second = app.engine.as_mut().unwrap().add_timer().unwrap();
        app.hubstaff_status = Some(status);
        app.hubstaff_last_success = updated;
        click_id(&mut app, &format!("timer-row-{second}"));
        assert!(app.hubstaff_resume_target.is_none());
        report_hubstaff(
            &mut app,
            None,
            Ok(HubstaffSnapshot {
                tracking: true,
                project: Some("Review".into()),
            }),
        );
        assert!(engine(&app).running().is_none());
        assert_eq!(state_of(&app, &second), TimerState::Unstarted);
    }
}

#[test]
fn hubstaff_startup_intent_survives_readiness_failure_until_fresh_tracking() {
    let (_db, mut app) = hubstaff_app("hubstaff-startup-readiness-error");
    let id = timer_ids(&app)[0].clone();
    report_hubstaff(&mut app, None, Err(ProviderError("not ready yet".into())));
    assert_text(&app, "Hubstaff · Unavailable");
    assert!(engine(&app).running().is_none());
    assert_eq!(state_of(&app, &id), TimerState::Unstarted);

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert_eq!(engine(&app).timer(&id).unwrap().elapsed_ms, 0);
}

#[test]
fn hubstaff_diagnostics_capture_failed_poll_and_manual_override() {
    let (db, mut app) = hubstaff_app("hubstaff-diagnostics");
    let path = append_path_suffix(&db.0, "hubstaff.log");
    app.diagnostics = Some(diagnostics::Diagnostics::beside_database(db.0.clone()));

    let _ = app.begin_hubstaff_poll(None);
    let request = app.hubstaff_poll_id;
    let _ = app.handle_hubstaff_poll(request, None, Err(ProviderError("not ready yet".into())));
    let id = timer_ids(&app)[0].clone();
    let _ = app.update(Message::Start(id));
    let request = app.hubstaff_poll_id;
    let intent = app.pending_start.as_ref().map(|(_, intent)| *intent);
    let _ = app.handle_hubstaff_poll(
        request,
        intent,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("private project".into()),
        }),
    );

    let log = std::fs::read_to_string(path).unwrap();
    assert!(log.contains("poll_begin request=1 check_readiness=true"));
    assert!(log.contains("error=\"not ready yet\" failures=1 retry_ms=2000"));
    assert!(log.contains("startup_cancelled action=manual_start"));
    assert!(log.contains("manual_start_result request=2"));
    assert!(log.contains("started=true"));
    assert!(!log.contains("private project"));
}

#[test]
fn local_pause_end_and_close_cancel_pending_hubstaff_startup_follow() {
    let (_pause_db, mut paused) = hubstaff_app("hubstaff-startup-pause-cancel");
    let _ = paused.update(Message::Pause(None));
    let pause_timer = timer_ids(&paused)[0].clone();
    report_hubstaff(
        &mut paused,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert!(engine(&paused).running().is_none());
    assert_eq!(state_of(&paused, &pause_timer), TimerState::Unstarted);

    let (_end_db, mut ended) = hubstaff_app("hubstaff-startup-end-cancel");
    let _ = ended.update(Message::EndSession);
    let ended_timer = timer_ids(&ended)[0].clone();
    report_hubstaff(
        &mut ended,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert!(engine(&ended).running().is_none());
    assert_eq!(state_of(&ended, &ended_timer), TimerState::Unstarted);

    let (_close_db, mut closed) = hubstaff_app("hubstaff-startup-close-cancel");
    let _ = closed.update(Message::CloseRequested(iced::window::Id::unique()));
    let close_timer = timer_ids(&closed)[0].clone();
    report_hubstaff(
        &mut closed,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert!(engine(&closed).running().is_none());
    assert_eq!(state_of(&closed, &close_timer), TimerState::Unstarted);
}

#[test]
fn hubstaff_startup_does_not_adopt_a_task_from_history_or_start_in_standalone_mode() {
    let db = TempDb::new("hubstaff-startup-history");
    let (old_session, [old_task, ..]) = seed_linked_session(&db.0);
    let mut app = App::at_path_with_observer(
        db.0.clone(),
        ObserverConfig::Hubstaff(std::path::PathBuf::from("/fake/HubstaffCLI.bin.x86_64")),
    );
    let current_session = engine(&app).session().id.clone();
    let current_timer = timer_ids(&app)[0].clone();
    assert_ne!(current_session, old_session);
    assert_ne!(current_timer, old_task);
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(
        engine(&app).running().map(|timer| timer.id.as_str()),
        Some(current_timer.as_str())
    );
    assert_eq!(
        engine(&app)
            .timer(&current_timer)
            .unwrap()
            .continues_task_id,
        None
    );
    assert!(engine(&app).task(&old_task).unwrap().is_some());

    let standalone_db = TempDb::new("standalone-does-not-auto-start");
    let mut standalone = App::at_path(standalone_db.0.clone());
    let standalone_timer = timer_ids(&standalone)[0].clone();
    let _ = standalone.update(Message::Tick);
    assert!(engine(&standalone).running().is_none());
    assert_eq!(
        state_of(&standalone, &standalone_timer),
        TimerState::Unstarted
    );
}

#[test]
fn restored_clean_close_checkpoint_stays_paused_when_hubstaff_is_already_tracking() {
    let db = TempDb::new("hubstaff-restored-close-checkpoint");
    let timer_id;
    {
        let mut engine =
            TimerEngine::boot(lbx_timer::AppData::open(&db.0).unwrap(), at(0), 0).unwrap();
        timer_id = engine.timers()[0].id.clone();
        engine.start(&timer_id, at(0), 0).unwrap();
        engine.tick(at(5_000), 5_000).unwrap();
        engine.pause_for_close(at(5_000), 5_000).unwrap();
    }

    let mut app = App::at_path_with_observer(
        db.0.clone(),
        ObserverConfig::Hubstaff(std::path::PathBuf::from("/fake/HubstaffCLI.bin.x86_64")),
    );
    assert!(engine(&app).restored_from_checkpoint());
    assert!(app.hubstaff_startup_follow.is_none());
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert!(engine(&app).running().is_none());
    assert_eq!(state_of(&app, &timer_id), TimerState::Paused);
    assert_eq!(engine(&app).timer(&timer_id).unwrap().elapsed_ms, 5_000);
}

#[test]
fn failed_hubstaff_startup_auto_start_is_consumed_until_explicit_retry() {
    let (db, mut app) = hubstaff_app("hubstaff-startup-start-error");
    let id = timer_ids(&app)[0].clone();
    let conn = rusqlite::Connection::open(&db.0).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_hubstaff_start BEFORE INSERT ON events
         WHEN NEW.kind = 'start'
         BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;",
    )
    .unwrap();
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert!(engine(&app).running().is_none());
    assert!(app.error_message.is_some());
    assert!(engine(&app).events(&id).unwrap().is_empty());

    conn.execute_batch("DROP TRIGGER reject_hubstaff_start")
        .unwrap();
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert!(engine(&app).running().is_none());
    assert!(engine(&app).events(&id).unwrap().is_empty());

    let _ = app.update(Message::Start(id.clone()));
    let intent = app.pending_start.as_ref().unwrap().1;
    let request_id = app.hubstaff_poll_id;
    let _ = app.update(Message::HubstaffPolled {
        request_id,
        start_intent: Some(intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    });
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert_eq!(engine(&app).events(&id).unwrap().len(), 1);
}

#[test]
fn hubstaff_unavailable_and_stale_states_preserve_an_armed_resume() {
    let (_unavailable_db, mut unavailable, unavailable_id, _) =
        hubstaff_app_with_auto_resume_target("hubstaff-auto-unavailable");
    report_hubstaff(
        &mut unavailable,
        None,
        Err(ProviderError("CLI unavailable".into())),
    );
    assert!(unavailable.hubstaff_resume_target.is_some());
    report_hubstaff(
        &mut unavailable,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&unavailable, &unavailable_id), TimerState::Running);

    let (_stale_db, mut stale, stale_id, _) =
        hubstaff_app_with_auto_resume_target("hubstaff-auto-stale");
    stale.hubstaff_last_success =
        Some(Instant::now() - HUBSTAFF_FRESHNESS - Duration::from_secs(1));
    let _ = stale.update(Message::Tick);
    assert!(stale.hubstaff_resume_target.is_some());
    report_hubstaff(
        &mut stale,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&stale, &stale_id), TimerState::Running);
}

#[test]
fn hubstaff_failed_automatic_resume_is_consumed_until_the_user_retries() {
    let (db, mut app, id, _) = hubstaff_app_with_auto_resume_target("hubstaff-auto-resume-error");
    let conn = rusqlite::Connection::open(&db.0).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_hubstaff_resume BEFORE INSERT ON events
         WHEN NEW.kind = 'resume'
         BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;",
    )
    .unwrap();

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &id), TimerState::Paused);
    assert!(app.hubstaff_resume_target.is_none());
    assert!(app.error_message.is_some());
    assert_eq!(engine(&app).events(&id).unwrap().len(), 2);

    conn.execute_batch("DROP TRIGGER reject_hubstaff_resume")
        .unwrap();
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &id), TimerState::Paused);
    assert_eq!(engine(&app).events(&id).unwrap().len(), 2);

    let _ = app.update(Message::Start(id.clone()));
    let intent = app.pending_start.as_ref().unwrap().1;
    let request_id = app.hubstaff_poll_id;
    let _ = app.update(Message::HubstaffPolled {
        request_id,
        start_intent: Some(intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    });
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert_eq!(engine(&app).events(&id).unwrap().len(), 3);
}

#[test]
fn hubstaff_manual_actions_cancel_the_armed_resume_target() {
    let (_pause_db, mut paused, paused_id, _) =
        hubstaff_app_with_auto_resume_target("hubstaff-manual-pause");
    let _ = paused.update(Message::Pause(None));
    assert!(paused.hubstaff_resume_target.is_none());
    report_hubstaff(
        &mut paused,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&paused, &paused_id), TimerState::Paused);

    let (_end_db, mut ended, _, _) = hubstaff_app_with_auto_resume_target("hubstaff-manual-end");
    let _ = ended.update(Message::EndSession);
    report_hubstaff(
        &mut ended,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert!(engine(&ended).running().is_none());

    let (_close_db, mut closed, _, _) =
        hubstaff_app_with_auto_resume_target("hubstaff-manual-close");
    let _ = closed.update(Message::CloseRequested(iced::window::Id::unique()));
    report_hubstaff(
        &mut closed,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert!(engine(&closed).running().is_none());
}

#[test]
fn hubstaff_end_and_close_cancel_auto_resume_when_pause_save_fails() {
    let actions = [
        ("end", Message::EndSession),
        ("close", Message::CloseRequested(iced::window::Id::unique())),
    ];
    for (name, action) in actions {
        let (db, mut app) = hubstaff_app(&format!("hubstaff-pending-{name}"));
        let timer_id = timer_ids(&app)[0].clone();
        start_hubstaff_timer(&mut app, &timer_id);
        let conn = rusqlite::Connection::open(&db.0).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_hubstaff_pause BEFORE INSERT ON events
             WHEN NEW.kind = 'pause'
             BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;",
        )
        .unwrap();
        report_hubstaff(
            &mut app,
            None,
            Ok(HubstaffSnapshot {
                tracking: false,
                project: Some("Review".into()),
            }),
        );
        assert!(app.hubstaff_pause_retry);
        assert!(app.hubstaff_resume_candidate.is_some());

        let _ = app.update(action);
        assert!(app.hubstaff_resume_candidate.is_none());
        assert!(app.hubstaff_resume_target.is_none());
        assert!(app.hubstaff_pause_retry);
        conn.execute_batch("DROP TRIGGER reject_hubstaff_pause")
            .unwrap();
        let _ = app.update(Message::Tick);
        assert!(!app.hubstaff_pause_retry);
        assert_eq!(state_of(&app, &timer_id), TimerState::Paused);
        report_hubstaff(
            &mut app,
            None,
            Ok(HubstaffSnapshot {
                tracking: true,
                project: Some("Review".into()),
            }),
        );
        assert!(engine(&app).running().is_none());
        assert_eq!(state_of(&app, &timer_id), TimerState::Paused);
    }
}

#[test]
fn hubstaff_explicit_start_wins_and_focus_selects_next_stopped_target() {
    let (_start_db, mut started, paused_id, other_id) =
        hubstaff_app_with_auto_resume_target("hubstaff-manual-start");
    let _ = started.update(Message::Start(other_id.clone()));
    assert!(started.hubstaff_resume_target.is_none());
    let intent = started.pending_start.as_ref().unwrap().1;
    let request_id = started.hubstaff_poll_id;
    let _ = started.update(Message::HubstaffPolled {
        request_id,
        start_intent: Some(intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    });
    assert_eq!(state_of(&started, &paused_id), TimerState::Paused);
    assert_eq!(state_of(&started, &other_id), TimerState::Running);

    let (_focus_db, mut focused, paused_id, other_id) =
        hubstaff_app_with_auto_resume_target("hubstaff-focus-selects-target");
    let row = bounds_for(&focused, &format!("timer-row-{other_id}"));
    assert!(row.x >= 0.0 && row.x + row.width <= SIZE.0);
    let _ = focused.update(Message::FocusTimer(other_id.clone()));
    assert_eq!(
        focused.hubstaff_resume_target.as_ref().unwrap().timer_ids[0],
        other_id
    );
    report_hubstaff(
        &mut focused,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&focused, &paused_id), TimerState::Paused);
    assert_eq!(state_of(&focused, &other_id), TimerState::Running);
}

#[test]
fn hubstaff_history_selection_cancels_resume_and_session_load_replaces_target() {
    let select_db = TempDb::new("hubstaff-select-cancels");
    let (_, [history_task, ..]) = seed_linked_session(&select_db.0);
    let mut selected = App::at_path_with_observer(
        select_db.0.clone(),
        ObserverConfig::Hubstaff(std::path::PathBuf::from("/fake/HubstaffCLI.bin.x86_64")),
    );
    let selected_timer = timer_ids(&selected)[0].clone();
    start_hubstaff_timer(&mut selected, &selected_timer);
    report_hubstaff(
        &mut selected,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert!(selected.hubstaff_resume_target.is_some());
    let _ = selected.update(Message::SelectTask(history_task));
    assert!(selected.hubstaff_resume_target.is_none());
    report_hubstaff(
        &mut selected,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&selected, &selected_timer), TimerState::Paused);
    assert!(engine(&selected).running().is_none());

    let load_db = TempDb::new("hubstaff-load-cancels");
    let (source_session, _) = seed_linked_session(&load_db.0);
    let mut loaded = App::at_path_with_observer(
        load_db.0.clone(),
        ObserverConfig::Hubstaff(std::path::PathBuf::from("/fake/HubstaffCLI.bin.x86_64")),
    );
    let loaded_timer = timer_ids(&loaded)[0].clone();
    start_hubstaff_timer(&mut loaded, &loaded_timer);
    report_hubstaff(
        &mut loaded,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert!(loaded.hubstaff_resume_target.is_some());
    loaded.load_into_session(source_session, LoadMode::AddToCurrent);
    let restored = loaded.focused_id.clone().unwrap();
    assert_eq!(state_of(&loaded, &restored), TimerState::Unstarted);
    assert_eq!(
        loaded.hubstaff_resume_target.as_ref().unwrap().timer_ids[0],
        restored
    );
    report_hubstaff(
        &mut loaded,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&loaded, &loaded_timer), TimerState::Paused);
    assert_eq!(state_of(&loaded, &restored), TimerState::Running);
}

#[test]
fn mini_mode_controls_the_same_timers_and_restores_full_view() {
    let db = TempDb::new("mini-mode");
    let mut app = App::at_path(db.0.clone());
    click_text(&mut app, "Details");
    click_text(&mut app, "+ Add timer");
    click_text(&mut app, "Parallel timers");
    let ids = timer_ids(&app);
    click_id(&mut app, &format!("timer-toggle-{}", ids[0]));
    let session = engine(&app).session().id.clone();

    click_text(&mut app, "Mini mode");
    assert!(app.mini_mode);
    assert!(has_id_at(&app, "mini-layout", MINI_WINDOW_SIZE));
    assert!(!has_id_at(&app, "details-panel", MINI_WINDOW_SIZE));
    assert_eq!(app.focused_id.as_deref(), Some(ids[0].as_str()));
    for id in ["mini-timer-picker", "mini-primary-action"] {
        let bounds = bounds_at(&app, id, MINI_WINDOW_SIZE);
        assert!(bounds.x >= 0.0 && bounds.x + bounds.width <= MINI_WINDOW_SIZE.0);
        assert!(bounds.y >= 0.0 && bounds.y + bounds.height <= MINI_WINDOW_SIZE.1);
    }

    let select_timer = |app: &mut App, index: usize| {
        click_id(app, "mini-timer-picker");
        click_id(app, &format!("mini-choice-{}", ids[index]));
    };
    select_timer(&mut app, 1);
    assert_eq!(app.focused_id.as_deref(), Some(ids[1].as_str()));
    click_id(&mut app, "mini-primary-action");
    assert_eq!(engine(&app).running_timers().count(), 2);
    assert_text(&app, "2 running");
    snapshot(&app, MINI_WINDOW_SIZE, "lbx-timer-mini");

    select_timer(&mut app, 0);
    assert_eq!(app.focused_id.as_deref(), Some(ids[0].as_str()));
    click_id(&mut app, "mini-primary-action");
    assert_eq!(state_of(&app, &ids[0]), TimerState::Paused);
    assert_eq!(state_of(&app, &ids[1]), TimerState::Running);
    click_text(&mut app, "Full view");
    assert!(!app.mini_mode);
    assert!(has_id(&app, "details-panel"));
    assert_eq!(engine(&app).session().id, session);
    assert_eq!(state_of(&app, &ids[1]), TimerState::Running);
}

#[test]
fn mini_action_hit_area_matches_its_visible_edges() {
    let db = TempDb::new("mini-action-edges");
    let mut app = App::at_path(db.0.clone());
    let _ = app.update(Message::ToggleMiniMode);
    let bounds = bounds_at(&app, "mini-primary-action", MINI_WINDOW_SIZE);
    assert_eq!(bounds.height, BUTTON_HEIGHT);
    for (x, y, inside) in [
        (bounds.x + 2.0, bounds.y + 2.0, true),
        (
            bounds.x + bounds.width - 2.0,
            bounds.y + bounds.height - 2.0,
            true,
        ),
        (bounds.center_x(), bounds.y - 2.0, false),
        (bounds.center_x(), bounds.y + bounds.height + 2.0, false),
    ] {
        let mut ui =
            iced_test::Simulator::with_size(Default::default(), MINI_WINDOW_SIZE, app.view());
        ui.point_at(iced::Point::new(x, y));
        ui.simulate(iced_test::simulator::click());
        assert_eq!(
            ui.into_messages()
                .any(|message| matches!(message, Message::Start(_))),
            inside
        );
    }
}

#[test]
fn mini_full_view_works_with_the_timer_picker_open() {
    let (_db, mut app) = hubstaff_app("mini-return");
    for _ in 0..5 {
        let _ = app.update(Message::AddTimer);
    }
    let _ = app.update(Message::ToggleMiniMode);
    click_id(&mut app, "mini-timer-picker");
    assert!(app.mini_picker_open);
    let messages = {
        let mut ui =
            iced_test::Simulator::with_size(Default::default(), (360.0, 145.0), app.view());
        ui.click("Full view").unwrap();
        ui.into_messages().collect()
    };
    deliver(&mut app, messages);
    assert!(!app.mini_mode, "the first click should return to Full view");
    assert!(!app.mini_picker_open);
}

#[test]
fn parallel_timers_pause_independently_and_fit_the_default_window() {
    let db = TempDb::new("parallel-controls");
    let mut app = App::at_path(db.0.clone());
    click_text(&mut app, "Parallel timers");
    for _ in 0..3 {
        click_text(&mut app, "+ Add timer");
    }
    let ids = timer_ids(&app);
    for id in &ids[..2] {
        click_id(&mut app, &format!("timer-toggle-{id}"));
    }
    assert_eq!(engine(&app).running_timers().count(), 2);
    let fourth = bounds_for(&app, &format!("timer-toggle-{}", ids[3]));
    assert!(fourth.y + fourth.height <= SIZE.1);
    // The first row pauses itself while the second remains focused and runs.
    click_id(&mut app, &format!("timer-toggle-{}", ids[0]));
    assert_eq!(state_of(&app, &ids[0]), TimerState::Paused);
    assert_eq!(state_of(&app, &ids[1]), TimerState::Running);
    assert_eq!(app.focused_id.as_deref(), Some(ids[1].as_str()));
    click_text(&mut app, "Pause");
    assert!(engine(&app).running().is_none());
    click_text(&mut app, "Parallel timers");
    assert!(!engine(&app).session().parallel);
}

#[test]
fn hubstaff_resumes_all_parallel_timers_it_paused() {
    let (_db, mut app) = hubstaff_app("parallel-hubstaff");
    let _ = app.update(Message::SetParallel(true));
    let _ = app.update(Message::AddTimer);
    let _ = app.update(Message::AddTimer);
    let ids = timer_ids(&app);
    for id in &ids {
        start_hubstaff_timer(&mut app, id);
    }
    click_id(&mut app, &format!("timer-toggle-{}", ids[2]));
    assert_eq!(engine(&app).running_timers().count(), 2);
    report_hubstaff(&mut app, None, Err(ProviderError("timeout".into())));
    assert_eq!(app.time_verifications.len(), 2);
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: None,
        }),
    );
    assert!(engine(&app).running().is_none());
    assert!(app
        .time_verifications
        .iter()
        .all(|interval| interval.ended_at.is_some()));
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: None,
        }),
    );
    assert_eq!(engine(&app).running_timers().count(), 2);
    assert_eq!(state_of(&app, &ids[2]), TimerState::Paused);
}

#[test]
fn hubstaff_start_follows_a_session_restored_before_tracking() {
    let db = TempDb::new("hubstaff-restored-before-tracking");
    let (source, _) = seed_linked_session(&db.0);
    let mut app = App::at_path_with_observer(
        db.0.clone(),
        ObserverConfig::Hubstaff("/fake/HubstaffCLI.bin.x86_64".into()),
    );
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: None,
        }),
    );
    click_text(&mut app, "History");
    click_id(&mut app, &format!("history-row-{source}"));
    click_id(&mut app, &format!("resume-session-{source}"));
    let restored = app.focused_id.clone().unwrap();
    assert_eq!(state_of(&app, &restored), TimerState::Unstarted);
    assert!(engine(&app).events(&restored).unwrap().is_empty());

    for _ in 0..2 {
        report_hubstaff(
            &mut app,
            None,
            Ok(HubstaffSnapshot {
                tracking: true,
                project: None,
            }),
        );
    }
    assert_eq!(state_of(&app, &restored), TimerState::Running);
    let events = engine(&app).events(&restored).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::Start);
    assert_eq!(events[0].elapsed_ms, 0);
}

#[test]
fn hubstaff_session_load_cancels_auto_resume_even_when_pause_save_fails() {
    let db = TempDb::new("hubstaff-load-pause-failure");
    let (source_session, _) = seed_linked_session(&db.0);
    let mut app = App::at_path_with_observer(
        db.0.clone(),
        ObserverConfig::Hubstaff(std::path::PathBuf::from("/fake/HubstaffCLI.bin.x86_64")),
    );
    let timer_id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &timer_id);
    let conn = rusqlite::Connection::open(&db.0).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_hubstaff_pause BEFORE INSERT ON events
         WHEN NEW.kind = 'pause'
         BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;",
    )
    .unwrap();

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert!(app.hubstaff_pause_retry);
    assert!(app.hubstaff_resume_candidate.is_some());

    app.load_into_session(source_session, LoadMode::AddToCurrent);
    assert!(app.hubstaff_resume_candidate.is_none());
    assert!(app.hubstaff_resume_target.is_none());
    assert!(app.hubstaff_pause_retry);
    conn.execute_batch("DROP TRIGGER reject_hubstaff_pause")
        .unwrap();
    let _ = app.update(Message::Tick);
    assert!(!app.hubstaff_pause_retry);
    assert_eq!(state_of(&app, &timer_id), TimerState::Paused);

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert!(engine(&app).running().is_none());
    assert_eq!(state_of(&app, &timer_id), TimerState::Paused);
}

#[test]
fn hubstaff_failure_and_stale_state_keep_counting_without_pause_resume_events() {
    let (_db, mut app) = hubstaff_app("hubstaff-failure");
    let id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &id);

    report_hubstaff(&mut app, None, Err(ProviderError("CLI timed out".into())));
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert!(!app.can_start_timer());
    assert!(matches!(
        app.hubstaff_status,
        Some(HubstaffStatus::Unavailable { .. })
    ));
    let paused_elapsed = engine(&app).timer(&id).unwrap().elapsed_ms;
    app.monotonic_start = Instant::now() - Duration::from_secs(120);

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: None,
        }),
    );
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert!(engine(&app).timer(&id).unwrap().elapsed_ms >= paused_elapsed + 119_000);
    assert_eq!(engine(&app).events(&id).unwrap().len(), 1);
    assert_eq!(app.time_verifications.len(), 1);
    assert!(app.time_verifications[0].ended_at.is_some());
    assert!(app.can_start_timer());
    app.hubstaff_last_success = Some(Instant::now() - HUBSTAFF_FRESHNESS - Duration::from_secs(1));
    let _ = app.update(Message::Tick);
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert!(!app.can_start_timer());
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert!(app.can_start_timer());
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: None,
        }),
    );
    assert_eq!(engine(&app).events(&id).unwrap().len(), 1);
    assert_eq!(app.time_verifications.len(), 2);
}

#[test]
fn hubstaff_stale_state_marks_a_running_timer_unverified_until_audit_confirmation() {
    let (_db, mut app) = hubstaff_app("hubstaff-stale-running");
    let id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &id);
    app.hubstaff_last_success = Some(Instant::now() - HUBSTAFF_FRESHNESS - Duration::from_secs(1));

    let _ = app.update(Message::Tick);
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert!(!app.can_start_timer());
    let events = engine(&app).events(&id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(app.verification_label(Some(&id)), Some("Unverified"));
    assert!(app.time_verifications[0]
        .reason
        .contains("Hubstaff status is stale"));

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert!(app.can_start_timer());
}

#[test]
fn hubstaff_connection_recovery_respects_local_cancellation_and_system_sleep() {
    for action in [
        Message::Pause(None),
        Message::EndSession,
        Message::CloseRequested(iced::window::Id::unique()),
    ] {
        let (_db, mut app) = hubstaff_app("hubstaff-recovery-cancel");
        let id = timer_ids(&app)[0].clone();
        start_hubstaff_timer(&mut app, &id);
        report_hubstaff(&mut app, None, Err(ProviderError("CLI timed out".into())));
        assert!(app.hubstaff_resume_target.is_none());
        assert_eq!(state_of(&app, &id), TimerState::Running);
        let _ = app.update(action);
        report_hubstaff(&mut app, None, Err(ProviderError("invalid JSON".into())));
        report_hubstaff(
            &mut app,
            None,
            Ok(HubstaffSnapshot {
                tracking: true,
                project: None,
            }),
        );
        assert!(engine(&app).running().is_none());
        assert!(app.hubstaff_resume_target.is_none());
    }

    let (_db, mut app) = hubstaff_app("hubstaff-stale-after-sleep");
    let id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &id);
    let mono = app.mono_ms();
    app.engine
        .as_mut()
        .unwrap()
        .tick(Utc::now() - chrono::Duration::seconds(10), mono)
        .unwrap();
    app.hubstaff_last_success = Some(Instant::now() - HUBSTAFF_FRESHNESS - Duration::from_secs(1));
    let _ = app.update(Message::Tick);
    assert_eq!(
        engine(&app).events(&id).unwrap().last().unwrap().kind,
        EventKind::SleepPause
    );
    assert!(app.hubstaff_resume_target.is_none());
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: None,
        }),
    );
    assert!(engine(&app).running().is_none());
}

#[test]
fn details_shows_manual_and_hubstaff_event_triggers_with_stable_geometry() {
    let (_db, mut app) = hubstaff_app("hubstaff-event-triggers");
    let id = timer_ids(&app)[0].clone();
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: None,
        }),
    );
    click_text(&mut app, "Details");
    let card = bounds_for(&app, "active-panel");
    let details = bounds_for(&app, "details-panel");
    assert_text(
        &app,
        "Started “Timer 1” — Triggered by Hubstaff: tracking confirmed at launch.",
    );

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: None,
        }),
    );
    assert!(app
        .selected_log
        .last()
        .unwrap()
        .text
        .contains("Triggered by Hubstaff. Hubstaff reported tracking stopped"));
    // Repeated stopped responses retain the same target and pause event.
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: None,
        }),
    );
    assert_eq!(engine(&app).events(&id).unwrap().len(), 2);
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: None,
        }),
    );
    assert_text(
        &app,
        "Resumed “Timer 1” — Triggered by Hubstaff: tracking confirmed after an automatic pause.",
    );
    click_text(&mut app, "Pause");
    assert_text(&app, "Paused “Timer 1” — Triggered manually in LBX.");
    click_text(&mut app, "Resume");
    let intent = app.pending_start.as_ref().unwrap().1;
    report_hubstaff(
        &mut app,
        Some(intent),
        Ok(HubstaffSnapshot {
            tracking: true,
            project: None,
        }),
    );
    assert_text(&app, "Resumed “Timer 1” — Triggered manually in LBX.");
    assert_eq!(bounds_for(&app, "active-panel"), card);
    assert_eq!(bounds_for(&app, "details-panel"), details);
    assert!(!app.history_expanded);
}

#[test]
fn connection_outage_keeps_counting_then_automatically_clears_unverified_with_audit_evidence() {
    let (_db, mut app) = hubstaff_app("hubstaff-unverified-confirmed");
    let id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &id);
    for _ in 0..3 {
        click_text(&mut app, "+ Add timer");
    }
    let card = bounds_for(&app, "active-panel");
    let first_row = bounds_for(&app, &format!("timer-row-{id}"));
    report_hubstaff(&mut app, None, Err(ProviderError("CLI timeout".into())));
    assert_text(&app, "Running · Unverified");
    assert_text(&app, "Hubstaff · Unverified");
    let badge = bounds_for(&app, "hubstaff-status");
    assert!(badge.x >= 0.0 && badge.x + badge.width <= SIZE.0);
    for timer_id in timer_ids(&app) {
        let row = bounds_for(&app, &format!("timer-row-{timer_id}"));
        assert!(row.y >= 0.0 && row.y + row.height <= SIZE.1);
    }
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert_eq!(bounds_for(&app, "active-panel"), card);
    assert_eq!(bounds_for(&app, &format!("timer-row-{id}")), first_row);
    let before = engine(&app).timer(&id).unwrap().elapsed_ms;
    app.monotonic_start -= Duration::from_millis(500);
    let _ = app.update(Message::Tick);
    assert!(engine(&app).timer(&id).unwrap().elapsed_ms >= before + 450);
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(
        app.verification_label(Some(&id)),
        Some("Unverified"),
        "a tracking reply alone cannot establish continuity"
    );
    let audit = std::env::temp_dir().join(format!("lbx-audit-ui-{}", uuid::Uuid::new_v4()));
    let anchor = Utc::now() - chrono::Duration::seconds(60);
    std::fs::write(
        &audit,
        format!(
            "{} [AUDIT] (START_TRACKING) Tracking Started\n",
            anchor.format("%Y-%m-%d %H:%M:%S%.6f%z")
        ),
    )
    .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let results = runtime.block_on(verification::check_audit(
        Some(audit.clone()),
        app.time_verifications.clone(),
        Utc::now(),
        true,
    ));
    assert_eq!(results[0].state, VerificationState::Confirmed);
    let _ = app.update(Message::HubstaffVerificationChecked(results));
    assert_eq!(app.verification_label(Some(&id)), None);
    assert_text(&app, "Running");
    assert_text(&app, "Hubstaff · Tracking");
    assert_eq!(engine(&app).events(&id).unwrap().len(), 1);
    click_text(&mut app, "Details");
    let confirmed = app
        .selected_log
        .iter()
        .find(|entry| entry.text.contains("Confirmed time"))
        .unwrap()
        .text
        .clone();
    assert_text(&app, &confirmed);
    assert_eq!(bounds_for(&app, "active-panel"), card);
    assert!(!app.history_expanded);
    std::fs::remove_file(audit).unwrap();
}

#[test]
fn resuming_an_adjusted_timer_uses_original_local_time_for_the_next_verification() {
    let (_db, mut app) = hubstaff_app("hubstaff-adjusted-resume-checkpoint");
    let id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &id);
    app.monotonic_start -= Duration::from_millis(500);
    app.hubstaff_verified_checkpoints[0].1 -= chrono::Duration::milliseconds(500);
    report_hubstaff(&mut app, None, Err(ProviderError("timeout".into())));
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: None,
        }),
    );
    let interval = app.time_verifications[0].clone();
    let _ = app.update(Message::HubstaffVerificationChecked(vec![
        VerificationResult {
            id: interval.id,
            ended_at: interval.ended_at.unwrap(),
            state: VerificationState::Adjusted,
            evidence: "Automatically adjusted".into(),
            excluded_ranges: vec![(interval.started_at, interval.ended_at.unwrap())],
        },
    ]));
    assert!(
        engine(&app).timer(&id).unwrap().raw_elapsed_ms()
            > engine(&app).timer(&id).unwrap().elapsed_ms
    );
    click_text(&mut app, "Pause");
    start_hubstaff_timer(&mut app, &id);
    assert_eq!(
        app.hubstaff_verified_checkpoints[0].2,
        engine(&app).timer(&id).unwrap().raw_elapsed_ms()
    );
}

#[test]
fn hubstaff_failed_pause_stays_gated_and_retries_until_it_is_saved() {
    let (db, mut app) = hubstaff_app("hubstaff-pause-retry");
    let id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &id);
    let conn = rusqlite::Connection::open(&db.0).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_hubstaff_pause BEFORE INSERT ON events
         WHEN NEW.kind = 'pause'
         BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;",
    )
    .unwrap();

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert!(app.hubstaff_pause_retry);
    assert!(!app.can_start_timer());
    assert!(app.error_message.is_some());

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert!(app.hubstaff_pause_retry);
    assert_eq!(engine(&app).events(&id).unwrap().len(), 1);

    let _ = app.update(Message::Tick);
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert!(app.hubstaff_pause_retry);

    conn.execute_batch("DROP TRIGGER reject_hubstaff_pause")
        .unwrap();
    let _ = app.update(Message::Tick);
    assert_eq!(state_of(&app, &id), TimerState::Paused);
    assert!(!app.hubstaff_pause_retry);
    assert!(app.error_message.is_none());
    assert_eq!(engine(&app).events(&id).unwrap().len(), 2);

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &id), TimerState::Running);
    assert_eq!(engine(&app).events(&id).unwrap().len(), 3);
}

#[test]
fn selected_timer_target_survives_pause_retry_and_needs_a_fresh_tracking_poll() {
    let (_db, mut app, first, conn) =
        hubstaff_app_with_failed_pause("hubstaff-select-during-retry");
    let second = app.engine.as_mut().unwrap().add_timer().unwrap();
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert!(app.hubstaff_pause_retry);
    assert_eq!(
        app.hubstaff_resume_candidate.as_ref().unwrap().timer_ids[0],
        first
    );

    click_id(&mut app, &format!("timer-row-{second}"));
    assert!(app.hubstaff_resume_candidate.is_none());
    assert_eq!(
        app.hubstaff_resume_target.as_ref().unwrap().timer_ids[0],
        second
    );
    assert_eq!(state_of(&app, &second), TimerState::Unstarted);

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert!(app.hubstaff_pause_retry);
    assert!(app.hubstaff_resume_candidate.is_none());
    assert_eq!(
        app.hubstaff_resume_target.as_ref().unwrap().timer_ids[0],
        second
    );
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert!(app.hubstaff_pause_retry);
    assert!(engine(&app).running().is_some());
    assert_eq!(state_of(&app, &second), TimerState::Unstarted);

    conn.execute_batch("DROP TRIGGER reject_hubstaff_pause")
        .unwrap();
    let _ = app.update(Message::Tick);
    assert!(!app.hubstaff_pause_retry);
    assert_eq!(state_of(&app, &first), TimerState::Paused);
    assert_eq!(
        app.hubstaff_resume_target.as_ref().unwrap().timer_ids[0],
        second
    );
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &second), TimerState::Running);
    assert_eq!(engine(&app).events(&second).unwrap().len(), 1);
}

#[test]
fn hubstaff_user_end_does_not_rearm_auto_resume_during_a_failed_pause() {
    let (_db, mut app, timer_id, conn) = hubstaff_app_with_failed_pause("hubstaff-end-retry-arm");
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert!(app.hubstaff_pause_retry);
    assert!(app.hubstaff_resume_candidate.is_some());

    let _ = app.update(Message::EndSession);
    assert!(app.hubstaff_resume_candidate.is_none());
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert!(app.hubstaff_pause_retry);
    assert!(app.hubstaff_resume_candidate.is_none());

    conn.execute_batch("DROP TRIGGER reject_hubstaff_pause")
        .unwrap();
    let _ = app.update(Message::Tick);
    assert!(!app.hubstaff_pause_retry);
    assert!(app.hubstaff_resume_target.is_none());
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &timer_id), TimerState::Paused);
    assert!(engine(&app).running().is_none());
}

#[test]
fn hubstaff_unavailable_pause_failure_retains_target_through_a_stopped_reply() {
    let (_db, mut app, timer_id, conn) =
        hubstaff_app_with_failed_pause("hubstaff-unavailable-retry-arm");
    report_hubstaff(&mut app, None, Err(ProviderError("CLI unavailable".into())));
    assert!(!app.hubstaff_pause_retry);
    assert_eq!(state_of(&app, &timer_id), TimerState::Running);
    assert_eq!(app.verification_label(Some(&timer_id)), Some("Unverified"));

    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    assert!(app.hubstaff_pause_retry);
    assert!(app.hubstaff_resume_candidate.is_some());

    conn.execute_batch("DROP TRIGGER reject_hubstaff_pause")
        .unwrap();
    let _ = app.update(Message::Tick);
    assert!(!app.hubstaff_pause_retry);
    assert!(app.hubstaff_resume_target.is_some());
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert_eq!(state_of(&app, &timer_id), TimerState::Running);
}

#[test]
fn hubstaff_pause_retry_freezes_detection_time_across_retries_and_user_actions() {
    let (db, mut app) = hubstaff_app("hubstaff-pause-boundary");
    let id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &id);
    let session_id = engine(&app).session().id.clone();
    let conn = rusqlite::Connection::open(&db.0).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_hubstaff_pause BEFORE INSERT ON events
         WHEN NEW.kind = 'pause'
         BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;",
    )
    .unwrap();

    app.monotonic_start = Instant::now() - Duration::from_secs(5);
    let detected_before = Utc::now();
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: false,
            project: Some("Review".into()),
        }),
    );
    let detected_after = Utc::now();
    let detected_elapsed = engine(&app).timer(&id).unwrap().elapsed_ms;
    assert!((4_000..=6_000).contains(&detected_elapsed));
    assert_eq!(engine(&app).events(&id).unwrap().len(), 1);

    app.monotonic_start = Instant::now() - Duration::from_secs(15);
    let _ = app.update(Message::Tick);
    assert_eq!(
        engine(&app).timer(&id).unwrap().elapsed_ms,
        detected_elapsed
    );

    app.monotonic_start = Instant::now() - Duration::from_secs(20);
    let _ = app.update(Message::Pause(None));
    assert!(app.hubstaff_resume_candidate.is_none());
    assert_eq!(
        engine(&app).timer(&id).unwrap().elapsed_ms,
        detected_elapsed
    );
    assert_eq!(engine(&app).session().id, session_id);

    app.monotonic_start = Instant::now() - Duration::from_secs(25);
    let _ = app.update(Message::EndSession);
    assert_eq!(
        engine(&app).timer(&id).unwrap().elapsed_ms,
        detected_elapsed
    );
    assert_eq!(engine(&app).session().id, session_id);

    app.monotonic_start = Instant::now() - Duration::from_secs(30);
    let _ = app.update(Message::CloseRequested(iced::window::Id::unique()));
    assert_eq!(
        engine(&app).timer(&id).unwrap().elapsed_ms,
        detected_elapsed
    );
    assert_eq!(engine(&app).session().id, session_id);

    conn.execute_batch("DROP TRIGGER reject_hubstaff_pause")
        .unwrap();
    app.monotonic_start = Instant::now() - Duration::from_secs(40);
    let _ = app.update(Message::EndSession);
    let events = engine(&app).events(&id).unwrap();
    assert_eq!(events[1].kind, EventKind::Pause);
    assert_eq!(events[1].elapsed_ms, detected_elapsed);
    assert!(events[1].occurred_at.timestamp_millis() >= detected_before.timestamp_millis());
    assert!(events[1].occurred_at.timestamp_millis() <= detected_after.timestamp_millis());
    assert_eq!(events.len(), 3);
    assert_eq!(events[2].kind, EventKind::Stop);
    report_hubstaff(
        &mut app,
        None,
        Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    );
    assert!(engine(&app).running().is_none());
}

#[test]
fn hubstaff_end_session_keeps_tracking_independent_and_pause_cancels_a_pending_start() {
    let (_db, mut app) = hubstaff_app("hubstaff-end");
    let first = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &first);

    let _ = app.update(Message::EndSession);
    assert!(engine(&app).running().is_none());
    assert_eq!(engine(&app).timers().len(), 1);
    assert!(matches!(
        app.hubstaff_status,
        Some(HubstaffStatus::Tracking { .. })
    ));

    let second = timer_ids(&app)[0].clone();
    let _ = app.update(Message::Start(second.clone()));
    let intent = app.pending_start.as_ref().unwrap().1;
    let request_id = app.hubstaff_poll_id;
    let _ = app.update(Message::Pause(None));
    let _ = app.update(Message::HubstaffPolled {
        request_id,
        start_intent: Some(intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Still tracking".into()),
        }),
    });
    assert!(engine(&app).running().is_none());
    assert!(app.pending_start.is_none());

    let _ = app.update(Message::Start(second.clone()));
    let intent = app.pending_start.as_ref().unwrap().1;
    let request_id = app.hubstaff_poll_id;
    let _ = app.update(Message::HubstaffPolled {
        request_id,
        start_intent: Some(intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Still tracking".into()),
        }),
    });
    assert_eq!(state_of(&app, &second), TimerState::Running);
}

#[test]
fn hubstaff_end_session_and_close_cancel_pending_async_starts() {
    let (_end_db, mut ended) = hubstaff_app("hubstaff-end-pending");
    let old_id = timer_ids(&ended)[0].clone();
    let _ = ended.update(Message::Start(old_id));
    let intent = ended.pending_start.as_ref().unwrap().1;
    let request_id = ended.hubstaff_poll_id;
    let _ = ended.update(Message::EndSession);
    let _ = ended.update(Message::HubstaffPolled {
        request_id,
        start_intent: Some(intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Still tracking".into()),
        }),
    });
    assert!(engine(&ended).running().is_none());
    assert!(ended.pending_start.is_none());

    let (_close_db, mut closed) = hubstaff_app("hubstaff-close-pending");
    let old_id = timer_ids(&closed)[0].clone();
    let _ = closed.update(Message::Start(old_id));
    let intent = closed.pending_start.as_ref().unwrap().1;
    let request_id = closed.hubstaff_poll_id;
    let _ = closed.update(Message::CloseRequested(iced::window::Id::unique()));
    let _ = closed.update(Message::HubstaffPolled {
        request_id,
        start_intent: Some(intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Still tracking".into()),
        }),
    });
    assert!(engine(&closed).running().is_none());
    assert!(closed.pending_start.is_none());
}

#[test]
fn hubstaff_newer_start_intent_waits_for_its_own_fresh_poll() {
    let (_db, mut app) = hubstaff_app("hubstaff-newer-intent");
    let first = timer_ids(&app)[0].clone();
    let second = app.engine.as_mut().unwrap().add_timer().unwrap();

    let _ = app.update(Message::Start(first.clone()));
    let old_intent = app.pending_start.as_ref().unwrap().1;
    let old_request = app.hubstaff_poll_id;
    let _ = app.update(Message::Start(second.clone()));
    let new_intent = app.pending_start.as_ref().unwrap().1;
    assert_ne!(old_intent, new_intent);
    assert_eq!(app.hubstaff_poll_id, old_request, "polls never overlap");

    let _ = app.update(Message::HubstaffPolled {
        request_id: old_request,
        start_intent: Some(old_intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    });
    assert!(engine(&app).running().is_none());
    assert_eq!(app.hubstaff_poll_id, old_request + 1);
    let new_request = app.hubstaff_poll_id;
    let _ = app.update(Message::HubstaffPolled {
        request_id: new_request,
        start_intent: Some(new_intent),
        result: Ok(HubstaffSnapshot {
            tracking: true,
            project: Some("Review".into()),
        }),
    });
    assert_eq!(state_of(&app, &first), TimerState::Unstarted);
    assert_eq!(state_of(&app, &second), TimerState::Running);
}

#[test]
fn hubstaff_unavailable_never_starts_from_a_forged_message_but_keeps_local_controls() {
    let db = TempDb::new("hubstaff-unavailable-controls");
    let mut app = App::at_path_with_observer(
        db.0.clone(),
        ObserverConfig::Unavailable("bad explicit CLI override".into()),
    );
    let id = timer_ids(&app)[0].clone();
    let _ = app.update(Message::Start(id.clone()));
    assert!(engine(&app).running().is_none());
    assert!(app.pending_start.is_none());

    assert!(app.run(|engine, now, mono| engine.start(&id, now, mono)));
    assert_eq!(state_of(&app, &id), TimerState::Running);
    click_text(&mut app, "Pause");
    assert_eq!(state_of(&app, &id), TimerState::Paused);
    let session_before = engine(&app).session().id.clone();
    click_text(&mut app, "End session");
    assert_ne!(engine(&app).session().id, session_before);
    assert!(matches!(
        app.hubstaff_status,
        Some(HubstaffStatus::Unavailable { .. })
    ));
}

/// Record a finished three-timer session with injected clocks:
/// Review 5 min, Email 3 min, Review 2 min, idle 1 min, QA 1 min.
fn seed_linked_session(path: &std::path::Path) -> (String, [String; 3]) {
    let mut engine =
        TimerEngine::boot(AppData::open(path).unwrap(), at(0), 0).expect("seed engine");
    let review = engine.timers()[0].id.clone();
    let email = engine.add_timer().unwrap();
    let qa = engine.add_timer().unwrap();
    engine.update_name_notes(&review, "Review", "").unwrap();
    engine.update_name_notes(&email, "Email", "").unwrap();
    let minute = 60_000i64;
    let step = |engine: &mut TimerEngine, t: i64| engine.tick(at(t), t as u64).unwrap();
    engine.start(&review, at(0), 0).unwrap();
    step(&mut engine, 5 * minute);
    engine
        .start(&email, at(5 * minute), (5 * minute) as u64)
        .unwrap();
    step(&mut engine, 8 * minute);
    engine
        .start(&review, at(8 * minute), (8 * minute) as u64)
        .unwrap();
    step(&mut engine, 10 * minute);
    engine.pause(at(10 * minute), (10 * minute) as u64).unwrap();
    engine
        .start(&qa, at(11 * minute), (11 * minute) as u64)
        .unwrap();
    step(&mut engine, 12 * minute);
    let session = engine
        .end_session(at(12 * minute), (12 * minute) as u64)
        .unwrap()
        .expect("session recorded");
    (session, [review, email, qa])
}

#[test]
fn aggregate_report_opens_from_history_with_all_timer_notes_and_copyable_summary() {
    let db = TempDb::new("aggregate-report-ui");
    let source;
    {
        let mut timer_engine = TimerEngine::boot(AppData::open(&db.0).unwrap(), at(0), 0).unwrap();
        let first = timer_engine.timers()[0].id.clone();
        let second = timer_engine.add_timer().unwrap();
        timer_engine
            .update_name_notes(
                &first,
                "Multiple dice types",
                "Implemented dice types.\nAdded unit tests.",
            )
            .unwrap();
        timer_engine
            .update_name_notes(&second, "Local multiplayer", "Local play flow.")
            .unwrap();
        timer_engine.start(&first, at(0), 0).unwrap();
        timer_engine
            .start(&second, at(1_200_000), 1_200_000)
            .unwrap();
        source = timer_engine
            .end_session(at(1_800_000), 1_800_000)
            .unwrap()
            .unwrap();
        let loaded = timer_engine
            .load_session(&source, LoadMode::AddToCurrent, at(3_600_000), 3_600_000)
            .unwrap();
        timer_engine
            .update_name_notes(
                &loaded[0],
                "Multiple dice types",
                "Added more dice variants.",
            )
            .unwrap();
        timer_engine
            .start(&loaded[0], at(3_600_000), 3_600_000)
            .unwrap();
        timer_engine
            .start(&loaded[1], at(4_200_000), 4_200_000)
            .unwrap();
        let third = timer_engine.add_timer().unwrap();
        timer_engine
            .update_name_notes(&third, "Documentation", "Updated the guide.")
            .unwrap();
        timer_engine
            .start(&third, at(4_500_000), 4_500_000)
            .unwrap();
        timer_engine.end_session(at(4_620_000), 4_620_000).unwrap();
    }
    let mut app = App::at_path(db.0.clone());
    click_text(&mut app, "History");
    click_id(&mut app, &format!("history-row-{source}"));
    let current = engine(&app).session().id.clone();
    let focus = app.focused_id.clone();
    let card = bounds_for(&app, "active-panel");
    click_id(&mut app, &format!("report-session-{source}"));
    assert_text(&app, "Session report");
    assert_text(&app, "0.78 h");
    assert_text(&app, "0.5 h");
    assert_text(&app, "0.25 h");
    assert_text(&app, "0.03 h");
    assert_text(&app, "Implemented dice types.\nAdded unit tests.");
    assert_text(&app, "Added more dice variants.");
    assert_text(&app, "Local play flow.");
    assert_text(&app, "Updated the guide.");
    assert_eq!(app.report.as_ref().unwrap().data.recordings.len(), 2);
    assert_eq!(app.focused_id, focus);
    assert_eq!(engine(&app).session().id, current);
    assert!(!app.report.as_ref().unwrap().show_recordings);
    for size in [SIZE, (1280.0, 800.0), (360.0, 480.0)] {
        for id in [
            "session-report",
            "report-copy",
            "report-refresh",
            "report-close",
            "report-scroll",
        ] {
            let bounds = bounds_at(&app, id, size);
            assert!(
                bounds.x >= 0.0 && bounds.x + bounds.width <= size.0,
                "{id}: {bounds:?}"
            );
            assert!(
                bounds.y >= 0.0 && bounds.y + bounds.height <= size.1,
                "{id}: {bounds:?}"
            );
        }
    }
    let copied = app.report_text().unwrap();
    assert!(copied.contains("Total tracked time: 0.78 h"));
    assert!(copied.contains("Multiple dice types — 0.5 h (64%)"));
    assert!(copied.contains("    Implemented dice types.\n    Added unit tests."));
    assert_eq!(copied.matches("Local play flow.").count(), 1);
    click_id(&mut app, "report-copy");
    assert_eq!(app.report_text().unwrap(), copied);
    app.report.as_mut().unwrap().generated_at = at(4_620_000);
    snapshot(&app, SIZE, "lbx-timer-decimal-hours-report");
    snapshot(&app, (1280.0, 800.0), "lbx-timer-decimal-hours-report-wide");
    click_id(&mut app, "report-recordings-toggle");
    assert!(app.report.as_ref().unwrap().show_recordings);
    assert!(has_id(&app, &format!("report-recording-{source}")));
    click_id(&mut app, "report-close");
    assert!(app.report.is_none());
    assert_eq!(bounds_for(&app, "active-panel"), card);
    assert_eq!(app.focused_id, focus);
}

#[test]
fn session_total_shows_decimal_hours_with_stable_controls() {
    let db = TempDb::new("clock-decimal-hours");
    let mut app = App::at_path(db.0.clone());
    let card = bounds_for(&app, "active-panel");
    let action = bounds_for(&app, "primary-action");
    assert_text(&app, "0.0 h");

    click_text(&mut app, "Start");
    let (now, mono) = app.now_and_mono();
    let elapsed = 24 * 60 * 1_000;
    app.engine
        .as_mut()
        .unwrap()
        .tick(
            now + chrono::Duration::milliseconds(elapsed),
            mono + elapsed as u64,
        )
        .unwrap();

    assert_text(&app, "00:24:00");
    click_text(&mut app, "+ Add timer");
    let other = timer_ids(&app)[1].clone();
    click_id(&mut app, &format!("timer-row-{other}"));
    assert_eq!(app.focused_timer().unwrap().elapsed_ms, 0);
    assert_text(&app, "0.4 h");
    assert_eq!(bounds_for(&app, "active-panel"), card);
    assert_eq!(bounds_for(&app, "primary-action"), action);
}

#[test]
fn live_aggregate_report_is_a_refreshable_snapshot_and_preserves_pending_verification() {
    let (_db, mut app) = hubstaff_app("aggregate-report-unverified");
    let id = timer_ids(&app)[0].clone();
    start_hubstaff_timer(&mut app, &id);
    let source = engine(&app).session().id.clone();
    paste_notes(&mut app, "Current timer notes");
    report_hubstaff(&mut app, None, Err(ProviderError("CLI timeout".into())));
    let _ = app.update(Message::OpenReport(source.clone()));
    assert!(app.report.as_ref().unwrap().unverified);
    assert_text(&app, "Current timer notes");
    assert!(app
        .report_text()
        .unwrap()
        .contains("Includes Unverified time awaiting Hubstaff evidence."));
    assert!(engine(&app).running().is_some());
    let old_total = app.report.as_ref().unwrap().data.total_ms();
    app.monotonic_start -= Duration::from_secs(2);
    let _ = app.update(Message::Tick);
    assert_eq!(app.report.as_ref().unwrap().data.total_ms(), old_total);
    click_id(&mut app, "report-refresh");
    assert!(app.report.as_ref().unwrap().data.total_ms() >= old_total + 1900);
    assert!(engine(&app).running().is_some());
    assert_eq!(engine(&app).session().id, source);
    click_id(&mut app, "report-close");
    assert!(engine(&app).running().is_some());
}

#[test]
fn layout_discloses_panels_progressively_and_keeps_controls_stable() {
    let db = TempDb::new("layout");
    let mut app = App::at_path(db.0.clone());

    let idle_card = bounds_for(&app, "active-panel");
    assert!(
        idle_card.width <= 450.0,
        "timer card too wide: {idle_card:?}"
    );
    assert!(idle_card.height >= 180.0, "timer card slot: {idle_card:?}");
    let idle_primary = bounds_for(&app, "primary-action");
    let idle_end = bounds_for(&app, "end-session-action");
    assert_text(&app, "Details");
    assert_text(&app, "History");
    assert_text(&app, "Timer 1");
    assert_text(&app, "+ Add timer");
    assert!(!has_text(&app, "TIMER"));
    assert!(!has_text(&app, "Ready"));
    assert!(!has_id(&app, "task-name"), "details collapsed by default");
    assert!(!has_text(&app, "×"), "the only timer is removable");
    snapshot(&app, SIZE, "lbx-timer-idle");

    click_text(&mut app, "Details");
    click_text(&mut app, "History");
    assert!(app.details_expanded && app.history_expanded);
    assert!(!has_text(&app, "Task details"));
    assert!(!has_text(&app, "Saved tasks"));

    click_text(&mut app, "Start");
    assert!(app.details_expanded && app.history_expanded);
    let running_card = bounds_for(&app, "active-panel");
    assert_eq!(idle_card, running_card, "start changed timer card geometry");
    assert_eq!(idle_primary, bounds_for(&app, "primary-action"));
    assert_eq!(idle_end, bounds_for(&app, "end-session-action"));

    let _ = app.update(Message::Tick);
    assert_eq!(
        running_card,
        bounds_for(&app, "active-panel"),
        "tick moved card"
    );

    let _ = app.update(Message::NameChanged(
        "A very long task name that must not move the controls".into(),
    ));
    assert_eq!(running_card, bounds_for(&app, "active-panel"), "long name");
    let row_id = format!("timer-row-{}", timer_ids(&app)[0]);
    assert_eq!(bounds_for(&app, &row_id).height, TIMER_ROW_HEIGHT);

    click_text(&mut app, "Pause");
    assert_eq!(running_card, bounds_for(&app, "active-panel"), "pause");
    assert_eq!(idle_primary, bounds_for(&app, "primary-action"));
    click_text(&mut app, "Resume");
    assert_eq!(idle_primary, bounds_for(&app, "primary-action"));

    // Adding timers never moves the clock or its controls.
    click_text(&mut app, "+ Add timer");
    click_text(&mut app, "+ Add timer");
    assert_eq!(running_card, bounds_for(&app, "active-panel"), "add timer");
    assert_eq!(idle_primary, bounds_for(&app, "primary-action"));
    assert_eq!(idle_end, bounds_for(&app, "end-session-action"));

    app.notice = Some("Recovered the previous task; the uncertain gap was not counted.".into());
    assert_eq!(running_card, bounds_for(&app, "active-panel"), "notice");
    app.notice = None;
    app.error_message = Some("simulated persistence error".into());
    assert_eq!(running_card, bounds_for(&app, "active-panel"), "error");
    app.error_message = None;

    click_text(&mut app, "End session");
    assert!(app.details_expanded && app.history_expanded);
    assert_eq!(
        running_card,
        bounds_for(&app, "active-panel"),
        "end session"
    );
    assert_eq!(
        engine(&app).timers().len(),
        1,
        "fresh session has one timer"
    );
    assert_eq!(engine(&app).timers()[0].state, TimerState::Unstarted);
    assert_text(&app, "00:00:00");

    let key = app.history[0].id().to_owned();
    let history_row = format!("history-row-{key}");
    assert_eq!(bounds_for(&app, &history_row).height, HISTORY_ROW_HEIGHT);
    {
        let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
        let title = ui
            .find(session_title(&app.history[0], false))
            .expect("session title rendered");
        assert!(
            title.bounds().height <= 24.0,
            "title wrapped: {:?}",
            title.bounds()
        );
    }

    let event_bounds = bounds_at(&app, "events-scroll", (480.0, 1000.0));
    assert!(
        event_bounds.width >= 360.0,
        "event list narrow: {event_bounds:?}"
    );
    // After End session, Details shows the new session's timer; select
    // the ended one from history to read its log.
    assert!(app.selected_log.is_empty(), "ended timer still in Details");
    let ended = app.history[0].tasks[0].id.clone();
    let _ = app.update(Message::SelectTask(ended));
    let first_entry = app.selected_log.first().expect("start entry").clone();
    assert!(
        first_entry.text.starts_with("Started “"),
        "{}",
        first_entry.text
    );
    {
        let mut event_ui =
            iced_test::Simulator::with_size(Default::default(), (480.0, 1000.0), app.view());
        assert!(
            event_ui.find(first_entry.text.as_str()).is_ok(),
            "log sentence should be rendered in full"
        );
        assert!(
            event_ui.find(log_time(&first_entry)).is_ok(),
            "event timestamp should remain fully readable"
        );
    }

    click_text(&mut app, "History");
    assert!(!app.history_expanded && app.details_expanded);
    click_text(&mut app, "Details");
    assert!(
        !has_id(&app, "task-name"),
        "details disclosure hides fields"
    );
}

#[test]
fn timer_list_fits_the_default_window_and_scrolls_after_four_rows() {
    let db = TempDb::new("list");
    let mut app = App::at_path(db.0.clone());
    let one_row = bounds_for(&app, "timers-scroll").height;
    assert_eq!(one_row, TIMER_ROW_HEIGHT);
    for _ in 0..3 {
        click_text(&mut app, "+ Add timer");
    }
    let four_rows = bounds_for(&app, "timers-scroll").height;
    assert_eq!(four_rows, 4.0 * TIMER_ROW_HEIGHT + 3.0 * TIMER_ROW_SPACING);
    // With four timers every control is on screen at the default size.
    for id in [
        "primary-action",
        "end-session-action",
        "add-timer",
        "history-disclosure",
    ] {
        let bounds = bounds_for(&app, id);
        assert!(
            bounds.y + bounds.height <= SIZE.1,
            "{id} is below the fold: {bounds:?}"
        );
    }
    snapshot(&app, SIZE, "lbx-timer-four-timers");

    for _ in 4..MAX_TIMERS {
        click_text(&mut app, "+ Add timer");
    }
    assert_eq!(engine(&app).timers().len(), MAX_TIMERS);
    assert_eq!(
        bounds_for(&app, "timers-scroll").height,
        four_rows,
        "list grew"
    );
    let _ = app.update(Message::AddTimer);
    assert_eq!(engine(&app).timers().len(), MAX_TIMERS, "limit ignored");
}

#[test]
fn any_row_starts_with_one_click_and_pauses_the_running_timer() {
    let db = TempDb::new("rows");
    let mut app = App::at_path(db.0.clone());
    click_text(&mut app, "+ Add timer");
    click_text(&mut app, "+ Add timer");
    let ids = timer_ids(&app);
    assert_eq!(ids.len(), 3);
    assert!(ids
        .iter()
        .all(|id| state_of(&app, id) == TimerState::Unstarted));
    assert!(
        engine(&app).history().unwrap().is_empty(),
        "adding stored rows"
    );

    click_id(&mut app, &format!("timer-toggle-{}", ids[0]));
    assert_eq!(state_of(&app, &ids[0]), TimerState::Running);
    assert_text(&app, "Running");

    // Timer 2 starts straight from its row: no selecting it first.
    click_id(&mut app, &format!("timer-toggle-{}", ids[1]));
    assert_eq!(state_of(&app, &ids[0]), TimerState::Paused);
    assert_eq!(state_of(&app, &ids[1]), TimerState::Running);
    assert_eq!(app.focused_id.as_deref(), Some(ids[1].as_str()));
    assert_text(&app, "Timer 2");
    snapshot(&app, SIZE, "lbx-timer-switched");

    // Even while another timer is focused in the clock card, a row's
    // button acts on that row.
    click_id(&mut app, &format!("timer-row-{}", ids[2]));
    assert_eq!(app.focused_id.as_deref(), Some(ids[2].as_str()));
    assert_eq!(
        state_of(&app, &ids[1]),
        TimerState::Running,
        "focus started it"
    );
    click_id(&mut app, &format!("timer-toggle-{}", ids[0]));
    assert_eq!(state_of(&app, &ids[1]), TimerState::Paused);
    assert_eq!(state_of(&app, &ids[0]), TimerState::Running);
    assert_eq!(app.focused_id.as_deref(), Some(ids[0].as_str()));

    // The running row's button pauses the set; it reads Resume after.
    click_id(&mut app, &format!("timer-toggle-{}", ids[0]));
    assert!(engine(&app).running().is_none());
    assert_text(&app, "Paused");
    assert_text(&app, "Resume");
    click_id(&mut app, &format!("timer-toggle-{}", ids[1]));
    assert_eq!(state_of(&app, &ids[1]), TimerState::Running);

    let running: Vec<_> = engine(&app)
        .history()
        .unwrap()
        .into_iter()
        .filter(|t| t.state == TaskState::Running)
        .collect();
    assert_eq!(running.len(), 1);
}

#[test]
fn only_unstarted_extra_timers_can_be_removed() {
    let db = TempDb::new("remove");
    let mut app = App::at_path(db.0.clone());
    click_text(&mut app, "+ Add timer");
    let ids = timer_ids(&app);
    assert_text(&app, "×");
    click_id(&mut app, &format!("timer-row-{}", ids[1]));
    click_id(&mut app, &format!("timer-remove-{}", ids[1]));
    assert_eq!(timer_ids(&app), vec![ids[0].clone()]);
    assert_eq!(app.focused_id.as_deref(), Some(ids[0].as_str()));
    assert!(!has_text(&app, "×"));

    click_text(&mut app, "Start");
    click_text(&mut app, "+ Add timer");
    click_text(&mut app, "Pause");
    // A timer with recorded time cannot be removed mid-session.
    let _ = app.update(Message::RemoveTimer(ids[0].clone()));
    assert!(app.error_message.is_some());
    assert_eq!(engine(&app).timers().len(), 2);
}

#[test]
fn history_groups_linked_timers_with_totals_shares_and_timeline() {
    let db = TempDb::new("history");
    let (session_id, [review, email, qa]) = seed_linked_session(&db.0);
    let mut app = App::at_path(db.0.clone());
    click_text(&mut app, "History");
    assert_eq!(app.history.len(), 1);
    assert_eq!(app.history[0].total_ms(), 11 * 60_000);
    assert_text(&app, "00:11:00");
    assert_text(&app, "3 timers ▾");
    assert!(!has_id(&app, &format!("session-detail-{session_id}")));

    click_id(&mut app, &format!("history-row-{session_id}"));
    assert!(has_id(&app, &format!("session-detail-{session_id}")));
    assert!(has_id(&app, &format!("share-bar-{session_id}")));
    assert_text(&app, "3 timers ▴");
    for (id, share) in [(&review, "64%"), (&email, "27%"), (&qa, "9%")] {
        assert!(has_id(&app, &format!("history-task-{id}")));
        assert_text(&app, share);
    }
    assert_text(&app, "00:07:00");
    assert_text(&app, "Timer 3");

    let segments = &app.breakdowns[&session_id];
    assert_eq!(
        segments
            .iter()
            .map(|s| s.duration_ms / 60_000)
            .collect::<Vec<_>>(),
        vec![5, 3, 2, 1]
    );
    assert_text(&app, "Timeline");
    assert_text(&app, "Paused");
    {
        let mut ui =
            iced_test::Simulator::with_size(Default::default(), (480.0, 1200.0), app.view());
        assert!(ui.find("Email").is_ok());
    }

    // Seeded with injected clocks, so the render is already reproducible
    // (up to the machine's time zone) and keeps its idle gap.
    snapshot(&app, (480.0, 1200.0), "lbx-timer-history-breakdown");

    // Selecting a stored timer opens it in Details without touching the
    // new session's clock.
    click_text(&mut app, "Details");
    let focused = app.focused_id.clone();
    click_id(&mut app, &format!("history-task-{email}"));
    assert_eq!(app.selected_id.as_deref(), Some(email.as_str()));
    assert_eq!(app.focused_id, focused);
    assert_eq!(app.name, "Email");
    assert!(selected_events(&app)
        .iter()
        .any(|e| e.cause == Some(EventCause::Switch)));

    click_id(&mut app, &format!("history-row-{session_id}"));
    assert!(!has_id(&app, &format!("session-detail-{session_id}")));
}

#[test]
fn history_is_a_read_only_record() {
    let db = TempDb::new("record");
    let mut app = App::at_path(db.0.clone());
    let _ = app.update(Message::NameChanged("Review".into()));
    paste_notes(&mut app, "queue 7");
    click_text(&mut app, "Start");
    let saved_id = app.selected_id.clone().expect("started timer is selected");
    click_text(&mut app, "End session");

    click_text(&mut app, "History");
    click_text(&mut app, "Details");
    let key = app.history[0].id().to_owned();
    click_id(&mut app, &format!("history-row-{key}"));
    stabilize_visual_timestamps(&mut app);
    // No way to delete or rename from History.
    assert!(!has_text(&app, "Delete"));
    assert!(!has_text(&app, "Current"));
    assert_eq!(
        bounds_for(&app, &format!("history-task-{saved_id}")).height,
        HISTORY_TASK_ROW_HEIGHT
    );

    // Selecting a past timer shows it read-only.
    click_id(&mut app, &format!("history-task-{saved_id}"));
    assert_eq!(app.selected_id.as_deref(), Some(saved_id.as_str()));
    assert!(has_id(&app, "details-record"));
    assert!(
        !has_id(&app, "task-name"),
        "past timer shows an editable name"
    );
    assert_text(&app, "Review");
    assert_text(&app, "queue 7");
    assert!(!app.selected_log.is_empty());
    let _ = app.update(Message::NameChanged("Rewritten".into()));
    paste_notes(&mut app, "Rewritten");
    let stored = engine(&app).task(&saved_id).unwrap().unwrap();
    assert_eq!(
        (stored.name.as_str(), stored.notes.as_str()),
        ("Review", "queue 7")
    );
    stabilize_visual_timestamps(&mut app);
    snapshot(&app, (480.0, 1400.0), "lbx-timer-history");

    // The current session's timers stay editable.
    let current = timer_ids(&app)[0].clone();
    click_id(&mut app, &format!("timer-row-{current}"));
    assert!(has_id(&app, "task-name"));
    assert!(!has_id(&app, "details-record"));
}

#[test]
fn start_pause_resume_end_session_and_reopen() {
    let db = TempDb::new("flow");
    let mut app = App::at_path(db.0.clone());
    assert!(engine(&app).running().is_none());
    assert!(app.history.is_empty());
    assert_text(&app, "00:00:00");
    assert_text(&app, "Start");

    click_text(&mut app, "Start");
    let first_id = app.selected_id.clone().expect("Start selects the timer");
    assert_eq!(state_of(&app, &first_id), TimerState::Running);
    assert_text(&app, "Running");
    assert_text(&app, "Timer 1");

    click_text(&mut app, "Details");
    type_name(&mut app, "Batch review");
    assert_eq!(app.name, "Batch review");
    assert_eq!(
        engine(&app).task(&first_id).unwrap().unwrap().name,
        "Batch review"
    );

    click_text(&mut app, "Pause");
    assert_eq!(state_of(&app, &first_id), TimerState::Paused);
    assert_text(&app, "Paused");
    click_text(&mut app, "Resume");
    assert_eq!(state_of(&app, &first_id), TimerState::Running);

    click_text(&mut app, "End session");
    assert!(engine(&app).running().is_none());
    assert_eq!(app.history.len(), 1);
    assert_eq!(app.history[0].tasks[0].state, TaskState::Completed);
    assert_text(&app, "00:00:00");
    assert_text(&app, "Start");
    let session = engine(&app).session().id.clone();

    drop(app);
    let mut reopened = App::at_path(db.0.clone());
    assert_ne!(engine(&reopened).session().id, session);
    assert_eq!(engine(&reopened).timers().len(), 1);
    assert_eq!(reopened.history.len(), 1);
    assert_eq!(reopened.history[0].tasks[0].id, first_id);
    assert_text(&reopened, "00:00:00");

    click_text(&mut reopened, "Start");
    let second_id = reopened.selected_id.clone().expect("fresh timer");
    assert_ne!(second_id, first_id);
    assert_eq!(reopened.history.len(), 2);
    assert_text(&reopened, "Running");
}

#[test]
fn details_autosave_for_unstarted_running_and_ended_timers() {
    let db = TempDb::new("details");
    let mut app = App::at_path(db.0.clone());
    let id = app
        .selected_id
        .clone()
        .expect("first timer selected at launch");
    // Naming an unstarted timer stores nothing until it starts.
    let _ = app.update(Message::NameChanged("Batch review".into()));
    assert!(engine(&app).history().unwrap().is_empty());
    assert_text(&app, "Batch review");
    let _ = app.update(Message::Start(id.clone()));
    paste_notes(&mut app, "Remember this");
    let _ = app.update(Message::Pause(None));
    assert_eq!(
        selected_events(&app).last().unwrap().kind,
        lbx_timer::EventKind::Pause
    );
    let _ = app.update(Message::Start(id.clone()));
    app.notice = Some("stale notice".into());
    let _ = app.update(Message::EndSession);
    assert!(engine(&app).running().is_none());
    // Ending the session clears Details: it shows the new session's
    // fresh timer, with nothing left over from the ended one.
    let next = timer_ids(&app)[0].clone();
    assert_eq!(app.selected_id.as_deref(), Some(next.as_str()));
    assert_eq!(app.focused_id.as_deref(), Some(next.as_str()));
    assert!(app.name.is_empty() && app.notes.text().is_empty());
    assert!(selected_events(&app).is_empty() && app.selected_log.is_empty());
    assert!(app.notice.is_none() && app.error_message.is_none());

    // The ended timer is part of the record: viewable, no longer editable.
    let _ = app.update(Message::SelectTask(id.clone()));
    assert_eq!(app.name, "Batch review");
    assert_eq!(app.notes.text(), "Remember this");
    assert_eq!(
        selected_events(&app).last().unwrap().cause,
        Some(EventCause::EndSession)
    );
    let _ = app.update(Message::NameChanged("Renamed after end".into()));
    assert_eq!(app.name, "Batch review");
    drop(app);
    let data = AppData::open(&db.0).unwrap();
    assert_eq!(data.task(&id).unwrap().unwrap().name, "Batch review");
}

#[test]
fn notes_keep_blank_lines_when_a_session_is_reopened_and_resumed() {
    let db = TempDb::new("multiline-notes");
    let mut app = App::at_path(db.0.clone());
    click_text(&mut app, "Details");
    let messages = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), TALL, app.view());
        ui.click(iced_test::selector::id("task-notes")).unwrap();
        let enter = iced::keyboard::key::Named::Enter;
        let _ = ui.typewrite("First line");
        let _ = ui.tap_key(enter);
        let _ = ui.tap_key(enter);
        let _ = ui.typewrite("Second line");
        let _ = ui.tap_key(enter);
        ui.into_messages().collect::<Vec<_>>()
    };
    deliver(&mut app, messages);
    let expected = "First line\n\nSecond line\n";
    assert_eq!(app.notes.text(), expected);

    click_text(&mut app, "Start");
    let id = app.selected_id.clone().unwrap();
    let session = engine(&app).session().id.clone();
    click_text(&mut app, "End session");
    drop(app);

    let mut app = App::at_path(db.0.clone());
    assert_eq!(engine(&app).task(&id).unwrap().unwrap().notes, expected);
    click_text(&mut app, "History");
    click_id(&mut app, &format!("history-row-{session}"));
    click_id(&mut app, &format!("resume-session-{session}"));
    assert_eq!(app.notes.text(), expected);
    assert_eq!(app.notes.line_count(), 4);
}

/// Click the Name field and type, all in one simulator session so the
/// field keeps its focus and selection between the steps.
fn click_name_and_type(app: &mut App, clicks: usize, typed: &str) -> Option<String> {
    let messages = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), TALL, app.view());
        for click in 0..clicks {
            if click > 0 {
                // Slower than iced's 300 ms double-click window, like a
                // person clicking again to place the cursor.
                std::thread::sleep(Duration::from_millis(350));
            }
            ui.click(iced_test::selector::id("task-name"))
                .expect("name field present");
        }
        let _ = ui.typewrite(typed);
        ui.into_messages().collect::<Vec<_>>()
    };
    let last = messages.iter().rev().find_map(|message| match message {
        Message::NameChanged(value) => Some(value.clone()),
        _ => None,
    });
    deliver(app, messages);
    last
}

#[test]
fn name_field_shows_the_default_name_and_selects_a_custom_name_on_focus() {
    let db = TempDb::new("name");
    let mut app = App::at_path(db.0.clone());
    click_text(&mut app, "Details");
    // Unnamed: the field is empty and shows the same "Timer 1" as the
    // clock card; typing starts from a clear field.
    assert!(app.name.is_empty());
    assert_eq!(app.default_name(), "Timer 1");
    assert_eq!(
        click_name_and_type(&mut app, 1, "Review").as_deref(),
        Some("Review")
    );
    assert_text(&app, "Review");

    // Named: the click that focuses the field selects the whole name, so
    // typing replaces it.
    assert_eq!(
        click_name_and_type(&mut app, 1, "QA").as_deref(),
        Some("QA")
    );
    assert_eq!(app.name, "QA");

    // A second click places the cursor instead, so the name can be
    // edited in place (here: at the end of the short name).
    assert_eq!(
        click_name_and_type(&mut app, 2, " pass").as_deref(),
        Some("QA pass")
    );
    assert_eq!(app.name, "QA pass");

    // Clearing the name brings the default back everywhere.
    let _ = app.update(Message::NameChanged(String::new()));
    assert_eq!(app.default_name(), "Timer 1");
    assert_text(&app, "Timer 1");
    click_text(&mut app, "+ Add timer");
    let second = timer_ids(&app)[1].clone();
    click_id(&mut app, &format!("timer-row-{second}"));
    assert_eq!(app.default_name(), "Timer 2");
}

#[test]
fn wide_windows_use_two_centered_panes() {
    let db = TempDb::new("wide");
    let (_, _) = seed_linked_session(&db.0);
    let mut app = App::at_path(db.0.clone());
    let wide = (1280.0, 800.0);
    // Details and History are open beside the timers; no disclosures.
    assert!(has_id_at(&app, "wide-layout", wide));
    assert!(has_id_at(&app, "details-panel", wide));
    assert!(has_id_at(&app, "history-panel", wide));
    assert!(!has_id_at(&app, "details-disclosure", wide));
    let card = bounds_at(&app, "active-panel", wide);
    let details = bounds_at(&app, "details-panel", wide);
    let history = bounds_at(&app, "history-panel", wide);
    assert!(
        details.x >= card.x + card.width,
        "details not beside the timer"
    );
    assert!(
        details.width >= 440.0,
        "details pane too narrow: {details:?}"
    );
    assert!(history.y > details.y);
    for id in ["active-panel", "details-panel", "history-panel"] {
        let bounds = bounds_at(&app, id, wide);
        assert!(
            bounds.x + bounds.width <= wide.0,
            "{id} overflows: {bounds:?}"
        );
        assert!(
            bounds.y + bounds.height <= wide.1,
            "{id} is cut off: {bounds:?}"
        );
    }
    // Snapshot before anything runs on the real clock, so it is stable.
    snapshot(&app, wide, "lbx-timer-wide");

    // History stays live in the wide layout although its narrow-layout
    // disclosure is collapsed.
    assert!(!app.history_expanded);
    let id = timer_ids(&app)[0].clone();
    let _ = app.update(Message::Start(id.clone()));
    std::thread::sleep(Duration::from_millis(1_100));
    let _ = app.update(Message::Tick);
    let live = engine(&app).timer(&id).unwrap().elapsed_ms;
    let current = app
        .history
        .iter()
        .find(|summary| summary.id() == engine(&app).session().id)
        .expect("current session in history");
    assert_eq!(current.total_ms(), live, "history lags the running timer");
    let _ = app.update(Message::Pause(None));

    // Very wide windows center the content instead of stretching it.
    let huge = (2400.0, 900.0);
    let card = bounds_at(&app, "active-panel", huge);
    let details = bounds_at(&app, "details-panel", huge);
    let left_margin = card.x;
    let right_margin = huge.0 - (details.x + details.width);
    assert!((left_margin - right_margin).abs() <= 2.0, "not centered");
    assert!(left_margin > 500.0, "content stretched: {card:?}");

    // The timers keep working in the wide layout.
    let id = timer_ids(&app)[0].clone();
    let messages = {
        let mut ui = iced_test::Simulator::with_size(Default::default(), wide, app.view());
        ui.click(iced_test::selector::id(format!("timer-toggle-{id}")))
            .expect("toggle in wide layout");
        ui.into_messages().collect::<Vec<_>>()
    };
    deliver(&mut app, messages);
    assert_eq!(state_of(&app, &id), TimerState::Running);
}

#[test]
fn narrow_windows_fill_the_width_up_to_the_column_limit() {
    let db = TempDb::new("narrow");
    let app = App::at_path(db.0.clone());
    let default_card = bounds_at(&app, "active-panel", SIZE);
    let medium = bounds_at(&app, "active-panel", (760.0, 720.0));
    assert!(medium.width > default_card.width, "column did not grow");
    assert_eq!(medium.width, NARROW_MAX_WIDTH);
    assert!(
        (medium.x - (760.0 - medium.width) / 2.0).abs() <= 1.0,
        "not centered"
    );
    assert!(has_id_at(&app, "details-disclosure", (760.0, 720.0)));
}

#[test]
fn row_buttons_show_their_action_without_hovering() {
    let db = TempDb::new("icons");
    let mut app = App::at_path(db.0.clone());
    click_text(&mut app, "+ Add timer");
    let ids = timer_ids(&app);
    let _ = app.update(Message::Start(ids[0].clone()));
    let _ = app.update(Message::Start(ids[1].clone()));
    let toggle = bounds_for(&app, &format!("timer-toggle-{}", ids[0]));
    assert_eq!(toggle.height, TIMER_ROW_HEIGHT);
    assert!(toggle.width > TIMER_ROW_HEIGHT, "action label needs room");

    let mut ui = iced_test::Simulator::with_size(Default::default(), SIZE, app.view());
    let label = ui
        .find("Resume")
        .expect("paused row action is visible without hovering")
        .bounds();
    assert!(label.x >= toggle.x && label.x + label.width <= toggle.x + toggle.width);
    assert!(label.y >= toggle.y && label.y + label.height <= toggle.y + toggle.height);
    ui.click(iced_test::selector::id(format!("timer-toggle-{}", ids[0])))
        .unwrap();
    assert!(matches!(
        ui.into_messages().next(),
        Some(Message::Start(id)) if id == ids[0]
    ));
    snapshot(&app, SIZE, "lbx-timer-row-actions");
}

#[test]
fn resumed_timer_set_shows_combined_total_without_moving_rows_or_double_counting_history() {
    let db = TempDb::new("combined-session-total");
    let (source, _) = seed_linked_session(&db.0);
    let mut app = App::at_path(db.0.clone());
    let fresh_header = bounds_for(&app, "session-total");
    let fresh_list_y = bounds_for(&app, "timers-scroll").y;
    assert!(!has_text(&app, "Across sessions"));
    click_text(&mut app, "History");
    click_id(&mut app, &format!("history-row-{source}"));
    click_id(&mut app, &format!("resume-session-{source}"));
    click_text(&mut app, "History");
    assert_text(&app, "This session");
    assert_text(&app, "Across sessions");
    assert_text(&app, "00:11:00");
    assert_eq!(bounds_for(&app, "session-total"), fresh_header);
    assert_eq!(bounds_for(&app, "timers-scroll").y, fresh_list_y);
    click_text(&mut app, "+ Add timer");
    for id in [
        "session-total-across-sessions",
        "add-timer",
        "history-disclosure",
    ] {
        let bounds = bounds_for(&app, id);
        assert!(bounds.x >= 0.0 && bounds.x + bounds.width <= SIZE.0);
        assert!(
            bounds.y >= 0.0 && bounds.y + bounds.height <= SIZE.1,
            "{id}: {bounds:?}"
        );
    }
    for id in timer_ids(&app) {
        let bounds = bounds_for(&app, &format!("timer-row-{id}"));
        assert!(bounds.y + bounds.height <= SIZE.1);
    }
    snapshot(&app, SIZE, "lbx-timer-combined-session-total");

    // Inject a minute on the continued timer and thirty seconds on the new
    // timer. Both contribute to the combined total; only new time is current.
    let ids = timer_ids(&app);
    let (now, mono) = app.now_and_mono();
    let timer_engine = app.engine.as_mut().unwrap();
    timer_engine.start(&ids[0], now, mono).unwrap();
    // Touch the other continuations so all four timers belong to the saved
    // session, including those with no additional time in this session.
    for id in &ids[1..3] {
        timer_engine
            .start(id, now + chrono::Duration::minutes(1), mono + 60_000)
            .unwrap();
    }
    timer_engine
        .start(&ids[3], now + chrono::Duration::minutes(1), mono + 60_000)
        .unwrap();
    timer_engine
        .pause(now + chrono::Duration::seconds(90), mono + 90_000)
        .unwrap();
    app.monotonic_start -= Duration::from_secs(90);
    app.refresh_history();
    assert_text(&app, "00:01:30");
    assert_text(&app, "00:12:30");
    assert_eq!(bounds_for(&app, "session-total"), fresh_header);

    // Continue the result again: its earlier eleven minutes must count once.
    click_text(&mut app, "End session");
    assert!(!has_text(&app, "Across sessions"));
    assert_eq!(bounds_for(&app, "timers-scroll").y, fresh_list_y);
    let newer = app
        .history
        .iter()
        .find(|summary| summary.id() != source)
        .unwrap()
        .id()
        .to_owned();
    click_text(&mut app, "History");
    click_id(&mut app, &format!("history-row-{newer}"));
    click_id(&mut app, &format!("resume-session-{newer}"));
    assert_text(&app, "00:12:30");
    assert_eq!(engine(&app).session().total_ms(), 0);
}

#[test]
fn details_moves_a_history_timer_into_a_new_session_after_confirmation() {
    let db = TempDb::new("move-timer-details");
    let (source, [moved, ..]) = seed_linked_session(&db.0);
    let mut app = App::at_path(db.0.clone());
    let action = "Move timer to its own session";
    let clock = bounds_for(&app, "active-panel");

    click_text(&mut app, "Details");
    click_text(&mut app, "History");
    click_id(&mut app, &format!("history-row-{source}"));
    click_id(&mut app, &format!("history-task-{moved}"));
    click_text(&mut app, action);
    click_text(&mut app, "Cancel");
    assert_eq!(
        engine(&app).task(&moved).unwrap().unwrap().session_id,
        source
    );

    click_text(&mut app, action);
    click_text(&mut app, "Move timer");
    let destination = engine(&app).task(&moved).unwrap().unwrap().session_id;
    assert_ne!(destination, source);
    assert_eq!(app.history_session(&destination).unwrap().tasks.len(), 1);
    assert_eq!(app.history_session(&source).unwrap().tasks.len(), 2);
    assert_eq!(app.selected_id.as_deref(), Some(moved.as_str()));
    assert!(!has_text(&app, action));
    assert_eq!(bounds_for(&app, "active-panel"), clock);
}

#[test]
fn resuming_a_session_continues_its_timers_and_links_the_sessions() {
    let db = TempDb::new("load");
    let (source, [review, ..]) = seed_linked_session(&db.0);
    let mut app = App::at_path(db.0.clone());
    click_text(&mut app, "History");
    click_id(&mut app, &format!("history-row-{source}"));
    assert!(has_id(&app, &format!("resume-session-{source}")));
    click_id(&mut app, &format!("resume-session-{source}"));
    assert!(
        app.pending_resume.is_none(),
        "asked although nothing was recorded"
    );

    // The placeholder timer was replaced by the three loaded timers.
    let labels: Vec<String> = engine(&app).timers().iter().map(|t| t.label()).collect();
    assert_eq!(labels, ["Review", "Email", "Timer 3"]);
    assert!(engine(&app).timers().iter().all(|t| t.is_continued()));
    let first = timer_ids(&app)[0].clone();
    assert_eq!(app.focused_id.as_deref(), Some(first.as_str()));
    assert_eq!(app.name, "Review");

    assert_text(&app, "Idle · This session 00:00:00");
    assert_text(&app, "00:07:00");
    assert_text(&app, "0.18 h");
    assert_text(&app, "00:07:00 total · 0.12 h");
    assert_text(&app, "00:03:00 total · 0.05 h");
    assert_text(&app, "00:00:00");
    click_text(&mut app, "Details");
    assert_eq!(
        app.selected_totals().as_deref(),
        Some("This session 00:00:00 · 00:07:00 in total across 1 session")
    );
    snapshot(&app, (480.0, 1200.0), "lbx-timer-resumed");

    click_id(&mut app, &format!("timer-toggle-{first}"));
    assert_eq!(state_of(&app, &first), TimerState::Running);
    assert!(app.selected_log.first().is_some_and(|entry| entry
        .text
        .starts_with("Started “Review” — continues “Review”")));
    click_text(&mut app, "End session");

    // History links the two sessions in both directions.
    let newer = app
        .history
        .iter()
        .find(|s| s.id() != source)
        .expect("new session stored")
        .clone();
    assert_eq!(newer.continues_sessions, vec![source.clone()]);
    let tag = app.link_tag(&newer).expect("continuation tag");
    assert!(tag.starts_with("continues "), "{tag}");
    assert_text(&app, &format!("{tag} · 1 timer ▾"));
    let older = app.history.iter().find(|s| s.id() == source).unwrap();
    assert_eq!(app.link_tag(older).as_deref(), Some("continued later"));

    // Following the link from the newer session expands the older one.
    let _ = app.update(Message::ToggleSession(source.clone()));
    assert!(!app.expanded_sessions.contains(&source));
    click_id(&mut app, &format!("history-row-{}", newer.id()));
    let continues = app
        .history
        .iter()
        .find(|s| s.id() == source)
        .map(|s| format!("Continues {}", date_time(s.session.started_at)))
        .unwrap();
    click_text(&mut app, &continues);
    assert!(app.expanded_sessions.contains(&source));

    // The original's history row shows the running total of its work.
    let review_series = engine(&app).task(&review).unwrap().unwrap().series_id;
    assert!(app.series_totals[&review_series].sessions == 2);
}

#[test]
fn resuming_while_the_session_has_time_asks_how() {
    let db = TempDb::new("load-ask");
    let (source, _) = seed_linked_session(&db.0);
    let mut app = App::at_path(db.0.clone());
    click_text(&mut app, "Start");
    let current = engine(&app).session().id.clone();
    click_text(&mut app, "History");
    click_id(&mut app, &format!("history-row-{source}"));

    click_id(&mut app, &format!("resume-session-{source}"));
    assert_eq!(app.pending_resume.as_deref(), Some(source.as_str()));
    assert_text(&app, "Resume this session?");
    stabilize_visual_timestamps(&mut app);
    snapshot(&app, (480.0, 1000.0), "lbx-timer-resume-confirmation");
    click_id(&mut app, "resume-cancel");
    assert!(app.pending_resume.is_none());
    assert_eq!(engine(&app).timers().len(), 1, "cancel changed the timers");

    click_id(&mut app, &format!("resume-session-{source}"));
    click_id(&mut app, "resume-add");
    assert_eq!(engine(&app).session().id, current);
    assert_eq!(engine(&app).timers().len(), 4);
    assert!(
        engine(&app).running().is_some(),
        "adding paused the running timer"
    );

    click_id(&mut app, &format!("resume-session-{source}"));
    click_id(&mut app, "resume-add");
    assert!(
        app.error_message.is_some(),
        "duplicate load was not reported"
    );
    assert_eq!(engine(&app).timers().len(), 4);

    click_id(&mut app, &format!("resume-session-{source}"));
    click_id(&mut app, "resume-end-first");
    assert_ne!(engine(&app).session().id, current);
    assert_eq!(engine(&app).timers().len(), 3);
    assert!(engine(&app).running().is_none());
    assert!(app
        .history
        .iter()
        .any(|s| s.id() == current && s.session.ended_at.is_some()));
    assert!(app.error_message.is_none());
}
