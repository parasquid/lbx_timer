//! Opt-in integration smoke against a disposable local PocketBase instance.
//! Run with `cargo test --test pocketbase_live -- --ignored --exact
//! local_pocketbase_supports_two_host_handoff` with `LBX_PB_SMOKE_SERVER` and
//! a unique `LBX_PB_SMOKE_WORKSPACE`. This uses only the public LBX routes.

use chrono::{Duration, Utc};
use lbx_timer::storage::PortableHistory;
use lbx_timer::sync::{HandoffTimerState, PortableHandoff, PortableHandoffTimer, SyncCommand};
use lbx_timer::sync_client::{PocketBaseClient, SyncConfig};
use uuid::Uuid;

fn empty_history() -> PortableHistory {
    PortableHistory {
        format_version: 1,
        sessions: Vec::new(),
        tasks: Vec::new(),
        events: Vec::new(),
        verifications: Vec::new(),
    }
}

fn handoff(session_id: String, timer_id: String) -> PortableHandoff {
    let now = Utc::now();
    PortableHandoff {
        format_version: 1,
        revision: 1,
        generation: 1,
        session_id,
        started_at: now - Duration::minutes(1),
        parallel: false,
        persisted: true,
        timers: vec![PortableHandoffTimer {
            id: timer_id.clone(),
            position: 1,
            created_at: Some(now - Duration::minutes(1)),
            updated_at: Some(now),
            completed_at: None,
            name: "Local PB smoke task".into(),
            notes: "Synthetic two-host handoff".into(),
            state: HandoffTimerState::Paused,
            elapsed_ms: 1_000,
            raw_elapsed_ms: 1_000,
            excluded_ms: 0,
            series_id: timer_id,
            continues_task_id: None,
            prior_total_ms: 0,
            prior_sessions: 0,
        }],
        events: Vec::new(),
        verifications: Vec::new(),
    }
}

#[test]
#[ignore = "requires an isolated disposable PocketBase service"]
fn local_pocketbase_supports_two_host_handoff() {
    let server = std::env::var("LBX_PB_SMOKE_SERVER").expect("set LBX_PB_SMOKE_SERVER");
    let workspace_id = std::env::var("LBX_PB_SMOKE_WORKSPACE")
        .expect("set a unique LBX_PB_SMOKE_WORKSPACE ID for this run");

    let config_a = SyncConfig::new(&server, &workspace_id).unwrap();
    let host_a = config_a.host_id.clone();
    let client_a = PocketBaseClient::new(config_a).unwrap();
    let config_b = SyncConfig::new(&server, &workspace_id).unwrap();
    let host_b = config_b.host_id.clone();
    let client_b = PocketBaseClient::new(config_b).unwrap();
    assert_ne!(host_a, host_b);

    let initial = client_a.fetch_workspace().unwrap();
    assert_eq!(initial.workspace_id, workspace_id);
    assert_eq!(initial.owner_host_id, None, "use a fresh workspace ID");
    assert_eq!(initial.active_session, None, "use a fresh workspace ID");

    let claim_a = SyncCommand::Claim {
        expected_revision: initial.revision,
        host_id: host_a.clone(),
        operation_id: Uuid::new_v4().to_string(),
    };
    let claimed_a = client_a.apply_command(&claim_a).unwrap();
    assert_eq!(claimed_a.owner_host_id.as_deref(), Some(host_a.as_str()));

    let mut session = handoff(Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
    session.generation = claimed_a.generation;
    let pause_a = SyncCommand::Pause {
        expected_revision: claimed_a.revision,
        host_id: host_a.clone(),
        generation: claimed_a.generation,
        operation_id: Uuid::new_v4().to_string(),
        handoff: session.clone(),
        history: empty_history(),
    };
    let paused_a = client_a.apply_command(&pause_a).unwrap();
    assert_eq!(paused_a.owner_host_id, None);

    let available_b = client_b.fetch_workspace().unwrap();
    assert_eq!(
        available_b.active_session.as_ref().unwrap().session_id,
        session.session_id
    );
    let claim_b = SyncCommand::Claim {
        expected_revision: available_b.revision,
        host_id: host_b.clone(),
        operation_id: Uuid::new_v4().to_string(),
    };
    let claimed_b = client_b.apply_command(&claim_b).unwrap();
    assert_eq!(claimed_b.owner_host_id.as_deref(), Some(host_b.as_str()));

    let mut progressed = claimed_b.active_session.unwrap();
    let timer = progressed.timers.first_mut().unwrap();
    timer.elapsed_ms += 1_000;
    timer.raw_elapsed_ms += 1_000;
    timer.updated_at = Some(Utc::now());
    let pause_b = SyncCommand::Pause {
        expected_revision: claimed_b.revision,
        host_id: host_b,
        generation: claimed_b.generation,
        operation_id: Uuid::new_v4().to_string(),
        handoff: progressed,
        history: empty_history(),
    };
    let paused_b = client_b.apply_command(&pause_b).unwrap();
    assert_eq!(paused_b.owner_host_id, None);

    let available_a = client_a.fetch_workspace().unwrap();
    assert_eq!(
        available_a.active_session.as_ref().unwrap().timers[0].elapsed_ms,
        2_000
    );
    let claim_a_again = SyncCommand::Claim {
        expected_revision: available_a.revision,
        host_id: host_a.clone(),
        operation_id: Uuid::new_v4().to_string(),
    };
    let claimed_a_again = client_a.apply_command(&claim_a_again).unwrap();
    assert_eq!(
        claimed_a_again.owner_host_id.as_deref(),
        Some(host_a.as_str())
    );

    let final_handoff = claimed_a_again.active_session.unwrap();
    let release_a = SyncCommand::Pause {
        expected_revision: claimed_a_again.revision,
        host_id: host_a,
        generation: claimed_a_again.generation,
        operation_id: Uuid::new_v4().to_string(),
        handoff: final_handoff,
        history: empty_history(),
    };
    assert_eq!(
        client_a.apply_command(&release_a).unwrap().owner_host_id,
        None
    );
}
