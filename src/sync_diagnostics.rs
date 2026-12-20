//! Bounded, privacy-safe diagnostics for sync failures and recovery.

use chrono::{SecondsFormat, Utc};
use fs2::FileExt;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const MAX_LOG_BYTES: u64 = 1024 * 1024;
const MAX_LINE_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyncDiagnosticStage {
    Settings,
    Runtime,
    CliStatus,
}

impl SyncDiagnosticStage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Runtime => "runtime",
            Self::CliStatus => "cli_status",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "settings" => Some(Self::Settings),
            "runtime" => Some(Self::Runtime),
            "cli_status" => Some(Self::CliStatus),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyncDiagnosticOperation {
    Fetch,
    Merge,
    Claim,
    Pause,
    EndSession,
    Checkpoint,
    HandoffRequest,
}

impl SyncDiagnosticOperation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Merge => "merge",
            Self::Claim => "claim",
            Self::Pause => "pause",
            Self::EndSession => "end_session",
            Self::Checkpoint => "checkpoint",
            Self::HandoffRequest => "handoff_request",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "fetch" => Some(Self::Fetch),
            "merge" => Some(Self::Merge),
            "claim" => Some(Self::Claim),
            "pause" => Some(Self::Pause),
            "end_session" => Some(Self::EndSession),
            "checkpoint" => Some(Self::Checkpoint),
            "handoff_request" => Some(Self::HandoffRequest),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDiagnosticClass {
    HttpStatus,
    WorkspaceUnavailable,
    Conflict,
    Timeout,
    Transport,
    ResponseTooLarge,
    InvalidResponse,
    Configuration,
    ConfigurationIo,
}

impl SyncDiagnosticClass {
    fn as_str(self) -> &'static str {
        match self {
            Self::HttpStatus => "http_status",
            Self::WorkspaceUnavailable => "workspace_unavailable",
            Self::Conflict => "conflict",
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::ResponseTooLarge => "response_too_large",
            Self::InvalidResponse => "invalid_response",
            Self::Configuration => "configuration",
            Self::ConfigurationIo => "configuration_io",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "http_status" => Some(Self::HttpStatus),
            "workspace_unavailable" => Some(Self::WorkspaceUnavailable),
            "conflict" => Some(Self::Conflict),
            "timeout" => Some(Self::Timeout),
            "transport" => Some(Self::Transport),
            "response_too_large" => Some(Self::ResponseTooLarge),
            "invalid_response" => Some(Self::InvalidResponse),
            "configuration" => Some(Self::Configuration),
            "configuration_io" => Some(Self::ConfigurationIo),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDiagnosticReason {
    InvalidJsonRequest,
    InvalidWorkspaceId,
    InvalidSyncData,
    HistoryEventDetailsTooLong,
    CheckpointMissingFromNewerWorkspace,
    HandoffRequestExpired,
}

impl SyncDiagnosticReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::InvalidJsonRequest => "invalid_json_request",
            Self::InvalidWorkspaceId => "invalid_workspace_id",
            Self::InvalidSyncData => "invalid_sync_data",
            Self::HistoryEventDetailsTooLong => "history_event_details_too_long",
            Self::CheckpointMissingFromNewerWorkspace => "checkpoint_missing_from_newer_workspace",
            Self::HandoffRequestExpired => "handoff_request_expired",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "invalid_json_request" => Some(Self::InvalidJsonRequest),
            "invalid_workspace_id" => Some(Self::InvalidWorkspaceId),
            "invalid_sync_data" => Some(Self::InvalidSyncData),
            "history_event_details_too_long" => Some(Self::HistoryEventDetailsTooLong),
            "checkpoint_missing_from_newer_workspace" => {
                Some(Self::CheckpointMissingFromNewerWorkspace)
            }
            "handoff_request_expired" => Some(Self::HandoffRequestExpired),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncDiagnosticError {
    status: Option<u16>,
    class: SyncDiagnosticClass,
    reason: Option<SyncDiagnosticReason>,
}

impl SyncDiagnosticError {
    pub fn new(class: SyncDiagnosticClass) -> Self {
        Self {
            status: None,
            class,
            reason: None,
        }
    }

    pub fn http(status: u16, reason: Option<SyncDiagnosticReason>) -> Self {
        Self {
            status: (100..=599).contains(&status).then_some(status),
            class: SyncDiagnosticClass::HttpStatus,
            reason,
        }
    }

    pub fn with_reason(class: SyncDiagnosticClass, reason: SyncDiagnosticReason) -> Self {
        Self {
            status: None,
            class,
            reason: Some(reason),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct DiagnosticKey {
    stage: SyncDiagnosticStage,
    operation: SyncDiagnosticOperation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiagnosticRecord {
    failure: SyncDiagnosticError,
}

/// The path is `<database>.sync.log`, with one bounded rotated file at
/// `<database>.sync.log.1`. Entries contain enums and numeric status only.
pub struct SyncDiagnostics {
    path: PathBuf,
    previous: PathBuf,
    lock_path: PathBuf,
}

impl SyncDiagnostics {
    pub fn beside_database(database: &Path) -> Self {
        let path = append_path_suffix(database, "sync.log");
        let previous = append_path_suffix(database, "sync.log.1");
        let lock_path = append_path_suffix(database, "sync.log.lock");
        Self {
            path,
            previous,
            lock_path,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn previous_path(&self) -> &Path {
        &self.previous
    }

    /// Append a new failure once until that same stage and operation recover.
    /// Reopening the logger preserves deduplication from the bounded log tail.
    pub fn record_failure(
        &self,
        stage: SyncDiagnosticStage,
        operation: SyncDiagnosticOperation,
        failure: SyncDiagnosticError,
    ) -> io::Result<bool> {
        let _lock = self.lock()?;
        let key = DiagnosticKey { stage, operation };
        let active = self.active_failures()?;
        if active
            .get(&key)
            .is_some_and(|record| record.failure == failure)
        {
            return Ok(false);
        }
        self.append_locked(&format!(
            "event=failure stage={} operation={} status={} class={} reason={}",
            stage.as_str(),
            operation.as_str(),
            failure
                .status
                .map(|status| status.to_string())
                .unwrap_or_else(|| "none".to_owned()),
            failure.class.as_str(),
            failure
                .reason
                .map(SyncDiagnosticReason::as_str)
                .unwrap_or("none"),
        ))?;
        Ok(true)
    }

    /// Record recovery only when an unresolved failure exists for this exact
    /// stage and operation.
    pub fn record_recovery(
        &self,
        stage: SyncDiagnosticStage,
        operation: SyncDiagnosticOperation,
    ) -> io::Result<bool> {
        self.record_completion(stage, operation, "recovered")
    }

    /// Mark an operation resolved when it is safely discarded, such as a stale
    /// outbox entry rejected by the server.
    pub fn record_resolution(
        &self,
        stage: SyncDiagnosticStage,
        operation: SyncDiagnosticOperation,
    ) -> io::Result<bool> {
        self.record_completion(stage, operation, "resolved")
    }

    fn record_completion(
        &self,
        stage: SyncDiagnosticStage,
        operation: SyncDiagnosticOperation,
        event: &'static str,
    ) -> io::Result<bool> {
        let _lock = self.lock()?;
        let key = DiagnosticKey { stage, operation };
        if !self.active_failures()?.contains_key(&key) {
            return Ok(false);
        }
        self.append_locked(&format!(
            "event={event} stage={} operation={}",
            stage.as_str(),
            operation.as_str(),
        ))?;
        Ok(true)
    }

    fn lock(&self) -> io::Result<File> {
        if let Some(parent) = self.lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.lock_path)?;
        set_private_permissions(&self.lock_path)?;
        file.lock_exclusive()?;
        Ok(file)
    }

    fn active_failures(&self) -> io::Result<HashMap<DiagnosticKey, DiagnosticRecord>> {
        let mut active = HashMap::new();
        for path in [&self.previous, &self.path] {
            let Some(contents) = read_log_tail(path)? else {
                continue;
            };
            for line in contents.lines() {
                let Some((key, record)) = parse_failure(line) else {
                    if let Some(key) = parse_completion(line) {
                        active.remove(&key);
                    }
                    continue;
                };
                active.insert(key, record);
            }
        }
        Ok(active)
    }

    fn append_locked(&self, fields: &str) -> io::Result<()> {
        let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let line = format!(
            "timestamp={timestamp} pid={} {fields}\n",
            std::process::id()
        );
        debug_assert!(line.len() <= MAX_LINE_BYTES);
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::metadata(&self.path) {
            Ok(metadata) if metadata.len().saturating_add(line.len() as u64) > MAX_LOG_BYTES => {
                if self.previous.exists() {
                    fs::remove_file(&self.previous)?;
                }
                if metadata.len() > MAX_LOG_BYTES {
                    trim_log_to_limit(&self.path)?;
                }
                fs::rename(&self.path, &self.previous)?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        set_private_permissions(&self.path)?;
        file.write_all(line.as_bytes())
    }
}

fn read_log_tail(path: &Path) -> io::Result<Option<String>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let length = file.metadata()?.len();
    if length > MAX_LOG_BYTES {
        file.seek(SeekFrom::End(-(MAX_LOG_BYTES as i64)))?;
        let mut reader = BufReader::new(file);
        let mut discarded_prefix = Vec::new();
        reader.read_until(b'\n', &mut discarded_prefix)?;
        let mut contents = String::new();
        reader.take(MAX_LOG_BYTES).read_to_string(&mut contents)?;
        return Ok(Some(contents));
    }
    let mut contents = String::new();
    file.take(MAX_LOG_BYTES).read_to_string(&mut contents)?;
    Ok(Some(contents))
}

fn trim_log_to_limit(path: &Path) -> io::Result<()> {
    let mut source = File::open(path)?;
    if source.metadata()?.len() <= MAX_LOG_BYTES {
        return Ok(());
    }
    source.seek(SeekFrom::End(-(MAX_LOG_BYTES as i64)))?;
    let mut reader = BufReader::new(source);
    let mut discarded_prefix = Vec::new();
    reader.read_until(b'\n', &mut discarded_prefix)?;
    let mut tail = Vec::new();
    reader.take(MAX_LOG_BYTES).read_to_end(&mut tail)?;

    let temporary = append_path_suffix(path, "trim.tmp");
    let mut output = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temporary)?;
    set_private_permissions(&temporary)?;
    output.write_all(&tail)?;
    drop(output);
    fs::remove_file(path)?;
    fs::rename(temporary, path)
}

/// Append a dotted suffix to a path without converting its existing bytes to UTF-8.
pub fn append_path_suffix(path: &Path, extension: &str) -> PathBuf {
    let mut path = path.as_os_str().to_os_string();
    path.push(".");
    path.push(extension);
    PathBuf::from(path)
}

fn parse_failure(line: &str) -> Option<(DiagnosticKey, DiagnosticRecord)> {
    let mut stage = None;
    let mut operation = None;
    let mut status = None;
    let mut class = None;
    let mut reason = None;
    let mut event = None;
    for field in line.split_ascii_whitespace() {
        let Some((name, value)) = field.split_once('=') else {
            continue;
        };
        match name {
            "event" => event = Some(value),
            "stage" => stage = SyncDiagnosticStage::parse(value),
            "operation" => operation = SyncDiagnosticOperation::parse(value),
            "status" => {
                status = (value != "none")
                    .then(|| value.parse::<u16>().ok())
                    .flatten()
            }
            "class" => class = SyncDiagnosticClass::parse(value),
            "reason" => {
                reason = (value != "none")
                    .then(|| SyncDiagnosticReason::parse(value))
                    .flatten()
            }
            _ => {}
        }
    }
    if event != Some("failure") {
        return None;
    }
    Some((
        DiagnosticKey {
            stage: stage?,
            operation: operation?,
        },
        DiagnosticRecord {
            failure: SyncDiagnosticError {
                status,
                class: class?,
                reason,
            },
        },
    ))
}

fn parse_completion(line: &str) -> Option<DiagnosticKey> {
    let mut event = None;
    let mut stage = None;
    let mut operation = None;
    for field in line.split_ascii_whitespace() {
        let Some((name, value)) = field.split_once('=') else {
            continue;
        };
        match name {
            "event" => event = Some(value),
            "stage" => stage = SyncDiagnosticStage::parse(value),
            "operation" => operation = SyncDiagnosticOperation::parse(value),
            _ => {}
        }
    }
    matches!(event, Some("recovered" | "resolved")).then_some(DiagnosticKey {
        stage: stage?,
        operation: operation?,
    })
}

fn set_private_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use uuid::Uuid;

    #[test]
    fn only_allowlisted_fields_are_written() {
        let temp = std::env::temp_dir().join(format!("lbx-sync-diagnostics-{}", Uuid::new_v4()));
        fs::create_dir_all(&temp).unwrap();
        let diagnostics = SyncDiagnostics::beside_database(&temp.join("timer.db"));
        diagnostics
            .record_failure(
                SyncDiagnosticStage::Runtime,
                SyncDiagnosticOperation::Fetch,
                SyncDiagnosticError::http(400, Some(SyncDiagnosticReason::InvalidSyncData)),
            )
            .unwrap();
        let line = fs::read_to_string(diagnostics.path()).unwrap();
        assert!(line.contains("status=400 class=http_status reason=invalid_sync_data"));
        assert!(!line.contains("https://"));
        assert!(!line.contains("workspace-id"));
        assert!(!line.contains("timer notes"));
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn paths_append_suffixes_to_extensionless_and_multi_extension_names() {
        let extensionless = SyncDiagnostics::beside_database(Path::new("timer"));
        assert_eq!(extensionless.path(), Path::new("timer.sync.log"));
        assert_eq!(extensionless.previous_path(), Path::new("timer.sync.log.1"));

        let multi_extension = SyncDiagnostics::beside_database(Path::new("timer.backup.db"));
        assert_eq!(
            multi_extension.path(),
            Path::new("timer.backup.db.sync.log")
        );
        assert_eq!(
            multi_extension.previous_path(),
            Path::new("timer.backup.db.sync.log.1")
        );
        assert_eq!(
            multi_extension.lock_path,
            Path::new("timer.backup.db.sync.log.lock")
        );
        assert_eq!(
            append_path_suffix(multi_extension.path(), "trim.tmp"),
            Path::new("timer.backup.db.sync.log.trim.tmp")
        );
    }

    #[cfg(unix)]
    #[test]
    fn paths_preserve_non_utf8_database_names() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let database = PathBuf::from(OsString::from_vec(b"timer-\xff.db".to_vec()));
        let diagnostics = SyncDiagnostics::beside_database(&database);
        assert_eq!(
            diagnostics.path().as_os_str().as_bytes(),
            b"timer-\xff.db.sync.log"
        );
        assert_eq!(
            diagnostics.previous_path().as_os_str().as_bytes(),
            b"timer-\xff.db.sync.log.1"
        );
    }

    #[test]
    fn lock_file_open_preserves_existing_contents() {
        let temp = std::env::temp_dir().join(format!("lbx-sync-diagnostics-{}", Uuid::new_v4()));
        fs::create_dir_all(&temp).unwrap();
        let diagnostics = SyncDiagnostics::beside_database(&temp.join("timer.db"));
        fs::write(&diagnostics.lock_path, b"existing lock metadata").unwrap();

        diagnostics
            .record_failure(
                SyncDiagnosticStage::Runtime,
                SyncDiagnosticOperation::Fetch,
                SyncDiagnosticError::http(400, Some(SyncDiagnosticReason::InvalidSyncData)),
            )
            .unwrap();

        assert_eq!(
            fs::read(&diagnostics.lock_path).unwrap(),
            b"existing lock metadata"
        );
        fs::remove_dir_all(temp).unwrap();
    }
}
