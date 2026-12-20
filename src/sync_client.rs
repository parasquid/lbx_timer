//! Public PocketBase LBX transport and opt-in desktop configuration.

use crate::storage::default_database_path;
use crate::sync::{SyncCommand, SyncHandoffRequest, SyncHandoffRequestStatus, SyncWorkspace};
use crate::sync_diagnostics::{
    SyncDiagnosticClass, SyncDiagnosticError, SyncDiagnosticOperation, SyncDiagnosticReason,
    SyncDiagnosticStage, SyncDiagnostics,
};
use reqwest::blocking::{Client, Response};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;
use uuid::Uuid;

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_ERROR_RESPONSE_BYTES: usize = 4096;
pub const PERSONAL_WORKSPACE_ID: &str = "personal";

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SyncClientError {
    #[error("invalid sync configuration: {0}")]
    InvalidConfig(String),
    #[error("the sync workspace was not found")]
    WorkspaceUnavailable,
    #[error("sync revision or ownership conflict; sync again before retrying")]
    Conflict,
    #[error("sync server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("sync server returned HTTP {status}")]
    HttpStatusReason {
        status: u16,
        reason: SyncDiagnosticReason,
    },
    #[error("could not connect to the sync server")]
    Transport,
    #[error("sync server response exceeded the supported size")]
    ResponseTooLarge,
    #[error("sync server response was invalid")]
    InvalidResponse,
    #[error("could not read or write sync configuration")]
    ConfigIo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncConfig {
    pub server_url: String,
    pub workspace_id: String,
    pub host_id: String,
}

impl SyncConfig {
    pub fn new(server_url: &str, workspace_id: &str) -> Result<Self, SyncClientError> {
        validate_server_url(server_url)?;
        validate_workspace_id(workspace_id)?;
        Ok(Self {
            server_url: server_url.trim_end_matches('/').to_owned(),
            workspace_id: workspace_id.to_owned(),
            host_id: Uuid::new_v4().to_string(),
        })
    }

    pub fn for_personal_workspace(server_url: &str) -> Result<Self, SyncClientError> {
        Self::new(server_url, PERSONAL_WORKSPACE_ID)
    }

    pub fn load() -> Result<Option<Self>, SyncClientError> {
        Self::load_from_path(&config_path()?)
    }

    fn load_from_path(path: &Path) -> Result<Option<Self>, SyncClientError> {
        if !path.exists() {
            return Ok(None);
        }
        let bytes = std::fs::read(path).map_err(|_| SyncClientError::ConfigIo)?;
        let config: Self =
            serde_json::from_slice(&bytes).map_err(|_| SyncClientError::InvalidResponse)?;
        validate_server_url(&config.server_url)?;
        validate_workspace_id(&config.workspace_id)?;
        if config.host_id.trim().is_empty() {
            return Err(SyncClientError::InvalidConfig("host ID is missing".into()));
        }
        Ok(Some(config))
    }

    pub fn save(&self) -> Result<(), SyncClientError> {
        self.save_to_path(&config_path()?)
    }

    fn save_to_path(&self, path: &Path) -> Result<(), SyncClientError> {
        let parent = path.parent().ok_or(SyncClientError::ConfigIo)?;
        std::fs::create_dir_all(parent).map_err(|_| SyncClientError::ConfigIo)?;
        let bytes = serde_json::to_vec_pretty(self).map_err(|_| SyncClientError::ConfigIo)?;
        let temporary = parent.join(format!("sync.{}.tmp", Uuid::new_v4()));
        std::fs::write(&temporary, bytes).map_err(|_| SyncClientError::ConfigIo)?;
        set_private_permissions(&temporary)?;
        std::fs::rename(&temporary, path).map_err(|_| SyncClientError::ConfigIo)?;
        set_private_permissions(path)?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct PocketBaseClient {
    config: SyncConfig,
    client: Client,
}

#[derive(Debug, Serialize)]
struct RequestHandoffBody<'a> {
    request_id: &'a str,
    requester_host_id: &'a str,
    owner_host_id: &'a str,
    generation: u64,
}

#[derive(Debug, Deserialize)]
struct HandoffRequestEnvelope {
    request: Option<SyncHandoffRequest>,
}

impl PocketBaseClient {
    pub fn new(config: SyncConfig) -> Result<Self, SyncClientError> {
        validate_server_url(&config.server_url)?;
        validate_workspace_id(&config.workspace_id)?;
        let client = Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| SyncClientError::Transport)?;
        Ok(Self { config, client })
    }

    pub fn from_saved_config() -> Result<Option<Self>, SyncClientError> {
        let Some(config) = SyncConfig::load()? else {
            return Ok(None);
        };
        Ok(Some(Self::from_config(config)?))
    }

    pub fn from_config(config: SyncConfig) -> Result<Self, SyncClientError> {
        Self::new(config)
    }

    pub fn fetch_workspace(&self) -> Result<SyncWorkspace, SyncClientError> {
        let url = self.workspace_url();
        let response = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .map_err(|_| SyncClientError::Transport)?;
        decode_workspace(response)
    }

    pub fn apply_command(&self, command: &SyncCommand) -> Result<SyncWorkspace, SyncClientError> {
        let url = format!("{}/commands", self.workspace_url());
        let response = self
            .client
            .post(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .json(command)
            .send()
            .map_err(|_| SyncClientError::Transport)?;
        decode_workspace(response)
    }

    /// Ask the current controller to pause and publish its live session.
    /// Reuse `request_id` for exact retries so a lost response cannot extend
    /// the server's short request lifetime.
    pub fn request_handoff(
        &self,
        request_id: &str,
        owner_host_id: &str,
        generation: u64,
    ) -> Result<SyncHandoffRequest, SyncClientError> {
        validate_handoff_identifier("request ID", request_id)?;
        validate_handoff_identifier("owner host ID", owner_host_id)?;
        let body = RequestHandoffBody {
            request_id,
            requester_host_id: &self.config.host_id,
            owner_host_id,
            generation,
        };
        let response = self
            .client
            .post(format!("{}/handoff-requests", self.workspace_url()))
            .header(reqwest::header::ACCEPT, "application/json")
            .json(&body)
            .send()
            .map_err(|_| SyncClientError::Transport)?;
        let request: SyncHandoffRequest = decode_json(response)?;
        if request.request_id != request_id
            || request.requester_host_id != self.config.host_id
            || request.owner_host_id != owner_host_id
            || request.generation != generation
        {
            return Err(SyncClientError::InvalidResponse);
        }
        Ok(request)
    }

    /// Poll for a live handoff request addressed to this owner and generation.
    /// An empty result is a normal response while no request is pending.
    pub fn fetch_handoff_request(
        &self,
        owner_host_id: &str,
        generation: u64,
    ) -> Result<Option<SyncHandoffRequest>, SyncClientError> {
        validate_handoff_identifier("owner host ID", owner_host_id)?;
        let mut url = reqwest::Url::parse(&format!(
            "{}/handoff-requests/current",
            self.workspace_url()
        ))
        .map_err(|_| SyncClientError::InvalidConfig("server URL is malformed".into()))?;
        url.query_pairs_mut()
            .append_pair("owner_host_id", owner_host_id)
            .append_pair("generation", &generation.to_string());
        let response = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .map_err(|_| SyncClientError::Transport)?;
        let envelope: HandoffRequestEnvelope = decode_json(response)?;
        if let Some(request) = &envelope.request {
            if request.owner_host_id != owner_host_id
                || request.generation != generation
                || request.status != SyncHandoffRequestStatus::Pending
            {
                return Err(SyncClientError::InvalidResponse);
            }
        }
        Ok(envelope.request)
    }

    /// Poll the small request receipt after B has accepted a handoff. The
    /// status endpoint avoids downloading full workspace history while waiting.
    pub fn fetch_handoff_status(
        &self,
        request_id: &str,
    ) -> Result<Option<SyncHandoffRequest>, SyncClientError> {
        validate_handoff_identifier("request ID", request_id)?;
        let mut url = reqwest::Url::parse(&format!("{}/handoff-requests", self.workspace_url()))
            .map_err(|_| SyncClientError::InvalidConfig("server URL is malformed".into()))?;
        url.path_segments_mut()
            .map_err(|_| SyncClientError::InvalidConfig("server URL is malformed".into()))?
            .push(request_id);
        let response = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .map_err(|_| SyncClientError::Transport)?;
        let envelope: HandoffRequestEnvelope = decode_json(response)?;
        if let Some(request) = &envelope.request {
            if request.request_id != request_id {
                return Err(SyncClientError::InvalidResponse);
            }
        }
        Ok(envelope.request)
    }

    pub fn config(&self) -> &SyncConfig {
        &self.config
    }

    fn workspace_url(&self) -> String {
        format!(
            "{}/api/lbx/workspaces/{}",
            self.config.server_url.trim_end_matches('/'),
            self.config.workspace_id
        )
    }
}

fn decode_workspace(response: Response) -> Result<SyncWorkspace, SyncClientError> {
    decode_json(response)
}

fn decode_json<T: for<'de> Deserialize<'de>>(response: Response) -> Result<T, SyncClientError> {
    let bytes = read_response(response)?;
    serde_json::from_slice(&bytes).map_err(|_| SyncClientError::InvalidResponse)
}

fn read_response(response: Response) -> Result<Vec<u8>, SyncClientError> {
    let status = response.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            404 => SyncClientError::WorkspaceUnavailable,
            409 => SyncClientError::Conflict,
            code => {
                let mut bytes = Vec::new();
                response
                    .take(MAX_ERROR_RESPONSE_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| SyncClientError::Transport)?;
                if bytes.len() <= MAX_ERROR_RESPONSE_BYTES {
                    match classify_error_reason(&bytes) {
                        Some(reason) => SyncClientError::HttpStatusReason {
                            status: code,
                            reason,
                        },
                        None => SyncClientError::HttpStatus(code),
                    }
                } else {
                    SyncClientError::HttpStatus(code)
                }
            }
        });
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(SyncClientError::ResponseTooLarge);
    }
    let bytes = response.bytes().map_err(|_| SyncClientError::Transport)?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(SyncClientError::ResponseTooLarge);
    }
    Ok(bytes.to_vec())
}

fn classify_error_reason(body: &[u8]) -> Option<SyncDiagnosticReason> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let message = value.get("message")?.as_str()?;
    match message {
        "Invalid JSON request body" => Some(SyncDiagnosticReason::InvalidJsonRequest),
        "Invalid workspace ID" => Some(SyncDiagnosticReason::InvalidWorkspaceId),
        "Invalid sync data: history event.details must be a non-empty string of at most 256 characters"
        | "Invalid sync data: history event.details must be a string of at most 65536 characters" => {
            Some(SyncDiagnosticReason::HistoryEventDetailsTooLong)
        }
        message if message.starts_with("Invalid sync data: ") => {
            Some(SyncDiagnosticReason::InvalidSyncData)
        }
        _ => None,
    }
}

impl From<&SyncClientError> for SyncDiagnosticError {
    fn from(error: &SyncClientError) -> Self {
        match error {
            SyncClientError::HttpStatus(status) => Self::http(*status, None),
            SyncClientError::HttpStatusReason { status, reason } => {
                Self::http(*status, Some(*reason))
            }
            SyncClientError::WorkspaceUnavailable => {
                Self::new(SyncDiagnosticClass::WorkspaceUnavailable)
            }
            SyncClientError::Conflict => Self::new(SyncDiagnosticClass::Conflict),
            SyncClientError::Transport => Self::new(SyncDiagnosticClass::Transport),
            SyncClientError::ResponseTooLarge => Self::new(SyncDiagnosticClass::ResponseTooLarge),
            SyncClientError::InvalidResponse => Self::new(SyncDiagnosticClass::InvalidResponse),
            SyncClientError::InvalidConfig(_) => Self::new(SyncDiagnosticClass::Configuration),
            SyncClientError::ConfigIo => Self::new(SyncDiagnosticClass::ConfigurationIo),
        }
    }
}

pub fn validate_server_url(server_url: &str) -> Result<(), SyncClientError> {
    let value = server_url.trim();
    if value.is_empty()
        || value.chars().any(char::is_whitespace)
        || value.contains('#')
        || value.contains('?')
    {
        return Err(SyncClientError::InvalidConfig(
            "server URL is malformed".into(),
        ));
    }
    let (scheme, rest) = value
        .split_once("://")
        .ok_or_else(|| SyncClientError::InvalidConfig("server URL must use HTTPS".into()))?;
    if !matches!(scheme, "https" | "http") || rest.is_empty() {
        return Err(SyncClientError::InvalidConfig(
            "server URL must use HTTPS".into(),
        ));
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') || authority.contains('?') {
        return Err(SyncClientError::InvalidConfig(
            "server URL authority is invalid".into(),
        ));
    }
    if scheme == "http" {
        let lower = authority.to_ascii_lowercase();
        let host = lower
            .strip_prefix('[')
            .and_then(|tail| tail.split(']').next())
            .unwrap_or_else(|| lower.split(':').next().unwrap_or_default());
        if !matches!(host, "localhost" | "127.0.0.1" | "::1") {
            return Err(SyncClientError::InvalidConfig(
                "HTTP is allowed only for loopback development servers".into(),
            ));
        }
    }
    Ok(())
}

fn validate_workspace_id(workspace_id: &str) -> Result<(), SyncClientError> {
    if workspace_id.is_empty()
        || !workspace_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(SyncClientError::InvalidConfig(
            "workspace ID is malformed".into(),
        ));
    }
    Ok(())
}

fn validate_handoff_identifier(label: &str, value: &str) -> Result<(), SyncClientError> {
    if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(SyncClientError::InvalidConfig(format!(
            "{label} is malformed"
        )));
    }
    Ok(())
}

fn config_path() -> Result<PathBuf, SyncClientError> {
    if let Some(path) = std::env::var_os("LBX_TIMER_SYNC_CONFIG") {
        return Ok(PathBuf::from(path));
    }
    std::env::current_dir()
        .map(|directory| directory.join("sync.json"))
        .map_err(|_| SyncClientError::ConfigIo)
}

fn legacy_config_path() -> Result<PathBuf, SyncClientError> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or(SyncClientError::ConfigIo)?;
    Ok(config_home.join("lbx-timer/sync.json"))
}

fn set_private_permissions(path: &Path) -> Result<(), SyncClientError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|_| SyncClientError::ConfigIo)?;
    }
    Ok(())
}

/// Resolve the explicit URL opt-in without writing it. Existing endpoint,
/// workspace, and host identity remain bound so setup cannot redirect pending
/// data.
pub fn preview_sync_server(server_url: &str) -> Result<SyncConfig, SyncClientError> {
    let requested = SyncConfig::for_personal_workspace(server_url)?;
    let target_path = config_path()?;
    let configured = SyncConfig::load_from_path(&target_path)?;
    let configured = match configured {
        Some(config) => Some(config),
        None if std::env::var_os("LBX_TIMER_SYNC_CONFIG").is_none() => {
            SyncConfig::load_from_path(&legacy_config_path()?)?
        }
        None => None,
    };
    let config = match configured {
        Some(existing) if existing.server_url != requested.server_url => {
            return Err(SyncClientError::InvalidConfig(
                "sync is already bound to a different server; remove the existing configuration explicitly before changing destinations".into(),
            ));
        }
        Some(mut existing) => {
            // Older configurations may use an explicit workspace name. Keep it
            // with its stable host identity rather than silently rebinding it.
            existing.server_url = requested.server_url;
            existing
        }
        None => requested,
    };
    Ok(config)
}

/// Persist an explicit URL opt-in. The next normal launch uses the saved
/// configuration. Existing endpoint, workspace, and host identity remain
/// bound so a repeated setup cannot redirect pending data.
pub fn configure_sync_server(server_url: &str) -> Result<SyncConfig, SyncClientError> {
    let config = preview_sync_server(server_url)?;
    configure_sync_server_with_config(&config)
}

/// Persist a previously previewed setup identity without generating a new host
/// ID between preflight and save.
pub fn configure_sync_server_with_config(
    candidate: &SyncConfig,
) -> Result<SyncConfig, SyncClientError> {
    validate_server_url(&candidate.server_url)?;
    validate_workspace_id(&candidate.workspace_id)?;
    if candidate.host_id.trim().is_empty() {
        return Err(SyncClientError::InvalidConfig("host ID is missing".into()));
    }
    let target_path = config_path()?;
    let existing = match SyncConfig::load_from_path(&target_path)? {
        Some(config) => Some(config),
        None if std::env::var_os("LBX_TIMER_SYNC_CONFIG").is_none() => {
            SyncConfig::load_from_path(&legacy_config_path()?)?
        }
        None => None,
    };
    let config = match existing.map(|mut config| {
        config.server_url = config.server_url.trim_end_matches('/').to_owned();
        config
    }) {
        Some(existing) if existing.server_url != candidate.server_url => {
            return Err(SyncClientError::InvalidConfig(
                "sync is already bound to a different server; remove the existing configuration explicitly before changing destinations".into(),
            ));
        }
        Some(existing) => existing,
        None => candidate.clone(),
    };
    config.save_to_path(&config_path()?)?;
    Ok(config)
}

/// Handle sync setup/status commands before the desktop app starts.
pub fn handle_cli(args: &[String]) -> Option<i32> {
    if args.iter().any(|arg| arg == "--sync-login") {
        eprintln!(
            "Sync no longer uses accounts or passwords. Configure it with --sync-server URL."
        );
        return Some(2);
    }
    if args.iter().any(|arg| arg == "--sync-server") {
        if args.iter().any(|arg| arg == "--db") {
            eprintln!("--sync-server configures the default database. Use --sync separately to opt an alternate --db into sync.");
            return Some(2);
        }
        let Some(server) = option_value(args, "--sync-server") else {
            eprintln!("Pass a server URL after --sync-server.");
            return Some(2);
        };
        return Some(match configure_sync_server(&server) {
            Ok(config) => {
                println!(
                    "Sync configured for workspace {} at {}. Setup only; launch lbx-timer to start sync.",
                    config.workspace_id, config.server_url
                );
                0
            }
            Err(error) => {
                eprintln!("Sync setup failed: {error}");
                1
            }
        });
    }
    if args.iter().any(|arg| arg == "--sync-status") {
        let diagnostics = SyncDiagnostics::beside_database(&default_database_path());
        return Some(match PocketBaseClient::from_saved_config() {
            Ok(Some(client)) => match client.fetch_workspace() {
                Ok(workspace) if workspace.workspace_id == client.config().workspace_id => {
                    if diagnostics
                        .record_recovery(
                            SyncDiagnosticStage::CliStatus,
                            SyncDiagnosticOperation::Fetch,
                        )
                        .is_err()
                    {
                        eprintln!("Could not write LBX sync diagnostics.");
                    }
                    let owner = workspace.owner_host_id.as_deref().unwrap_or("none");
                    println!(
                        "Sync ready: revision {}, active host {}.",
                        workspace.revision, owner
                    );
                    0
                }
                Ok(_) => {
                    let error = SyncClientError::InvalidResponse;
                    record_cli_sync_failure(&diagnostics, &error);
                    eprintln!("Sync status failed: {error}");
                    1
                }
                Err(error) => {
                    record_cli_sync_failure(&diagnostics, &error);
                    eprintln!("Sync status failed: {error}");
                    1
                }
            },
            Ok(None) => {
                eprintln!("Sync is not configured. Run lbx-timer --sync-server URL first.");
                2
            }
            Err(error) => {
                record_cli_sync_failure(&diagnostics, &error);
                eprintln!("Sync status failed: {error}");
                1
            }
        });
    }
    None
}

fn record_cli_sync_failure(diagnostics: &SyncDiagnostics, error: &SyncClientError) {
    if diagnostics
        .record_failure(
            SyncDiagnosticStage::CliStatus,
            SyncDiagnosticOperation::Fetch,
            SyncDiagnosticError::from(error),
        )
        .is_err()
    {
        eprintln!("Could not write LBX sync diagnostics.");
    }
}

fn option_value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}
