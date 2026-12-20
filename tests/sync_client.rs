use lbx_timer::sync::{SyncCommand, SyncHandoffRequestStatus, SyncWorkspace};
use lbx_timer::sync_client::{
    handle_cli, validate_server_url, PocketBaseClient, SyncClientError, SyncConfig,
};
use lbx_timer::sync_diagnostics::{
    append_path_suffix, SyncDiagnosticOperation, SyncDiagnosticReason, SyncDiagnosticStage,
    SyncDiagnostics,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;
use std::thread;
use uuid::Uuid;

static CONFIG_ENV_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn sync_server_requires_https_except_for_loopback_test_endpoints() {
    assert!(validate_server_url("https://sync.example.test").is_ok());
    assert!(validate_server_url("http://127.0.0.1:8090").is_ok());
    assert!(validate_server_url("http://localhost:8090").is_ok());
    assert!(validate_server_url("http://sync.example.test").is_err());
    assert!(validate_server_url("file:///tmp/sync").is_err());
    assert!(validate_server_url("https://sync.example.test/?access_token=secret").is_err());
}

#[test]
fn url_only_setup_is_setup_only_and_uses_personal_workspace() {
    let _guard = CONFIG_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = std::env::temp_dir().join(format!("lbx-sync-config-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&temp).unwrap();
    let config_path = temp.join("sync.json");
    let previous = std::env::var_os("LBX_TIMER_SYNC_CONFIG");
    std::env::set_var("LBX_TIMER_SYNC_CONFIG", &config_path);

    let results = {
        let args = vec!["--sync-server".into(), "https://sync.example.test".into()];
        let first_result = handle_cli(&args);
        let first = SyncConfig::load().unwrap();
        let first = first.unwrap();

        // Old password-based configuration remains readable and keeps its
        // endpoint and host identity, while the credential fields are ignored.
        std::fs::write(
            &config_path,
            serde_json::json!({
                "server_url": first.server_url,
                "workspace_id": first.workspace_id,
                "host_id": first.host_id,
                "credential_key": "legacy-key",
                "account_id": "legacy-account-id"
            })
            .to_string(),
        )
        .unwrap();
        let same_result = handle_cli(&args);
        let same = SyncConfig::load().unwrap();
        let changed = vec!["--sync-server".into(), "https://other.example.test".into()];
        let changed_result = handle_cli(&changed);
        let after_change = SyncConfig::load().unwrap();
        (
            first_result,
            first,
            same_result,
            same,
            changed_result,
            after_change,
        )
    };

    match previous {
        Some(value) => std::env::set_var("LBX_TIMER_SYNC_CONFIG", value),
        None => std::env::remove_var("LBX_TIMER_SYNC_CONFIG"),
    }
    let _ = std::fs::remove_dir_all(temp);

    let (first_result, first, same_result, same, changed_result, after_change) = results;
    assert_eq!(first_result, Some(0));
    assert_eq!(first.workspace_id, "personal");
    assert_eq!(same_result, Some(0));
    let same = same.unwrap();
    assert_eq!(same.host_id, first.host_id);
    assert_eq!(same.server_url, first.server_url);
    assert_eq!(changed_result, Some(1));
    assert_eq!(after_change.unwrap(), same);
}

#[test]
fn missing_working_directory_config_does_not_load_legacy_xdg_config() {
    let _guard = CONFIG_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = std::env::temp_dir().join(format!("lbx-sync-cwd-{}", Uuid::new_v4()));
    let cwd = temp.join("cwd");
    let xdg = temp.join("xdg");
    let legacy_path = xdg.join("lbx-timer/sync.json");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    let legacy = SyncConfig::new("https://sync.example.test", "old-workspace").unwrap();
    std::fs::write(&legacy_path, serde_json::to_vec(&legacy).unwrap()).unwrap();

    let old_cwd = std::env::current_dir().unwrap();
    let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
    let old_home = std::env::var_os("HOME");
    let old_override = std::env::var_os("LBX_TIMER_SYNC_CONFIG");
    std::env::set_current_dir(&cwd).unwrap();
    std::env::set_var("XDG_CONFIG_HOME", &xdg);
    std::env::set_var("HOME", &temp);
    std::env::remove_var("LBX_TIMER_SYNC_CONFIG");
    let loaded = SyncConfig::load();
    std::env::set_current_dir(old_cwd).unwrap();
    restore_env("XDG_CONFIG_HOME", old_xdg);
    restore_env("HOME", old_home);
    restore_env("LBX_TIMER_SYNC_CONFIG", old_override);
    let _ = std::fs::remove_dir_all(temp);

    assert_eq!(
        loaded.unwrap(),
        None,
        "global XDG config must not enable sync from another working directory"
    );
}

#[test]
fn explicit_same_url_setup_copies_legacy_identity_to_cwd_without_changing_xdg_file() {
    let _guard = CONFIG_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = std::env::temp_dir().join(format!("lbx-sync-migrate-{}", Uuid::new_v4()));
    let cwd = temp.join("cwd");
    let xdg = temp.join("xdg");
    let legacy_path = xdg.join("lbx-timer/sync.json");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    let legacy = SyncConfig::new("https://sync.example.test", "old-workspace").unwrap();
    let legacy_json = serde_json::json!({
        "server_url": legacy.server_url,
        "workspace_id": legacy.workspace_id,
        "host_id": legacy.host_id,
        "credential_key": "old-key",
        "account_id": "old-account"
    });
    let legacy_bytes = serde_json::to_vec_pretty(&legacy_json).unwrap();
    std::fs::write(&legacy_path, &legacy_bytes).unwrap();

    let old_cwd = std::env::current_dir().unwrap();
    let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
    let old_home = std::env::var_os("HOME");
    let old_override = std::env::var_os("LBX_TIMER_SYNC_CONFIG");
    std::env::set_current_dir(&cwd).unwrap();
    std::env::set_var("XDG_CONFIG_HOME", &xdg);
    std::env::set_var("HOME", &temp);
    std::env::remove_var("LBX_TIMER_SYNC_CONFIG");
    let result = handle_cli(&["--sync-server".into(), "https://sync.example.test".into()]);
    let cwd_config = cwd.join("sync.json");
    let config = SyncConfig::load();
    let unchanged_legacy = std::fs::read(&legacy_path).unwrap();
    std::env::set_current_dir(old_cwd).unwrap();
    restore_env("XDG_CONFIG_HOME", old_xdg);
    restore_env("HOME", old_home);
    restore_env("LBX_TIMER_SYNC_CONFIG", old_override);

    assert_eq!(result, Some(0));
    assert!(
        cwd_config.is_file(),
        "setup writes the active config under cwd"
    );
    let config = config.unwrap().unwrap();
    assert_eq!(config.workspace_id, "old-workspace");
    assert_eq!(config.host_id, legacy.host_id);
    assert_eq!(
        unchanged_legacy, legacy_bytes,
        "the legacy XDG file must remain untouched"
    );
    let _ = std::fs::remove_dir_all(temp);
}

#[test]
fn setup_does_not_replace_an_unrelated_cwd_sync_json() {
    let _guard = CONFIG_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = std::env::temp_dir().join(format!("lbx-sync-unrelated-{}", Uuid::new_v4()));
    let cwd = temp.join("cwd");
    let xdg = temp.join("xdg");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&xdg).unwrap();
    let cwd_config = cwd.join("sync.json");
    let unrelated = br#"{"owner":"another tool","keep":true}"#;
    std::fs::write(&cwd_config, unrelated).unwrap();

    let old_cwd = std::env::current_dir().unwrap();
    let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
    let old_home = std::env::var_os("HOME");
    let old_override = std::env::var_os("LBX_TIMER_SYNC_CONFIG");
    std::env::set_current_dir(&cwd).unwrap();
    std::env::set_var("XDG_CONFIG_HOME", &xdg);
    std::env::set_var("HOME", &temp);
    std::env::remove_var("LBX_TIMER_SYNC_CONFIG");
    let result = handle_cli(&["--sync-server".into(), "https://sync.example.test".into()]);
    let unchanged = std::fs::read(&cwd_config).unwrap();
    std::env::set_current_dir(old_cwd).unwrap();
    restore_env("XDG_CONFIG_HOME", old_xdg);
    restore_env("HOME", old_home);
    restore_env("LBX_TIMER_SYNC_CONFIG", old_override);
    let _ = std::fs::remove_dir_all(temp);

    assert_eq!(result, Some(1));
    assert_eq!(unchanged, unrelated);
}

#[test]
fn alternate_database_requires_explicit_sync_opt_in() {
    assert_eq!(
        handle_cli(&[
            "--sync-server".into(),
            "https://sync.example.test".into(),
            "--db".into(),
            "/tmp/alternate.sqlite".into(),
        ]),
        Some(2)
    );
}

fn read_request(stream: &TcpStream) -> String {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request = String::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
        request.push_str(&line);
    }
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body).unwrap();
    request.push_str(&String::from_utf8(body).unwrap());
    request
}

fn restore_env(name: &str, value: Option<std::ffi::OsString>) {
    if let Some(value) = value {
        std::env::set_var(name, value);
    } else {
        std::env::remove_var(name);
    }
}

fn respond(stream: &mut TcpStream, status: &str, body: &str, headers: &[(&str, &str)]) {
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    response.push_str(body);
    stream.write_all(response.as_bytes()).unwrap();
}

#[test]
fn workspace_reads_and_commands_are_public_and_send_no_identity_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let mut captured = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let request = read_request(&stream);
            assert!(!request.to_ascii_lowercase().contains("authorization:"));
            captured.push(request);
            let workspace = serde_json::to_string(&SyncWorkspace::empty("personal")).unwrap();
            respond(&mut stream, "200 OK", &workspace, &[]);
        }
        captured
    });

    let client =
        PocketBaseClient::new(SyncConfig::for_personal_workspace(&server_url).unwrap()).unwrap();
    assert_eq!(client.fetch_workspace().unwrap().workspace_id, "personal");
    client
        .apply_command(&SyncCommand::Claim {
            expected_revision: 0,
            host_id: "host-a".into(),
            operation_id: "op-a".into(),
        })
        .unwrap();
    let requests = handle.join().unwrap();
    assert!(requests[0].starts_with("GET /api/lbx/workspaces/personal "));
    assert!(requests[1].starts_with("POST /api/lbx/workspaces/personal/commands "));
    assert!(!requests
        .iter()
        .any(|request| request.contains("auth-with-password")));
}

#[test]
fn client_does_not_follow_workspace_redirects() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let target_url = format!("http://{}", target.local_addr().unwrap());

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let target_url_for_thread = target_url.clone();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_request(&stream);
        assert!(!request.to_ascii_lowercase().contains("authorization:"));
        respond(
            &mut stream,
            "307 Temporary Redirect",
            "{}",
            &[("Location", &format!("{target_url_for_thread}/collect"))],
        );
    });

    let client =
        PocketBaseClient::new(SyncConfig::for_personal_workspace(&server_url).unwrap()).unwrap();
    assert!(matches!(
        client.fetch_workspace(),
        Err(SyncClientError::HttpStatus(307))
    ));
    handle.join().unwrap();
    assert!(matches!(
        target.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
}

#[test]
fn handoff_requests_use_short_public_endpoints_and_preserve_request_identity() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let pending = serde_json::json!({
            "request_id": "handoff-request-1",
            "requester_host_id": "requester-host",
            "owner_host_id": "owner-host",
            "generation": 7,
            "status": "pending",
            "expires_at": "2026-12-20T12:00:30.000Z"
        });
        let acknowledged = serde_json::json!({
            "request_id": "handoff-request-1",
            "requester_host_id": "requester-host",
            "owner_host_id": "owner-host",
            "generation": 7,
            "status": "acknowledged",
            "expires_at": "2026-12-20T12:00:30.000Z"
        });
        let responses = [
            pending.to_string(),
            serde_json::json!({ "request": pending }).to_string(),
            serde_json::json!({ "request": acknowledged }).to_string(),
        ];
        let mut captured = Vec::new();
        for body in responses {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let request = read_request(&stream);
            assert!(!request.to_ascii_lowercase().contains("authorization:"));
            captured.push(request);
            respond(&mut stream, "200 OK", &body, &[]);
        }
        captured
    });

    let mut config = SyncConfig::for_personal_workspace(&server_url).unwrap();
    config.host_id = "requester-host".into();
    let client = PocketBaseClient::new(config).unwrap();
    let pending = client
        .request_handoff("handoff-request-1", "owner-host", 7)
        .unwrap();
    assert_eq!(pending.status, SyncHandoffRequestStatus::Pending);
    assert_eq!(pending.requester_host_id, client.config().host_id);
    assert_eq!(pending.owner_host_id, "owner-host");
    assert_eq!(pending.generation, 7);

    let owner_poll = client
        .fetch_handoff_request("owner-host", 7)
        .unwrap()
        .unwrap();
    assert_eq!(owner_poll.request_id, "handoff-request-1");
    assert_eq!(owner_poll.status, SyncHandoffRequestStatus::Pending);

    let status = client
        .fetch_handoff_status("handoff-request-1")
        .unwrap()
        .unwrap();
    assert_eq!(status.status, SyncHandoffRequestStatus::Acknowledged);

    let requests = handle.join().unwrap();
    assert!(requests[0].starts_with("POST /api/lbx/workspaces/personal/handoff-requests "));
    assert!(requests[1].starts_with("GET /api/lbx/workspaces/personal/handoff-requests/current?"));
    assert!(requests[1].contains("owner_host_id=owner-host"));
    assert!(requests[1].contains("generation=7"));
    assert!(requests[2]
        .starts_with("GET /api/lbx/workspaces/personal/handoff-requests/handoff-request-1 "));

    let payload = requests[0].rsplit_once("\r\n").unwrap().1;
    let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
    assert_eq!(payload["request_id"], "handoff-request-1");
    assert_eq!(payload["requester_host_id"], client.config().host_id);
    assert_eq!(payload["owner_host_id"], "owner-host");
    assert_eq!(payload["generation"], 7);
}

#[test]
fn http_400_keeps_only_an_allowlisted_reason_in_durable_diagnostics() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_request(&stream);
        assert!(request.starts_with("POST /api/lbx/workspaces/personal/commands "));
        respond(
            &mut stream,
            "400 Bad Request",
            r#"{"code":400,"message":"Invalid sync data: history event.details must be a non-empty string of at most 256 characters","data":{"private":"marker-secret"}}"#,
            &[],
        );
    });

    let temp = std::env::temp_dir().join(format!("lbx-sync-400-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&temp).unwrap();
    let database = temp.join("timer.sqlite3");
    let diagnostics = SyncDiagnostics::beside_database(&database);
    let client =
        PocketBaseClient::new(SyncConfig::for_personal_workspace(&server_url).unwrap()).unwrap();
    let error = client
        .apply_command(&SyncCommand::Claim {
            expected_revision: 0,
            host_id: "private-host-id".into(),
            operation_id: "private-operation-id".into(),
        })
        .unwrap_err();
    handle.join().unwrap();

    assert_eq!(
        error,
        SyncClientError::HttpStatusReason {
            status: 400,
            reason: SyncDiagnosticReason::HistoryEventDetailsTooLong,
        }
    );
    diagnostics
        .record_failure(
            SyncDiagnosticStage::Runtime,
            SyncDiagnosticOperation::Claim,
            (&error).into(),
        )
        .unwrap();
    let log = std::fs::read_to_string(diagnostics.path()).unwrap();
    assert!(log.contains("status=400 class=http_status reason=history_event_details_too_long"));
    for private_value in [
        "marker-secret",
        "private-host-id",
        "private-operation-id",
        &server_url,
    ] {
        assert!(!log.contains(private_value));
        assert!(!error.to_string().contains(private_value));
        assert!(!format!("{error:?}").contains(private_value));
    }
    std::fs::remove_dir_all(temp).unwrap();
}

#[test]
fn http_400_classifies_the_current_65536_character_event_details_guard() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _request = read_request(&stream);
        respond(
            &mut stream,
            "400 Bad Request",
            r#"{"code":400,"message":"Invalid sync data: history event.details must be a string of at most 65536 characters","data":{"private":"marker-secret"}}"#,
            &[],
        );
    });

    let client =
        PocketBaseClient::new(SyncConfig::for_personal_workspace(&server_url).unwrap()).unwrap();
    let error = client
        .apply_command(&SyncCommand::Claim {
            expected_revision: 0,
            host_id: "private-host-id".into(),
            operation_id: "private-operation-id".into(),
        })
        .unwrap_err();
    handle.join().unwrap();

    assert_eq!(
        error,
        SyncClientError::HttpStatusReason {
            status: 400,
            reason: SyncDiagnosticReason::HistoryEventDetailsTooLong,
        }
    );
    let temp = std::env::temp_dir().join(format!("lbx-sync-65536-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&temp).unwrap();
    let diagnostics = SyncDiagnostics::beside_database(&temp.join("timer.sqlite3"));
    diagnostics
        .record_failure(
            SyncDiagnosticStage::Runtime,
            SyncDiagnosticOperation::Merge,
            (&error).into(),
        )
        .unwrap();
    let log = std::fs::read_to_string(diagnostics.path()).unwrap();
    assert!(log.contains("reason=history_event_details_too_long"));
    for private_value in [
        "marker-secret",
        "private-host-id",
        "private-operation-id",
        &server_url,
    ] {
        assert!(!log.contains(private_value));
    }
    std::fs::remove_dir_all(temp).unwrap();
}

#[test]
fn sync_status_logs_400_and_recovery_without_opening_the_default_database() {
    let _guard = CONFIG_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_url_for_thread = server_url.clone();
    let handle = thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        assert!(read_request(&first).starts_with("GET /api/lbx/workspaces/personal "));
        respond(
            &mut first,
            "400 Bad Request",
            r#"{"code":400,"message":"Invalid sync data: history event.details must be a non-empty string of at most 256 characters"}"#,
            &[],
        );
        let (mut second, _) = listener.accept().unwrap();
        assert!(read_request(&second).starts_with("GET /api/lbx/workspaces/personal "));
        let workspace = serde_json::to_string(&SyncWorkspace::empty("personal")).unwrap();
        respond(&mut second, "200 OK", &workspace, &[]);
        server_url_for_thread
    });

    let temp = std::env::temp_dir().join(format!("lbx-sync-status-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&temp).unwrap();
    let config_path = temp.join("sync.json");
    let database = temp.join("timer.sqlite3");
    let config = SyncConfig::for_personal_workspace(&server_url).unwrap();
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let previous_config = std::env::var_os("LBX_TIMER_SYNC_CONFIG");
    let previous_database = std::env::var_os("LBX_TIMER_DB");
    std::env::set_var("LBX_TIMER_SYNC_CONFIG", &config_path);
    std::env::set_var("LBX_TIMER_DB", &database);

    assert_eq!(handle_cli(&["--sync-status".into()]), Some(1));
    assert_eq!(handle_cli(&["--sync-status".into()]), Some(0));
    assert_eq!(handle.join().unwrap(), server_url);

    match previous_config {
        Some(value) => std::env::set_var("LBX_TIMER_SYNC_CONFIG", value),
        None => std::env::remove_var("LBX_TIMER_SYNC_CONFIG"),
    }
    match previous_database {
        Some(value) => std::env::set_var("LBX_TIMER_DB", value),
        None => std::env::remove_var("LBX_TIMER_DB"),
    }
    assert!(
        !database.exists(),
        "CLI diagnostics must not open the database"
    );
    let log = std::fs::read_to_string(append_path_suffix(&database, "sync.log")).unwrap();
    assert!(log.contains("event=failure stage=cli_status operation=fetch status=400"));
    assert!(log.contains("reason=history_event_details_too_long"));
    assert!(log.contains("event=recovered stage=cli_status operation=fetch"));
    std::fs::remove_dir_all(temp).unwrap();
}
