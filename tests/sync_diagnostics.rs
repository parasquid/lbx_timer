use lbx_timer::sync_diagnostics::{
    SyncDiagnosticError, SyncDiagnosticOperation, SyncDiagnosticReason, SyncDiagnosticStage,
    SyncDiagnostics,
};
use uuid::Uuid;

#[test]
fn http_failure_survives_reopen_is_redacted_deduplicated_and_recovers() {
    let temp = std::env::temp_dir().join(format!("lbx-sync-log-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&temp).unwrap();
    let database = temp.join("timer.sqlite3");
    let failure = SyncDiagnosticError::http(400, Some(SyncDiagnosticReason::InvalidSyncData));
    let log_path;

    {
        let diagnostics = SyncDiagnostics::beside_database(&database);
        log_path = diagnostics.path().to_owned();
        assert!(diagnostics
            .record_failure(
                SyncDiagnosticStage::Runtime,
                SyncDiagnosticOperation::Claim,
                failure,
            )
            .unwrap());
    }

    let diagnostics = SyncDiagnostics::beside_database(&database);
    assert!(
        !diagnostics
            .record_failure(
                SyncDiagnosticStage::Runtime,
                SyncDiagnosticOperation::Claim,
                failure,
            )
            .unwrap(),
        "retrying the same active failure should not add another line"
    );
    assert!(diagnostics
        .record_recovery(SyncDiagnosticStage::Runtime, SyncDiagnosticOperation::Claim,)
        .unwrap());
    assert!(diagnostics
        .record_failure(
            SyncDiagnosticStage::Runtime,
            SyncDiagnosticOperation::Claim,
            failure,
        )
        .unwrap());

    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("event=failure stage=runtime operation=claim status=400 class=http_status reason=invalid_sync_data"));
    assert!(log.contains("event=recovered stage=runtime operation=claim"));
    assert_eq!(log.matches("event=failure").count(), 2);
    assert!(log.lines().all(|line| line.len() < 512));
    assert!(!log.contains("Authorization"));
    assert!(!log.contains("token"));
    assert!(!log.contains("notes"));
    assert!(log
        .lines()
        .all(|line| line.starts_with("timestamp=") && line.contains("Z pid=")));

    std::fs::remove_dir_all(temp).unwrap();
}

#[test]
fn oversized_existing_log_rotates_before_append() {
    let temp = std::env::temp_dir().join(format!("lbx-sync-log-bound-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&temp).unwrap();
    let database = temp.join("timer.sqlite3");
    let diagnostics = SyncDiagnostics::beside_database(&database);
    std::fs::write(diagnostics.path(), vec![b'x'; 1_100_000]).unwrap();

    diagnostics
        .record_failure(
            SyncDiagnosticStage::Settings,
            SyncDiagnosticOperation::Fetch,
            SyncDiagnosticError::http(400, None),
        )
        .unwrap();

    assert!(std::fs::metadata(diagnostics.path()).unwrap().len() < 512);
    assert!(
        std::fs::metadata(diagnostics.previous_path())
            .unwrap()
            .len()
            <= 1_048_576,
        "the retained log and its rotation must stay within the configured bound"
    );
    std::fs::remove_dir_all(temp).unwrap();
}
