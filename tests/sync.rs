use chrono::{TimeZone, Utc};
use lbx_timer::storage::{PortableHistory, SyncBinding};
use lbx_timer::verification::{VerificationResult, VerificationState};
use lbx_timer::{
    AppData, HandoffTimerState, PortableHandoff, PortableHandoffTimer, SyncCommand, SyncError,
    SyncWorkspace, TimerEngine,
};
use std::path::PathBuf;
use uuid::Uuid;

struct Database(PathBuf);

impl Database {
    fn new(label: &str) -> Self {
        Self(std::env::temp_dir().join(format!("lbx-sync-{label}-{}.sqlite", Uuid::new_v4())))
    }

    fn open(&self) -> AppData {
        AppData::open(&self.0).unwrap()
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        for suffix in ["", ".lock", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

fn at(ms: i64) -> chrono::DateTime<Utc> {
    Utc.timestamp_millis_opt(ms).single().unwrap()
}

#[test]
fn sync_database_destination_is_immutable_and_detectable() {
    let db = Database::new("binding");
    let binding = SyncBinding {
        server_url: "https://sync.example.test".into(),
        workspace_id: "workspace-a".into(),
        account_id: "account-a".into(),
        host_id: "host-a".into(),
    };
    let mut data = db.open();
    data.bind_sync_destination(&binding).unwrap();
    data.bind_sync_destination(&binding).unwrap();
    assert_eq!(data.sync_destination().unwrap(), Some(binding.clone()));
    assert!(data.has_sync_state().unwrap());

    let mut public_route_binding = binding.clone();
    public_route_binding.account_id.clear();
    data.bind_sync_destination(&public_route_binding)
        .expect("legacy account IDs must not block the URL-only client");
    assert_eq!(
        data.sync_destination().unwrap(),
        Some(binding.clone()),
        "reopening an old database must preserve its legacy column and host ID"
    );

    let mut changed = binding.clone();
    changed.workspace_id = "workspace-b".into();
    assert!(data.bind_sync_destination(&changed).is_err());
    assert_eq!(data.sync_destination().unwrap(), Some(binding));
}

fn one_session(
    label: &str,
    name: &str,
    notes: &str,
    duration_ms: i64,
) -> (Database, PortableHistory) {
    let db = Database::new(label);
    {
        let mut engine = TimerEngine::boot(db.open(), at(0), 0).unwrap();
        let timer = engine.timers()[0].id.clone();
        engine.start(&timer, at(0), 0).unwrap();
        engine.update_name_notes(&timer, name, notes).unwrap();
        engine.tick(at(duration_ms), duration_ms as u64).unwrap();
        engine
            .end_session(at(duration_ms), duration_ms as u64)
            .unwrap();
    }
    let history = db.open().export_history().unwrap();
    (db, history)
}

#[test]
fn pristine_placeholder_requires_the_exact_fresh_timer_shape() {
    let db = Database::new("pristine-placeholder-shape");
    let mut engine = TimerEngine::boot_synced(db.open(), at(0), 0).unwrap();
    let handoff = engine.pause_for_handoff(at(0), 0).unwrap();

    assert!(handoff.is_pristine_placeholder());
    assert_eq!(handoff.timers[0].position, 1);
    assert_eq!(handoff.timers[0].id, handoff.timers[0].series_id);
    assert!(handoff.timers[0].created_at.is_none());
    assert!(handoff.timers[0].updated_at.is_none());

    let mut whitespace_name = handoff.clone();
    whitespace_name.timers[0].name = " ".into();
    assert!(!whitespace_name.is_pristine_placeholder());

    let mut whitespace_notes = handoff.clone();
    whitespace_notes.timers[0].notes = "\t".into();
    assert!(!whitespace_notes.is_pristine_placeholder());

    let mut nondefault_position = handoff.clone();
    nondefault_position.timers[0].position = 2;
    assert!(!nondefault_position.is_pristine_placeholder());

    let mut linked = handoff;
    linked.timers[0].continues_task_id = Some("prior-session-timer".into());
    assert!(!linked.is_pristine_placeholder());
}

#[test]
fn history_merge_uses_stable_event_identity_and_is_idempotent() {
    let (host_a, _) = one_session("a", "Review =1", "line one\nline two", 7_000);
    let (_, host_b_history) = one_session("b", "Email", "queue 12", 11_000);

    let mut local = host_a.open();
    local.merge_history(&host_b_history).unwrap();
    local.merge_history(&host_b_history).unwrap();

    let history = local.session_summaries().unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history.iter().map(|s| s.tasks.len()).sum::<usize>(), 2);
    assert_eq!(history.iter().map(|s| s.total_ms()).sum::<i64>(), 18_000);
    let events = history
        .iter()
        .flat_map(|session| local.session_events(&session.session.id).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 4);
    assert_eq!(
        events
            .iter()
            .map(|event| event.sync_id.as_str())
            .collect::<std::collections::HashSet<_>>()
            .len(),
        4
    );
    assert_eq!(local.events(&history[0].tasks[0].id).unwrap().len(), 2);
    assert!(history
        .iter()
        .flat_map(|session| session.tasks.iter())
        .any(|task| task.name == "Review =1" && task.notes == "line one\nline two"));
}

#[test]
fn portable_history_keeps_raw_time_and_adjusted_verification_on_merge() {
    let db_a = Database::new("verification-a");
    let task_id;
    {
        let mut engine = TimerEngine::boot(db_a.open(), at(0), 0).unwrap();
        task_id = engine.timers()[0].id.clone();
        engine.start(&task_id, at(0), 0).unwrap();
        engine
            .mark_time_unverified(None, "Controlled test interval.", at(0), 0)
            .unwrap();
        engine.tick(at(5_000), 5_000).unwrap();
        engine.end_session(at(5_000), 5_000).unwrap();
        let interval = engine.time_verifications().unwrap().remove(0);
        engine
            .save_verification_results(&[VerificationResult {
                id: interval.id,
                ended_at: at(5_000),
                state: VerificationState::Adjusted,
                evidence: "Controlled exclusion".into(),
                excluded_ranges: vec![(at(1_000), at(2_000))],
            }])
            .unwrap();
    }
    let history = db_a.open().export_history().unwrap();
    assert_eq!(history.tasks[0].elapsed_ms, 5_000, "raw local time travels");
    assert_eq!(history.verifications.len(), 1);
    assert_eq!(history.verifications[0].excluded_ms, 1_000);
    let sync_id = history.verifications[0].sync_id.clone();

    let db_b = Database::new("verification-b");
    let mut local = db_b.open();
    local.merge_history(&history).unwrap();
    local.merge_history(&history).unwrap();
    let merged = local.export_history().unwrap();
    assert_eq!(merged.tasks[0].elapsed_ms, 5_000);
    assert_eq!(merged.verifications[0].sync_id, sync_id);
    assert_eq!(merged.verifications[0].excluded_ms, 1_000);
    assert_eq!(local.task(&task_id).unwrap().unwrap().elapsed_ms, 4_000);
}

#[test]
fn divergent_record_with_same_stable_identity_is_rejected_without_partial_merge() {
    let (host_a, _) = one_session("same", "Review", "original", 7_000);
    let mut divergent = host_a.open().export_history().unwrap();
    divergent.sessions[0].started_at += chrono::Duration::seconds(1);

    let mut local = host_a.open();
    let before = local.session_summaries().unwrap().len();
    assert!(local.merge_history(&divergent).is_err());
    assert_eq!(local.session_summaries().unwrap().len(), before);
}

#[test]
fn sync_close_pauses_all_running_timers_and_restores_the_same_session() {
    let db = Database::new("handoff");
    let session_id;
    let first;
    let second;
    {
        let mut engine = TimerEngine::boot(db.open(), at(0), 0).unwrap();
        session_id = engine.session().id.clone();
        first = engine.timers()[0].id.clone();
        second = engine.add_timer().unwrap();
        engine.set_parallel(true).unwrap();
        engine.start(&first, at(0), 0).unwrap();
        engine.start(&second, at(1_000), 1_000).unwrap();
        engine.pause_for_handoff(at(5_000), 5_000).unwrap();
        assert!(engine.running_timers().next().is_none());
        assert_eq!(engine.session().id, session_id);
        assert!(engine
            .timers()
            .iter()
            .all(|timer| timer.state == lbx_timer::TimerState::Paused));
    }

    let local = db.open();
    let stored = local.session(&session_id).unwrap().unwrap();
    assert_eq!(
        stored.ended_at, None,
        "sync close must leave the session open"
    );
    drop(local);

    let restored = TimerEngine::boot_synced(db.open(), at(50_000), 0).unwrap();
    assert_eq!(restored.session().id, session_id);
    assert_eq!(restored.timers().len(), 2);
    assert_eq!(restored.timers()[0].id, first);
    assert_eq!(restored.timers()[1].id, second);
    assert_eq!(restored.timers()[0].elapsed_ms, 5_000);
    assert_eq!(restored.timers()[1].elapsed_ms, 4_000);
    assert!(restored.running_timers().next().is_none());
}

#[test]
fn claimed_remote_handoff_materializes_on_second_host_with_unstarted_details() {
    let source = Database::new("source-handoff");
    let handoff;
    let session_id;
    let first;
    let second;
    {
        let mut engine = TimerEngine::boot(source.open(), at(0), 0).unwrap();
        session_id = engine.session().id.clone();
        first = engine.timers()[0].id.clone();
        second = engine.add_timer().unwrap();
        engine
            .update_name_notes(&first, "Review", "preserved note")
            .unwrap();
        engine
            .update_name_notes(&second, "Draft", "not started yet")
            .unwrap();
        engine.start(&first, at(0), 0).unwrap();
        engine.tick(at(8_000), 8_000).unwrap();
        handoff = engine.pause_for_handoff(at(8_000), 8_000).unwrap();
    }

    let destination = Database::new("destination-handoff");
    let mut restored = TimerEngine::boot_synced(destination.open(), at(50_000), 0).unwrap();
    let mut claimed = handoff.clone();
    claimed.revision = 3;
    claimed.generation = 2;
    restored.restore_handoff(&claimed, at(50_000), 0).unwrap();

    assert_eq!(restored.session().id, session_id);
    assert_eq!(restored.timers()[0].id, first);
    assert_eq!(restored.timers()[0].elapsed_ms, 8_000);
    assert_eq!(restored.timers()[0].state, lbx_timer::TimerState::Paused);
    assert_eq!(restored.timers()[1].id, second);
    assert_eq!(restored.timers()[1].name, "Draft");
    assert_eq!(restored.timers()[1].notes, "not started yet");
    assert_eq!(restored.timers()[1].state, lbx_timer::TimerState::Unstarted);
    assert_eq!(restored.events(&first).unwrap().len(), 2);

    restored.start(&first, at(50_000), 0).unwrap();
    restored.tick(at(55_000), 5_000).unwrap();
    restored.pause(at(55_000), 5_000).unwrap();
    assert_eq!(restored.timer(&first).unwrap().elapsed_ms, 13_000);
}

#[test]
fn progressed_b_handoff_replaces_a_existing_open_session_rows() {
    let host_a = Database::new("progress-roundtrip-a");
    let handoff;
    let session_id;
    let timer_id;
    {
        let mut engine = TimerEngine::boot(host_a.open(), at(0), 0).unwrap();
        session_id = engine.session().id.clone();
        timer_id = engine.timers()[0].id.clone();
        engine.start(&timer_id, at(0), 0).unwrap();
        engine.tick(at(5_000), 5_000).unwrap();
        handoff = engine.pause_for_handoff(at(5_000), 5_000).unwrap();
        engine.mark_handoff_released(&session_id, 2, 1).unwrap();
    }

    let host_b = Database::new("progress-roundtrip-b");
    let progressed;
    {
        let mut engine = TimerEngine::boot_synced(host_b.open(), at(50_000), 0).unwrap();
        let mut claimed = handoff.clone();
        claimed.revision = 3;
        claimed.generation = 2;
        engine.restore_handoff(&claimed, at(50_000), 0).unwrap();
        engine
            .update_name_notes(&timer_id, "Updated on B", "B note")
            .unwrap();
        engine.start(&timer_id, at(50_000), 0).unwrap();
        engine.tick(at(57_000), 7_000).unwrap();
        progressed = engine.pause_for_handoff(at(57_000), 7_000).unwrap();
    }
    let mut progressed = progressed;
    progressed.revision = 4;
    progressed.generation = 3;

    let mut returned = TimerEngine::boot_synced(host_a.open(), at(60_000), 0).unwrap();
    returned
        .restore_handoff(&progressed, at(60_000), 0)
        .unwrap();
    assert_eq!(returned.session().id, session_id);
    assert_eq!(returned.timer(&timer_id).unwrap().elapsed_ms, 12_000);
    assert_eq!(returned.timer(&timer_id).unwrap().name, "Updated on B");
    assert_eq!(returned.events(&timer_id).unwrap().len(), 4);
}

#[test]
fn closed_remote_handoff_reconciles_the_same_open_local_session() {
    let host_a = Database::new("close-roundtrip-a");
    let session_id;
    let timer_id;
    {
        let mut engine = TimerEngine::boot(host_a.open(), at(0), 0).unwrap();
        session_id = engine.session().id.clone();
        timer_id = engine.timers()[0].id.clone();
        engine.start(&timer_id, at(0), 0).unwrap();
        engine.tick(at(5_000), 5_000).unwrap();
        let handoff = engine.pause_for_handoff(at(5_000), 5_000).unwrap();
        engine.mark_handoff_released(&session_id, 2, 1).unwrap();
        assert_eq!(handoff.session_id, session_id);
    }

    let host_b = Database::new("close-roundtrip-b");
    let closed_history;
    {
        let mut engine = TimerEngine::boot_synced(host_b.open(), at(50_000), 0).unwrap();
        let mut handoff = host_a.open().local_handoff().unwrap().unwrap().0;
        handoff.revision = 3;
        handoff.generation = 2;
        engine.restore_handoff(&handoff, at(50_000), 0).unwrap();
        engine.start(&timer_id, at(50_000), 0).unwrap();
        engine.tick(at(60_000), 10_000).unwrap();
        engine.end_session(at(60_000), 10_000).unwrap();
        closed_history = engine.export_history().unwrap();
    }

    let mut returned = TimerEngine::boot_synced(host_a.open(), at(70_000), 0).unwrap();
    returned.merge_synced_history(&closed_history, 4).unwrap();
    assert_ne!(returned.session().id, session_id);
    let completed = returned
        .session_history()
        .unwrap()
        .into_iter()
        .find(|session| session.id() == session_id)
        .unwrap();
    assert!(completed.session.ended_at.is_some());
    assert_eq!(completed.tasks[0].elapsed_ms, 15_000);
    assert_eq!(returned.events(&timer_id).unwrap().len(), 4);
}

#[test]
fn handoff_rejects_a_different_verification_with_the_same_sync_identity() {
    let source = Database::new("verification-handoff-source");
    let handoff;
    {
        let mut engine = TimerEngine::boot(source.open(), at(0), 0).unwrap();
        let timer = engine.timers()[0].id.clone();
        engine.start(&timer, at(0), 0).unwrap();
        engine
            .mark_time_unverified(None, "controlled interval", at(0), 0)
            .unwrap();
        engine.tick(at(5_000), 5_000).unwrap();
        handoff = engine.pause_for_handoff(at(5_000), 5_000).unwrap();
    }
    assert_eq!(handoff.verifications.len(), 1);

    let destination = Database::new("verification-handoff-destination");
    {
        let mut engine = TimerEngine::boot_synced(destination.open(), at(10_000), 0).unwrap();
        engine.restore_handoff(&handoff, at(10_000), 0).unwrap();
    }
    let conn = rusqlite::Connection::open(&destination.0).unwrap();
    conn.execute(
        "UPDATE time_verifications SET evidence = 'tampered' WHERE sync_id = ?1",
        [&handoff.verifications[0].sync_id],
    )
    .unwrap();
    drop(conn);

    assert!(destination.open().apply_handoff(&handoff).is_err());
}

#[test]
fn handoff_rejects_a_different_event_with_the_same_sync_identity() {
    let source = Database::new("event-handoff-source");
    let handoff;
    {
        let mut engine = TimerEngine::boot(source.open(), at(0), 0).unwrap();
        let timer = engine.timers()[0].id.clone();
        engine.start(&timer, at(0), 0).unwrap();
        engine.tick(at(5_000), 5_000).unwrap();
        handoff = engine.pause_for_handoff(at(5_000), 5_000).unwrap();
    }

    let destination = Database::new("event-handoff-destination");
    {
        let mut engine = TimerEngine::boot_synced(destination.open(), at(10_000), 0).unwrap();
        engine.restore_handoff(&handoff, at(10_000), 0).unwrap();
    }
    let conn = rusqlite::Connection::open(&destination.0).unwrap();
    conn.execute(
        "UPDATE events SET details = 'tampered' WHERE sync_id = ?1",
        [&handoff.events[0].sync_id],
    )
    .unwrap();
    drop(conn);

    assert!(destination.open().apply_handoff(&handoff).is_err());
}

fn paused_handoff() -> PortableHandoff {
    PortableHandoff {
        format_version: 1,
        revision: 1,
        generation: 1,
        session_id: "session-a".into(),
        started_at: at(0),
        parallel: false,
        persisted: true,
        timers: vec![PortableHandoffTimer {
            id: "timer-a".into(),
            position: 1,
            created_at: Some(at(0)),
            updated_at: Some(at(5_000)),
            completed_at: None,
            name: "Review".into(),
            notes: "ready".into(),
            state: HandoffTimerState::Paused,
            elapsed_ms: 5_000,
            raw_elapsed_ms: 5_000,
            excluded_ms: 0,
            series_id: "series-a".into(),
            continues_task_id: None,
            prior_total_ms: 0,
            prior_sessions: 0,
        }],
        events: Vec::new(),
        verifications: Vec::new(),
    }
}

#[test]
fn workspace_claim_pause_and_stale_control_are_revisioned_and_idempotent() {
    let mut workspace = SyncWorkspace::empty("private-workspace");
    let claim = SyncCommand::Claim {
        expected_revision: 0,
        host_id: "host-a".into(),
        operation_id: "claim-a".into(),
    };
    let reply = workspace.apply(&claim).unwrap();
    assert_eq!((reply.revision, reply.generation), (1, 1));
    assert_eq!(reply.owner_host_id.as_deref(), Some("host-a"));
    assert!(workspace.apply(&claim).unwrap().deduplicated);
    assert_eq!(
        workspace.revision, 1,
        "lost-reply retry must not advance twice"
    );

    assert_eq!(
        workspace.apply(&SyncCommand::Claim {
            expected_revision: 1,
            host_id: "host-b".into(),
            operation_id: "claim-b-too-early".into(),
        }),
        Err(SyncError::AlreadyOwned)
    );

    let pause = SyncCommand::Pause {
        expected_revision: 1,
        host_id: "host-a".into(),
        generation: 1,
        operation_id: "pause-a".into(),
        handoff: paused_handoff(),
        history: PortableHistory {
            format_version: 1,
            sessions: Vec::new(),
            tasks: Vec::new(),
            events: Vec::new(),
            verifications: Vec::new(),
        },
    };
    let reply = workspace.apply(&pause).unwrap();
    assert_eq!((reply.revision, reply.generation), (2, 1));
    assert_eq!(reply.owner_host_id, None);
    assert_eq!(
        workspace.active_session.as_ref().unwrap().session_id,
        "session-a"
    );
    assert!(workspace.apply(&pause).unwrap().deduplicated);

    let claim_b = workspace
        .apply(&SyncCommand::Claim {
            expected_revision: 2,
            host_id: "host-b".into(),
            operation_id: "claim-b".into(),
        })
        .unwrap();
    assert_eq!((claim_b.revision, claim_b.generation), (3, 2));
    assert_eq!(claim_b.owner_host_id.as_deref(), Some("host-b"));
    assert_eq!(
        workspace.apply(&SyncCommand::Pause {
            expected_revision: 3,
            host_id: "host-a".into(),
            generation: 1,
            operation_id: "stale-a-pause".into(),
            handoff: paused_handoff(),
            history: workspace.history.clone(),
        }),
        Err(SyncError::NotOwner)
    );
}

#[test]
fn claim_advances_the_persisted_handoff_revision_and_generation() {
    let mut workspace = SyncWorkspace::empty("workspace-a");
    workspace.revision = 4;
    workspace.generation = 2;
    let mut handoff = paused_handoff();
    handoff.revision = 4;
    handoff.generation = 2;
    workspace.active_session = Some(handoff);

    let reply = workspace
        .apply(&SyncCommand::Claim {
            expected_revision: 4,
            host_id: "host-b".into(),
            operation_id: "claim-b".into(),
        })
        .unwrap();

    let active = workspace.active_session.unwrap();
    assert_eq!(active.revision, reply.revision);
    assert_eq!(active.generation, reply.generation);
}

#[test]
fn pending_sync_operation_survives_reopen_with_stable_id() {
    let db = Database::new("outbox");
    let command = SyncCommand::Merge {
        expected_revision: 0,
        operation_id: "merge-once".into(),
        history: PortableHistory {
            format_version: 1,
            sessions: Vec::new(),
            tasks: Vec::new(),
            events: Vec::new(),
            verifications: Vec::new(),
        },
    };
    {
        let mut data = db.open();
        data.queue_sync_command(&command).unwrap();
        data.queue_sync_command(&command).unwrap();
    }
    let mut data = db.open();
    let pending = data.pending_sync_commands().unwrap();
    assert_eq!(pending, vec![command.clone()]);
    assert_eq!(pending[0].operation_id(), "merge-once");
    data.remove_sync_command("merge-once").unwrap();
    assert!(data.pending_sync_commands().unwrap().is_empty());
}
