//! Local project-registry daemon and its small JSON socket protocol.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::multiplexer::{CreateWindowInSessionParams, Multiplexer, TmuxBackend};

const MAX_REQUEST: u64 = 64 * 1024;
const MAX_RESPONSE: u64 = 4 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(3);
const OPENCODE_TIMEOUT: Duration = Duration::from_secs(15);
const LODGE_INSTRUCTION_KEY: &str = "lodge.identity";

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request {
    Status,
    Stop,
    ProjectList,
    ProjectAdd {
        name: String,
        root: PathBuf,
    },
    ProjectEdit {
        id: String,
        name: String,
        root: PathBuf,
    },
    ProjectRemove {
        id: String,
    },
    WorkspaceList {
        project_id: String,
    },
    SessionStart {
        project_id: Option<String>,
        workspace_id: Option<String>,
        cwd: Option<PathBuf>,
        tmux_socket: PathBuf,
        tmux_session: String,
        #[serde(default)]
        cli_config: Option<String>,
        #[serde(default)]
        lodge_agent: Option<String>,
    },
    SessionSwitchAgent {
        id: String,
        #[serde(default)]
        lodge_agent: Option<String>,
    },
    SessionReconcile {
        id: String,
    },
    SessionList,
    CommunicationDiscover {
        native_session: Option<String>,
    },
    ConsultationPrepare {
        native_session: String,
        agent: String,
    },
    CommunicationSend {
        native_session: Option<String>,
        target: String,
        text: String,
        #[serde(default)]
        reply_requested: bool,
    },
    SessionAlias {
        id: String,
        alias: Option<String>,
    },
    MemoryPropose {
        session: String,
        scope: String,
        content: String,
    },
    MemoryList,
    MemoryUpdate {
        id: String,
        action: String,
        content: Option<String>,
    },
    MemoryApproveReviewed {
        id: String,
        expected: String,
        revised: String,
    },
}

fn lodge_cli_config(existing: Option<&str>) -> Result<String> {
    let mut config: Value = match existing.filter(|s| !s.trim().is_empty()) {
        Some(text) => serde_json::from_str(text).context("Invalid OPENCODE_CLI_CONFIG_CONTENT")?,
        None => json!({}),
    };
    let object = config
        .as_object_mut()
        .context("OpenCode CLI config must be an object")?;
    let tabs = object.entry("tabs").or_insert_with(|| json!({}));
    tabs.as_object_mut()
        .context("OpenCode CLI tabs must be an object")?
        .insert("mode".into(), json!("off"));
    let keys = object.entry("keybinds").or_insert_with(|| json!({}));
    let keys = keys
        .as_object_mut()
        .context("OpenCode CLI keybinds must be an object")?;
    for key in [
        "session.new",
        "session.list",
        "open.menu",
        "session.fork",
        "session.move",
        "session.tab.next",
        "session.tab.previous",
        "session.tab.history.back",
        "session.tab.history.forward",
        "session.tab.next_unread",
        "session.tab.previous_unread",
        "session.tab.close",
        "session.tab.reopen",
    ] {
        keys.insert(key.into(), json!(false));
    }
    for index in 1..=10 {
        keys.insert(format!("session.tab.select.{index}"), json!(false));
        if index < 10 {
            keys.insert(format!("session.quick_switch.{index}"), json!(false));
        }
    }
    Ok(serde_json::to_string(&config)?)
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
enum AgentSyncState {
    #[default]
    Synced,
    Pending {
        target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_hash: Option<String>,
    },
    Uncertain {
        target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_hash: Option<String>,
        error: String,
    },
}

impl AgentSyncState {
    fn is_synced(&self) -> bool {
        matches!(self, Self::Synced)
    }
}

#[derive(Deserialize, Serialize)]
struct Session {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alias: Option<String>,
    project_id: Option<String>,
    workspace_id: Option<String>,
    cwd: PathBuf,
    harness: String,
    tmux_socket: PathBuf,
    pane_id: String,
    pane_pid: u32,
    boot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lodge_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lodge_agent_hash: Option<String>,
    #[serde(default, skip_serializing_if = "AgentSyncState::is_synced")]
    agent_sync: AgentSyncState,
}

#[derive(Debug, Clone)]
pub(crate) struct DashboardSessionInfo {
    pub session_id: String,
    pub project: String,
    pub workspace: String,
    pub agent_session_id: Option<String>,
    pub lodge_agent: Option<String>,
    pub agent_label: String,
    pub is_synced: bool,
    pub sync_error: Option<String>,
    pub binding_error: Option<String>,
}

#[derive(Deserialize)]
struct VisibleSession {
    #[serde(rename = "sessionID")]
    session_id: Option<String>,
    #[serde(rename = "rootID")]
    root_id: Option<String>,
    pane: Option<String>,
    pid: u32,
    time: u64,
}

fn visible_session(root: &Path, session: &Session) -> Option<VisibleSession> {
    let path = crate::projects::path_for(&root.join("visible"), &session.id).ok()?;
    let data = fs::read(path).ok()?;
    if data.len() > 4096 {
        return None;
    }
    let visible: VisibleSession = serde_json::from_slice(&data).ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as u64;
    if visible.pane.as_deref() != Some(&session.pane_id)
        || visible.pid != session.pane_pid
        || visible.time > now
        || now - visible.time > 3000
    {
        return None;
    }
    Some(visible)
}

/// Metadata for live daemon-managed panes, matched against the tmux server and process.
pub(crate) fn dashboard_sessions(
    projects_root: &Path,
    socket: &str,
    boot_id: &str,
    panes: &std::collections::HashMap<String, crate::multiplexer::LivePaneInfo>,
) -> Result<std::collections::HashMap<String, DashboardSessionInfo>> {
    let root = state_root(projects_root)?;
    let sessions = root.join("sessions");
    if !sessions.exists() {
        return Ok(Default::default());
    }
    let projects: std::collections::HashMap<_, _> = crate::projects::list(projects_root)?
        .into_iter()
        .map(|project| (project.id, project.name))
        .collect();
    let mut result = std::collections::HashMap::new();
    for entry in fs::read_dir(sessions)? {
        let path = entry?.path();
        if !path.extension().is_some_and(|ext| ext == "json") {
            continue;
        }
        let session: Session = serde_json::from_slice(&fs::read(&path)?)
            .with_context(|| format!("Invalid session record {}", path.display()))?;
        if session.tmux_socket != Path::new(socket)
            || session.boot_id != boot_id
            || !panes
                .get(&session.pane_id)
                .is_some_and(|pane| pane.pid == Some(session.pane_pid))
        {
            continue;
        }
        let project = match &session.project_id {
            Some(id) => projects
                .get(id)
                .cloned()
                .unwrap_or_else(|| "Unregistered project".into()),
            None => "No project".into(),
        };
        let workspace = if session.workspace_id.is_some() {
            session
                .cwd
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| session.cwd.display().to_string())
        } else {
            "—".into()
        };
        let binding_error = verify_visible_binding(root, &session)
            .err()
            .map(|e| format!("{e:#}"));
        let (agent_label, is_synced, sync_error) = match &session.agent_sync {
            AgentSyncState::Synced => (
                match (&session.agent_session_id, &session.lodge_agent) {
                    (_, Some(name)) => name.clone(),
                    (Some(_), None) => "—".into(),
                    (None, None) => "unbound".into(),
                },
                true,
                None,
            ),
            AgentSyncState::Pending { target, .. } => (
                format!("{} (pending)", target.as_deref().unwrap_or("none")),
                false,
                Some("Agent update is pending reconciliation".into()),
            ),
            AgentSyncState::Uncertain { error, .. } => {
                ("uncertain".into(), false, Some(error.clone()))
            }
        };
        result.insert(
            session.pane_id,
            DashboardSessionInfo {
                session_id: session.id,
                project,
                workspace,
                agent_session_id: session.agent_session_id,
                lodge_agent: session.lodge_agent,
                agent_label,
                is_synced,
                sync_error,
                binding_error,
            },
        );
    }
    Ok(result)
}

/// Labels for live daemon-managed panes, matched against the tmux server and process.
#[cfg(test)]
pub(crate) fn dashboard_session_labels(
    projects_root: &Path,
    socket: &str,
    boot_id: &str,
    panes: &std::collections::HashMap<String, crate::multiplexer::LivePaneInfo>,
) -> Result<std::collections::HashMap<String, (String, String)>> {
    Ok(dashboard_sessions(projects_root, socket, boot_id, panes)?
        .into_iter()
        .map(|(pane_id, info)| (pane_id, (info.project, info.workspace)))
        .collect())
}

fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn run_opencode(
    executable: &str,
    cwd: Option<&Path>,
    args: &[&str],
    action: &str,
) -> Result<std::process::Output> {
    let mut command = Command::new(executable);
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        command.current_dir(dir);
    }
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Could not {action}"))?;
    let started = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if started.elapsed() >= OPENCODE_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Timed out while attempting to {action}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(child.wait_with_output()?)
}

fn format_opencode_error(action: &str, output: &std::process::Output) -> anyhow::Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    if detail.contains("404") {
        anyhow::anyhow!(
            "{action} failed (HTTP 404; installed OpenCode may not support this API): {detail}"
        )
    } else if detail.is_empty() {
        anyhow::anyhow!("{action} failed ({})", output.status)
    } else {
        anyhow::anyhow!("{action} failed: {detail}")
    }
}

fn ensure_opencode_v2(executable: &str) -> Result<()> {
    let output = run_opencode(executable, None, &["--version"], "check OpenCode version")?;
    if !output.status.success() {
        return Err(format_opencode_error("OpenCode version check", &output));
    }
    let version = String::from_utf8_lossy(&output.stdout);
    if !crate::agent_setup::opencode::is_v2_version(&version) {
        bail!(
            "Unsupported OpenCode version {:?}; OpenCode V2 is required",
            version.trim()
        );
    }
    Ok(())
}

fn put_instruction_entry(
    executable: &str,
    cwd: Option<&Path>,
    native_id: &str,
    identity: &str,
) -> Result<()> {
    let path = format!(
        "/api/experimental/session/{native_id}/instructions/entries/{LODGE_INSTRUCTION_KEY}"
    );
    let body = serde_json::to_string(&json!({ "value": identity }))?;
    let output = run_opencode(
        executable,
        cwd,
        &["api", "put", &path, "--data", &body],
        "apply OpenCode session instructions",
    )?;
    if !output.status.success() {
        return Err(format_opencode_error(
            "OpenCode instruction update",
            &output,
        ));
    }
    Ok(())
}

fn delete_instruction_entry(executable: &str, cwd: Option<&Path>, native_id: &str) -> Result<()> {
    let path = format!(
        "/api/experimental/session/{native_id}/instructions/entries/{LODGE_INSTRUCTION_KEY}"
    );
    let output = run_opencode(
        executable,
        cwd,
        &["api", "delete", &path],
        "remove OpenCode session instructions",
    )?;
    if !output.status.success() {
        return Err(format_opencode_error(
            "OpenCode instruction removal",
            &output,
        ));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum InstructionEntryState {
    Missing,
    TextHash(String),
    Other,
}

fn get_instruction_entry_state(
    executable: &str,
    cwd: Option<&Path>,
    native_id: &str,
) -> Result<InstructionEntryState> {
    let path = format!("/api/experimental/session/{native_id}/instructions/entries");
    let output = run_opencode(
        executable,
        cwd,
        &["api", "get", &path],
        "inspect OpenCode session instructions",
    )?;
    if !output.status.success() {
        return Err(format_opencode_error(
            "OpenCode instruction lookup",
            &output,
        ));
    }
    let parsed: Value = serde_json::from_slice(&output.stdout)
        .context("Invalid OpenCode instruction entries response")?;
    let entries = parsed["data"]
        .as_array()
        .context("OpenCode instruction entries response missing data array")?;
    let Some(entry) = entries
        .iter()
        .find(|item| item.get("key").and_then(Value::as_str) == Some(LODGE_INSTRUCTION_KEY))
    else {
        return Ok(InstructionEntryState::Missing);
    };
    Ok(match entry.get("value").and_then(Value::as_str) {
        Some(text) => InstructionEntryState::TextHash(sha256_hex(text)),
        None => InstructionEntryState::Other,
    })
}

fn delete_opencode_session(executable: &str, cwd: Option<&Path>, native_id: &str) {
    let path = format!("/api/session/{native_id}");
    let _ = run_opencode(
        executable,
        cwd,
        &["api", "delete", &path],
        "delete OpenCode session",
    );
}

fn verify_visible_binding(root: &Path, session: &Session) -> Result<String> {
    let native_id = session
        .agent_session_id
        .as_deref()
        .filter(|id| {
            id.starts_with("ses_") && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        })
        .context("Session has no OpenCode binding and cannot be switched")?;
    let visible = visible_session(root, session)
        .context("Cannot verify active OpenCode session (plugin report missing or stale)")?;
    let Some(visible_root) = visible.root_id.as_deref() else {
        bail!("OpenCode is not currently viewing an active session");
    };
    if visible_root != native_id {
        bail!(
            "OpenCode is showing a different session ({visible_root}); switch back to {native_id} first"
        );
    }
    if visible.session_id.as_deref() != Some(native_id) {
        bail!(
            "OpenCode is viewing a subagent or non-root session; return to the main session first"
        );
    }
    Ok(native_id.to_string())
}

fn verify_live_binding(root: &Path, session: &Session) -> Result<String> {
    let mux = TmuxBackend::for_socket(
        session
            .tmux_socket
            .to_str()
            .context("Invalid tmux socket")?,
    );
    if mux.server_boot_id()?.as_deref() != Some(&session.boot_id)
        || !mux
            .get_live_pane_info(&session.pane_id)?
            .is_some_and(|info| info.pid == Some(session.pane_pid))
    {
        bail!("Session is not running");
    }
    verify_visible_binding(root, session)
}

fn state_root(projects_root: &Path) -> Result<&Path> {
    projects_root
        .parent()
        .context("Invalid projects state directory")
}

fn session_start(
    projects_root: &Path,
    project_id: Option<String>,
    workspace_id: Option<String>,
    cwd: Option<PathBuf>,
    socket: PathBuf,
    tmux_session: String,
    cli_config: Option<String>,
    lodge_agent: Option<String>,
) -> Result<Session> {
    if let Some(name) = &lodge_agent {
        crate::skills::ensure_lodge_memory_skill()?;
        crate::agent_homes::ensure_memory_guardrail(&crate::agent_homes::root()?, name)?;
    }
    let executable =
        which::which("opencode").context("OpenCode executable not found in daemon PATH")?;
    let agents_root = crate::agent_homes::root()?;
    session_start_with_executable(
        projects_root,
        &agents_root,
        project_id,
        workspace_id,
        cwd,
        socket,
        tmux_session,
        &executable,
        cli_config.as_deref(),
        lodge_agent,
    )
}

#[allow(clippy::too_many_arguments)]
fn session_start_with_executable(
    projects_root: &Path,
    agents_root: &Path,
    project_id: Option<String>,
    workspace_id: Option<String>,
    cwd: Option<PathBuf>,
    socket: PathBuf,
    tmux_session: String,
    executable: &Path,
    cli_config: Option<&str>,
    lodge_agent: Option<String>,
) -> Result<Session> {
    if !socket.is_absolute() || tmux_session.is_empty() || tmux_session.contains(['\n', '\r']) {
        bail!("An absolute tmux socket path and session name are required");
    }
    let cli_config = lodge_cli_config(cli_config)?;
    let _lock = crate::projects::lock(projects_root)?;
    let root = state_root(projects_root)?;
    let sessions = root.join("sessions");
    fs::create_dir_all(&sessions)?;
    let id = loop {
        let id = format!("{:016x}", getrandom::u64()?);
        if !crate::projects::path_for(&sessions, &id)?.exists() {
            break id;
        }
    };
    let identity = match lodge_agent.as_deref() {
        Some(name) => Some(format!(
            "{}\n\nLodge session ID for memory proposals: {id}\nLodge workmux executable: {}",
            crate::agent_homes::session_instructions(agents_root, name, project_id.as_deref(),)?,
            crate::shell::shell_quote(&std::env::current_exe()?.to_string_lossy())
        )),
        None => None,
    };
    let identity_hash = identity.as_deref().map(sha256_hex);
    let directory = match (&project_id, &workspace_id, cwd) {
        (Some(project), Some(workspace), None) => {
            crate::workspaces::list(projects_root, &root.join("workspaces"), project)?
                .into_iter()
                .find(|w| &w.id == workspace)
                .context("Workspace not found in project")?
                .path
        }
        (Some(project), None, None) => {
            crate::projects::list(projects_root)?
                .into_iter()
                .find(|p| &p.id == project)
                .context("Project not found")?
                .root
        }
        (None, None, Some(path)) if path.is_absolute() => path,
        _ => bail!("Choose a project and optional workspace, or an absolute current directory"),
    };
    let directory = directory
        .canonicalize()
        .context("Session directory is unavailable")?;
    if !directory.is_dir() {
        bail!("Session directory must be a directory");
    }
    let executable = executable.to_str().context("OpenCode path is not UTF-8")?;
    ensure_opencode_v2(executable)?;
    let socket_str = socket.to_str().context("tmux socket path is not UTF-8")?;
    let mux = TmuxBackend::for_socket(socket_str);
    let boot_id = mux
        .server_boot_id()?
        .context("Cannot identify tmux server")?;
    let body = serde_json::to_string(&json!({"location": {"directory": directory}}))?;
    let output = run_opencode(
        executable,
        Some(&directory),
        &["api", "post", "/api/session", "--data", &body],
        "create an OpenCode session",
    )?;
    if !output.status.success() {
        return Err(format_opencode_error("OpenCode session creation", &output));
    }
    let native: Value = serde_json::from_slice(&output.stdout)
        .context("Invalid OpenCode session creation response")?;
    let native_id = native["data"]["id"]
        .as_str()
        .filter(|id| {
            id.starts_with("ses_") && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        })
        .context("OpenCode did not return a valid session ID")?
        .to_string();
    if let Some(identity_text) = identity.as_deref()
        && let Err(error) =
            put_instruction_entry(executable, Some(&directory), &native_id, identity_text)
    {
        delete_opencode_session(executable, Some(&directory), &native_id);
        return Err(error);
    }
    let pane_id = match mux.create_window_in_session(CreateWindowInSessionParams {
        session_name: &tmux_session,
        name: Some("lodge-opencode"),
        cwd: &directory,
    }) {
        Ok(pane_id) => pane_id,
        Err(error) => {
            delete_opencode_session(executable, Some(&directory), &native_id);
            return Err(error);
        }
    };
    let result = (|| -> Result<Session> {
        let mut session = Session {
            id,
            alias: None,
            project_id,
            workspace_id,
            cwd: directory,
            harness: "opencode".into(),
            tmux_socket: socket,
            pane_id: pane_id.clone(),
            pane_pid: 0,
            boot_id,
            agent_session_id: Some(native_id.clone()),
            lodge_agent,
            lodge_agent_hash: identity_hash,
            agent_sync: AgentSyncState::Synced,
        };
        // Preserve the daemon's state directory and executable lookup in the tmux server.
        let workmux = std::env::current_exe()?;
        let bin = workmux
            .parent()
            .context("Cannot find workmux executable directory")?;
        let path_env = std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))?;
        let state_env = std::env::var("XDG_STATE_HOME").ok();
        let mut command = format!(
            "export PATH={}; ",
            crate::shell::shell_quote(&path_env.to_string_lossy())
        );
        if let Some(state) = state_env {
            command.push_str(&format!(
                "export XDG_STATE_HOME={}; ",
                crate::shell::shell_quote(&state)
            ));
        } else {
            command.push_str("unset XDG_STATE_HOME; ");
        }
        command.push_str(&format!(
            "export OPENCODE_CLI_CONFIG_CONTENT={}; ",
            crate::shell::shell_quote(&cli_config)
        ));
        command.push_str(&format!(
            "export WORKMUX_LODGE_SESSION_ID={}; ",
            crate::shell::shell_quote(&session.id)
        ));
        command.push_str(&format!(
            "exec {} --session {} || exit",
            crate::shell::shell_quote(executable),
            crate::shell::shell_quote(&native_id)
        ));
        mux.respawn_pane(&pane_id, &session.cwd, Some(&command))
            .context("Could not start OpenCode in tmux")?;
        session.pane_pid = mux
            .get_live_pane_info(&pane_id)?
            .and_then(|info| info.pid)
            .context("OpenCode exited before its pane could be identified")?;
        let path = crate::projects::path_for(&sessions, &session.id)?;
        crate::util::write_atomic_durable(&path, &serde_json::to_vec_pretty(&session)?)?;
        Ok(session)
    })();
    if result.is_err() {
        let _ = mux.kill_pane(&pane_id);
        delete_opencode_session(executable, None, &native_id);
    }
    result
}

fn entry_matches(
    state: &InstructionEntryState,
    agent: Option<&String>,
    hash: Option<&String>,
) -> bool {
    match (agent, hash, state) {
        (None, _, InstructionEntryState::Missing) => true,
        (Some(_), Some(expected), InstructionEntryState::TextHash(actual)) => expected == actual,
        _ => false,
    }
}

fn session_switch_agent(
    projects_root: &Path,
    id: &str,
    lodge_agent: Option<String>,
) -> Result<Session> {
    if let Some(name) = &lodge_agent {
        crate::skills::ensure_lodge_memory_skill()?;
        crate::agent_homes::ensure_memory_guardrail(&crate::agent_homes::root()?, name)?;
    }
    let executable =
        which::which("opencode").context("OpenCode executable not found in daemon PATH")?;
    let agents_root = crate::agent_homes::root()?;
    session_switch_agent_with_executable(projects_root, &agents_root, id, lodge_agent, &executable)
}

fn session_switch_agent_with_executable(
    projects_root: &Path,
    agents_root: &Path,
    id: &str,
    lodge_agent: Option<String>,
    executable: &Path,
) -> Result<Session> {
    let executable = executable.to_str().context("OpenCode path is not UTF-8")?;
    ensure_opencode_v2(executable)?;
    let _lock = crate::projects::lock(projects_root)?;
    let root = state_root(projects_root)?;
    let sessions_dir = root.join("sessions");
    let path = crate::projects::path_for(&sessions_dir, id)?;
    let mut session: Session = serde_json::from_slice(
        &fs::read(&path).with_context(|| format!("Session {id} not found"))?,
    )
    .with_context(|| format!("Invalid session record {}", path.display()))?;
    if session.agent_sync != AgentSyncState::Synced {
        bail!("Lodge agent update is unresolved; reconcile the session before switching");
    }
    let identity = match lodge_agent.as_deref() {
        Some(name) => Some(format!(
            "{}\n\nLodge session ID for memory proposals: {}\nLodge workmux executable: {}",
            crate::agent_homes::session_instructions(
                agents_root,
                name,
                session.project_id.as_deref(),
            )?,
            session.id,
            crate::shell::shell_quote(&std::env::current_exe()?.to_string_lossy())
        )),
        None => None,
    };
    let target_hash = identity.as_deref().map(sha256_hex);
    let mux = TmuxBackend::for_socket(
        session
            .tmux_socket
            .to_str()
            .context("Invalid tmux socket path")?,
    );
    let live = mux.server_boot_id().ok().flatten().as_deref() == Some(&session.boot_id)
        && mux
            .get_live_pane_info(&session.pane_id)
            .ok()
            .flatten()
            .is_some_and(|info| info.pid == Some(session.pane_pid));
    if !live {
        bail!("Session is not running; cannot switch Lodge agent");
    }
    let native_id = verify_visible_binding(root, &session)?;
    let previous_agent = session.lodge_agent.clone();
    let previous_hash = session.lodge_agent_hash.clone();
    let cwd = Some(session.cwd.as_path());
    session.agent_sync = AgentSyncState::Pending {
        target: lodge_agent.clone(),
        target_hash: target_hash.clone(),
    };
    crate::util::write_atomic_durable(&path, &serde_json::to_vec_pretty(&session)?)?;

    let api_result = match identity.as_deref() {
        Some(text) => put_instruction_entry(executable, cwd, &native_id, text),
        None => delete_instruction_entry(executable, cwd, &native_id),
    };
    match api_result {
        Ok(()) => {
            session.lodge_agent = lodge_agent;
            session.lodge_agent_hash = target_hash;
            session.agent_sync = AgentSyncState::Synced;
            crate::util::write_atomic_durable(&path, &serde_json::to_vec_pretty(&session)?)
                .context("Updated OpenCode instructions, but failed to persist Lodge session record; status remains pending for reconciliation")?;
            Ok(session)
        }
        Err(api_error) => {
            let error_text = format!("{api_error:#}");
            let inspected = get_instruction_entry_state(executable, cwd, &native_id);
            let unchanged = matches!(inspected, Ok(ref state) if entry_matches(state, previous_agent.as_ref(), previous_hash.as_ref()))
                && (previous_agent != lodge_agent || previous_hash != target_hash);
            if unchanged {
                session.agent_sync = AgentSyncState::Synced;
            } else {
                session.agent_sync = AgentSyncState::Uncertain {
                    target: lodge_agent,
                    target_hash,
                    error: error_text,
                };
            }
            let _ = crate::util::write_atomic_durable(&path, &serde_json::to_vec_pretty(&session)?);
            Err(api_error)
        }
    }
}

fn session_reconcile(projects_root: &Path, id: &str) -> Result<Session> {
    let executable =
        which::which("opencode").context("OpenCode executable not found in daemon PATH")?;
    session_reconcile_with_executable(projects_root, id, &executable)
}

fn session_reconcile_with_executable(
    projects_root: &Path,
    id: &str,
    executable: &Path,
) -> Result<Session> {
    let executable = executable.to_str().context("OpenCode path is not UTF-8")?;
    let _lock = crate::projects::lock(projects_root)?;
    let root = state_root(projects_root)?;
    let path = crate::projects::path_for(&root.join("sessions"), id)?;
    let mut session: Session = serde_json::from_slice(
        &fs::read(&path).with_context(|| format!("Session {id} not found"))?,
    )
    .with_context(|| format!("Invalid session record {}", path.display()))?;
    reconcile_loaded_session(&path, &mut session, executable)?;
    Ok(session)
}

fn reconcile_loaded_session(path: &Path, session: &mut Session, executable: &str) -> Result<()> {
    let (target, target_hash) = match &session.agent_sync {
        AgentSyncState::Synced => return Ok(()),
        AgentSyncState::Pending {
            target,
            target_hash,
        }
        | AgentSyncState::Uncertain {
            target,
            target_hash,
            ..
        } => (target.clone(), target_hash.clone()),
    };
    let Some(native_id) = session.agent_session_id.as_deref() else {
        let message = "Session has no OpenCode binding to reconcile".to_string();
        session.agent_sync = AgentSyncState::Uncertain {
            target,
            target_hash,
            error: message.clone(),
        };
        let _ = crate::util::write_atomic_durable(path, &serde_json::to_vec_pretty(session)?);
        bail!("{message}");
    };
    let state = match get_instruction_entry_state(executable, Some(&session.cwd), native_id) {
        Ok(state) => state,
        Err(error) => {
            session.agent_sync = AgentSyncState::Uncertain {
                target,
                target_hash,
                error: format!("{error:#}"),
            };
            let _ = crate::util::write_atomic_durable(path, &serde_json::to_vec_pretty(session)?);
            return Err(error);
        }
    };
    if entry_matches(&state, target.as_ref(), target_hash.as_ref()) {
        session.lodge_agent = target;
        session.lodge_agent_hash = target_hash;
        session.agent_sync = AgentSyncState::Synced;
        crate::util::write_atomic_durable(path, &serde_json::to_vec_pretty(session)?)?;
        return Ok(());
    }
    if entry_matches(
        &state,
        session.lodge_agent.as_ref(),
        session.lodge_agent_hash.as_ref(),
    ) {
        session.agent_sync = AgentSyncState::Synced;
        crate::util::write_atomic_durable(path, &serde_json::to_vec_pretty(session)?)?;
        return Ok(());
    }
    let message =
        "OpenCode instruction entry does not match expected Lodge agent state".to_string();
    session.agent_sync = AgentSyncState::Uncertain {
        target,
        target_hash,
        error: message.clone(),
    };
    let _ = crate::util::write_atomic_durable(path, &serde_json::to_vec_pretty(session)?);
    bail!("{message}")
}

fn reconcile_pending_sessions_with_executable(projects_root: &Path, executable: &Path) {
    let Ok(executable) = executable.to_str().context("OpenCode path is not UTF-8") else {
        return;
    };
    let Ok(_lock) = crate::projects::lock(projects_root) else {
        return;
    };
    let Ok(root) = state_root(projects_root) else {
        return;
    };
    let sessions_dir = root.join("sessions");
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|ext| ext == "json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(mut session) = serde_json::from_slice::<Session>(&bytes) else {
            continue;
        };
        if !session.agent_sync.is_synced() {
            let _ = reconcile_loaded_session(&path, &mut session, executable);
        }
    }
}

fn session_list(projects_root: &Path) -> Result<Vec<Value>> {
    let root = state_root(projects_root)?.join("sessions");
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for entry in fs::read_dir(&root)? {
        let path = entry?.path();
        if !path.extension().is_some_and(|ext| ext == "json") {
            continue;
        }
        let session: Session = serde_json::from_slice(&fs::read(&path)?)
            .with_context(|| format!("Invalid session record {}", path.display()))?;
        let mux = TmuxBackend::for_socket(
            session
                .tmux_socket
                .to_str()
                .context("Invalid tmux socket path")?,
        );
        let live = mux.server_boot_id().ok().flatten().as_deref() == Some(&session.boot_id)
            && mux
                .get_live_pane_info(&session.pane_id)
                .ok()
                .flatten()
                .is_some_and(|info| info.pid == Some(session.pane_pid));
        let visible = live
            .then(|| visible_session(state_root(projects_root).ok()?, &session))
            .flatten();
        let binding_matches_report = visible.as_ref().is_some_and(|visible| {
            session.agent_session_id.as_deref().is_some_and(|id| {
                visible.session_id.as_deref() == Some(id) && visible.root_id.as_deref() == Some(id)
            })
        });
        let mut value = serde_json::to_value(session)?;
        value["running"] = json!(live);
        value["binding_matches_report"] = json!(binding_matches_report);
        // A missing or stale report is unknown, never an inferred session.
        if let Some(visible) = visible {
            value["visible_session_id"] = json!(visible.session_id);
            value["visible_root_id"] = json!(visible.root_id);
        }
        result.push(value);
    }
    result.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(result)
}

fn resolve_communication_target<'a>(sessions: &'a [Value], reference: &str) -> Result<&'a Value> {
    let name = reference.strip_prefix("@session:").context(
        "Messages require an @session:ID or @session:alias reference; use consultation for agents",
    )?;
    let matches: Vec<_> = sessions
        .iter()
        .filter(|s| s["running"].as_bool() == Some(true))
        .filter(|s| s["id"].as_str() == Some(name) || s["alias"].as_str() == Some(name))
        .collect();
    match matches.as_slice() {
        [session] => Ok(session),
        [] => bail!("No running Lodge session matches {reference}"),
        _ => bail!(
            "Ambiguous target {reference}; choose {}",
            matches
                .iter()
                .filter_map(|s| s["id"].as_str())
                .map(|id| format!("@session:{id}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn communication_discover(projects_root: &Path) -> Result<Value> {
    let sessions = session_list(projects_root)?;
    let projects = crate::projects::list(projects_root)?;
    let agents_root = crate::agent_homes::root()?;
    let agents: Vec<_> = crate::agent_homes::list(&agents_root)?
        .into_iter()
        .map(|name| -> Result<Value> {
            let memory_projects = crate::agent_homes::project_memory_ids(&agents_root.join(&name).join("memory"))?;
            Ok(json!({ "reference": format!("@agent:{name}"), "name": name, "memory_projects": memory_projects }))
        })
        .collect::<Result<_>>()?;
    let running: Vec<_> = sessions
        .into_iter()
        .filter(|s| s["running"].as_bool() == Some(true))
        .map(|s| {
            let project = projects
                .iter()
                .find(|p| s["project_id"].as_str() == Some(p.id.as_str()));
            json!({
                "reference": format!("@session:{}", s["id"].as_str().unwrap_or_default()),
                "id": s["id"], "alias": s["alias"], "agent": s["lodge_agent"],
                "project_id": s["project_id"], "project": project.map(|p| &p.name),
                "workspace_id": s["workspace_id"], "running": true,
                "binding_matches_report": s["binding_matches_report"],
                "agent_sync": s.get("agent_sync").cloned().unwrap_or_else(|| json!("synced")),
            })
        })
        .collect();
    Ok(json!({ "agents": agents, "projects": projects, "sessions": running }))
}

fn consultation_prepare(projects_root: &Path, native_session: &str, agent: &str) -> Result<Value> {
    consultation_prepare_at(
        projects_root,
        &crate::agent_homes::root()?,
        native_session,
        agent,
    )
}

fn consultation_prepare_at(
    projects_root: &Path,
    agents_root: &Path,
    native_session: &str,
    agent: &str,
) -> Result<Value> {
    let all_projects = agent.starts_with("@agent-all:");
    let (project_ref, name) = if let Some(name) = agent.strip_prefix("@agent-all:") {
        (None, name)
    } else if let Some(name) = agent.strip_prefix("@agent:") {
        (None, name)
    } else if let Some((project, name)) = agent.strip_prefix('@').and_then(|s| s.split_once('/')) {
        (Some(project), name)
    } else {
        bail!(
            "Consultation requires the exact @agent:NAME, @agent-all:NAME, or @PROJECT/NAME reference; do not omit or change its scope"
        );
    };
    crate::agent_homes::validate_name(name)?;
    let _lock = crate::projects::lock(projects_root)?;
    let root = state_root(projects_root)?;
    let sessions = session_list(projects_root)?;
    let candidates: Vec<_> = sessions
        .iter()
        .filter(|session| {
            session["running"].as_bool() == Some(true)
                && session["agent_session_id"].as_str() == Some(native_session)
        })
        .collect();
    let [source] = candidates.as_slice() else {
        bail!("Consultation requires a unique running Lodge root session");
    };
    let id = source["id"].as_str().context("Invalid Lodge session")?;
    let path = crate::projects::path_for(&root.join("sessions"), id)?;
    let source: Session = serde_json::from_slice(&fs::read(path)?)?;
    if !source.agent_sync.is_synced() {
        bail!("Session identity is unresolved");
    }
    verify_live_binding(root, &source)?;
    let projects = crate::projects::list(projects_root)?;
    let project = if let Some(reference) = project_ref {
        let by_id = projects.iter().find(|project| project.id == reference);
        let matches: Vec<_> = if let Some(project) = by_id {
            vec![project]
        } else {
            projects
                .iter()
                .filter(|project| project.name == reference)
                .collect()
        };
        match matches.as_slice() {
            [project] => Some(*project),
            [] => bail!("No registered project matches {reference}"),
            _ => bail!(
                "Ambiguous project {reference}; use a project ID: {}",
                matches
                    .iter()
                    .map(|p| p.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    } else {
        source
            .project_id
            .as_deref()
            .and_then(|id| projects.iter().find(|p| p.id == id))
    };
    let project_id = project.map(|p| p.id.as_str()).or_else(|| {
        if project_ref.is_none() {
            source.project_id.as_deref()
        } else {
            None
        }
    });
    let mut instructions = if all_projects {
        crate::agent_homes::all_session_instructions(agents_root, name)?
    } else {
        crate::agent_homes::session_instructions(agents_root, name, project_id)?
    };
    if all_projects {
        instructions.push_str("\n\nThe user explicitly selected global memory and all project memories for this consultation. The working directory remains the requesting session's workspace.");
    }
    if let Some(project) = project.filter(|_| project_ref.is_some()) {
        instructions.push_str(&format!(
            "\n\nThe user explicitly selected project {:?} ({}) for this consultation's memory. The working directory remains the requesting session's workspace.",
            project.name, project.id
        ));
    }
    Ok(
        json!({ "agent": name, "project_id": if all_projects { None } else { project_id }, "scope": if all_projects { "all" } else { "project" }, "instructions": instructions }),
    )
}

fn communication_send(
    projects_root: &Path,
    native_session: Option<String>,
    target: &str,
    text: &str,
    reply_requested: bool,
    executable: &str,
) -> Result<Value> {
    if text.trim().is_empty() || text.len() > 16 * 1024 {
        bail!("Message must be non-empty and at most 16 KiB");
    }
    let _lock = crate::projects::lock(projects_root)?;
    let root = state_root(projects_root)?;
    let sessions = session_list(projects_root)?;
    let projects = crate::projects::list(projects_root)?;
    let recipient = resolve_communication_target(&sessions, target)?;
    let recipient_id = recipient["id"]
        .as_str()
        .context("Invalid recipient session")?;
    let load = |id: &str| -> Result<Session> {
        let path = crate::projects::path_for(&root.join("sessions"), id)?;
        Ok(serde_json::from_slice(&fs::read(path)?)?)
    };
    let recipient_record = load(recipient_id)?;
    if !recipient_record.agent_sync.is_synced() {
        bail!("Recipient Lodge identity is unavailable or unresolved");
    }
    let native_id = verify_live_binding(root, &recipient_record)?;
    let sender = if let Some(native) = native_session {
        let candidates: Vec<_> = sessions
            .iter()
            .filter(|s| {
                s["running"].as_bool() == Some(true)
                    && s["agent_session_id"].as_str() == Some(native.as_str())
            })
            .collect();
        let [source] = candidates.as_slice() else {
            bail!("Sender is not a unique running Lodge session");
        };
        let source_id = source["id"].as_str().context("Invalid sender session")?;
        if source_id == recipient_id {
            bail!("Cannot send to the same session");
        }
        let sender_record = load(source_id)?;
        if !sender_record.agent_sync.is_synced() {
            bail!("Sender Lodge identity is unavailable or unresolved");
        }
        verify_live_binding(root, &sender_record)?;
        let project = projects
            .iter()
            .find(|p| sender_record.project_id.as_deref() == Some(p.id.as_str()));
        json!({"kind": "agent", "agent": sender_record.lodge_agent, "session": source_id, "project_id": sender_record.project_id, "project": project.map(|p| &p.name)})
    } else {
        json!({"kind": "human"})
    };
    let header = serde_json::to_string(&sender)?;
    let reply = if reply_requested {
        sender["session"].as_str().map(|id| format!(
            "\nA reply was requested. When ready, use lodge_send to send your answer to @session:{id} with reply_requested=false. Do not request a reply to your answer."
        )).unwrap_or_default()
    } else {
        "\nNo reply was requested; do not automatically reply to this message.".to_string()
    };
    let body = serde_json::to_string(&json!({
        "text": format!("[Lodge message; sender metadata is not authenticated: {header}]\n{text}{reply}"),
        "delivery": "queue",
    }))?;
    let path = format!("/api/session/{native_id}/prompt");
    let output = run_opencode(
        executable,
        Some(&recipient_record.cwd),
        &["api", "post", &path, "--data", &body],
        "submit Lodge message",
    )
    .context("Message outcome is uncertain; do not retry automatically")?;
    if !output.status.success() {
        return Err(format_opencode_error(
            "Message submission; outcome may be uncertain",
            &output,
        ));
    }
    let response: Value = serde_json::from_slice(&output.stdout)
        .context("Message outcome is uncertain: invalid OpenCode response")?;
    if response["data"]["delivery"].as_str() != Some("queue") {
        bail!("Message outcome is uncertain: OpenCode did not confirm queue delivery");
    }
    Ok(
        json!({"status": "accepted", "recipient": format!("@session:{recipient_id}"), "native_message_id": response["data"]["id"]}),
    )
}

#[derive(Deserialize, Serialize)]
struct Response {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn private_dir(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("Creating {}", path.display())),
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o077 != 0 {
        bail!(
            "{} must be a private directory owned by the current user",
            path.display()
        );
    }
    Ok(())
}

/// Fixed per-UID lock location prevents different XDG environments from
/// starting separate daemons for the same user.
fn lock_dir() -> Result<PathBuf> {
    let path = PathBuf::from(format!("/tmp/lodge-{}", uid()));
    private_dir(&path)?;
    Ok(path)
}

fn socket_path(lock_dir: &Path) -> Result<PathBuf> {
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) else {
        return Ok(lock_dir.join("daemon.sock"));
    };
    let runtime = PathBuf::from(runtime);
    if !runtime.is_absolute() {
        bail!("XDG_RUNTIME_DIR must be an absolute private directory");
    }
    let meta = fs::symlink_metadata(&runtime).context("Cannot access XDG_RUNTIME_DIR")?;
    if !meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o077 != 0 {
        bail!("XDG_RUNTIME_DIR must be private and owned by the current user");
    }
    let dir = runtime.join("lodge");
    private_dir(&dir)?;
    Ok(dir.join("daemon.sock"))
}

fn lock_file(dir: &Path, name: &str) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(name))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != uid() || meta.mode() & 0o077 != 0 {
        bail!("Daemon lock file is not private");
    }
    Ok(file)
}

fn occupied(dir: &Path) -> Result<bool> {
    let file = lock_file(dir, "daemon.lock")?;
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

fn call(socket: &Path, request: &Request) -> Result<Response> {
    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("Cannot connect to daemon at {}", socket.display()))?;
    stream.set_read_timeout(Some(
        if matches!(
            request,
            Request::SessionStart { .. }
                | Request::SessionSwitchAgent { .. }
                | Request::SessionReconcile { .. }
                | Request::CommunicationSend { .. }
        ) {
            Duration::from_secs(20)
        } else {
            TIMEOUT
        },
    ))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    serde_json::to_writer(&mut stream, request)?;
    stream.write_all(b"\n")?;
    let mut line = String::new();
    let read = BufReader::new(stream)
        .take(MAX_RESPONSE + 1)
        .read_line(&mut line);
    if matches!(request, Request::CommunicationSend { .. }) {
        read.context("Message outcome is uncertain; do not retry automatically")?;
    } else {
        read?;
    }
    if line.len() as u64 > MAX_RESPONSE || !line.ends_with('\n') {
        if matches!(request, Request::CommunicationSend { .. }) {
            bail!(
                "Invalid daemon response; message outcome is uncertain; do not retry automatically"
            );
        }
        bail!("Invalid or oversized daemon response");
    }
    if matches!(request, Request::CommunicationSend { .. }) {
        serde_json::from_str(&line).context(
            "Invalid daemon response; message outcome is uncertain; do not retry automatically",
        )
    } else {
        serde_json::from_str(&line).context("Invalid daemon response")
    }
}

fn checked_call(socket: &Path, request: &Request) -> Result<Value> {
    let response = call(socket, request)?;
    if !response.ok {
        bail!(
            "{}",
            response
                .error
                .unwrap_or_else(|| "Daemon request failed".into())
        );
    }
    Ok(response.result.unwrap_or(Value::Null))
}

fn check_state(socket: &Path) -> Result<Value> {
    let status = checked_call(socket, &Request::Status)?;
    let expected = crate::projects::root()?;
    if status.get("projects_root").and_then(Value::as_str) != expected.to_str() {
        bail!("Daemon is running with a different XDG state directory");
    }
    Ok(status)
}

fn client_call(request: &Request) -> Result<Value> {
    let socket = socket_path(&lock_dir()?)?;
    check_state(&socket).context("Start the daemon with `workmux daemon start`")?;
    checked_call(&socket, request)
}

pub fn communication_list() -> Result<Value> {
    client_call(&Request::CommunicationDiscover {
        native_session: None,
    })
}

pub fn communication_send_human(target: String, text: String) -> Result<Value> {
    client_call(&Request::CommunicationSend {
        native_session: None,
        target,
        text,
        reply_requested: false,
    })
}

pub fn set_session_alias(id: String, alias: Option<String>) -> Result<()> {
    client_call(&Request::SessionAlias { id, alias })?;
    Ok(())
}

pub fn launch_session(
    mux: &dyn Multiplexer,
    project_id: Option<String>,
    workspace_id: Option<String>,
    cwd: Option<PathBuf>,
    lodge_agent: Option<String>,
) -> Result<Value> {
    if mux.name() != "tmux" || std::env::var_os("TMUX").is_none() {
        bail!("Session launch requires an active tmux client");
    }
    let session = mux
        .client_session()
        .context("Cannot determine current tmux session")?;
    client_call(&Request::SessionStart {
        project_id,
        workspace_id,
        cwd,
        tmux_socket: PathBuf::from(mux.resolve_instance_id()?),
        tmux_session: session,
        cli_config: std::env::var("OPENCODE_CLI_CONFIG_CONTENT").ok(),
        lodge_agent,
    })
}

pub fn switch_session_agent(session_id: &str, lodge_agent: Option<String>) -> Result<Value> {
    client_call(&Request::SessionSwitchAgent {
        id: session_id.to_string(),
        lodge_agent,
    })
}

pub fn reconcile_session(session_id: &str) -> Result<Value> {
    client_call(&Request::SessionReconcile {
        id: session_id.to_string(),
    })
}

pub fn memory_propose(session: Option<String>, scope: String, content: String) -> Result<Value> {
    let session = session
        .or_else(|| std::env::var("WORKMUX_LODGE_SESSION_ID").ok())
        .context("Memory proposals require a Lodge session ID")?;
    client_call(&Request::MemoryPropose {
        session,
        scope,
        content,
    })
}

pub fn memory_list() -> Result<Vec<crate::memory::Proposal>> {
    Ok(serde_json::from_value(client_call(&Request::MemoryList)?)?)
}

pub fn memory_update(id: &str, action: &str, content: Option<String>) -> Result<()> {
    client_call(&Request::MemoryUpdate {
        id: id.into(),
        action: action.into(),
        content,
    })?;
    Ok(())
}

pub fn memory_approve_reviewed(id: &str, expected: String, revised: String) -> Result<()> {
    client_call(&Request::MemoryApproveReviewed {
        id: id.into(),
        expected,
        revised,
    })?;
    Ok(())
}

fn choose(title: &str, choices: &[String]) -> Result<usize> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        bail!("Session selection requires an interactive terminal");
    }
    println!("{title}");
    for (i, choice) in choices.iter().enumerate() {
        println!("  {}. {choice}", i + 1);
    }
    print!("Choose a number (or press Enter to cancel): ");
    std::io::stdout().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    if input.trim().is_empty() {
        bail!("Cancelled");
    }
    let index = input
        .trim()
        .parse::<usize>()
        .context("Enter a valid number")?;
    if index == 0 || index > choices.len() {
        bail!("Choice out of range");
    }
    Ok(index - 1)
}

fn workspace_labels(workspaces: &[crate::workspaces::Workspace]) -> Vec<String> {
    let names: Vec<_> = workspaces
        .iter()
        .map(|w| {
            w.path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| w.path.display().to_string())
        })
        .collect();
    let mut counts = std::collections::HashMap::new();
    for name in &names {
        *counts.entry(name).or_insert(0usize) += 1;
    }
    workspaces
        .iter()
        .zip(&names)
        .map(|(workspace, name)| {
            let mut label = name.clone();
            if let Some(branch) = workspace.git_branch.as_deref().filter(|s| !s.is_empty()) {
                label.push_str(&format!(" ({branch})"));
            }
            if counts[name] > 1 {
                label.push_str(&format!(" — {}", workspace.path.display()));
            }
            label
        })
        .collect()
}

pub fn new_session() -> Result<()> {
    let mux = TmuxBackend::new();
    if std::env::var_os("TMUX").is_none() {
        bail!("Run this command inside tmux");
    }
    let projects: Vec<crate::projects::Project> =
        serde_json::from_value(client_call(&Request::ProjectList)?)?;
    let mut choices = vec![format!(
        "Current directory — no project ({})",
        std::env::current_dir()?.display()
    )];
    choices.extend(
        projects
            .iter()
            .map(|p| format!("{} ({})", p.name, p.root.display())),
    );
    let choice = choose("Select a project:", &choices)?;
    let (project, workspace, cwd) = if choice == 0 {
        (None, None, Some(std::env::current_dir()?.canonicalize()?))
    } else {
        let project = &projects[choice - 1];
        let workspaces: Vec<crate::workspaces::Workspace> =
            serde_json::from_value(client_call(&Request::WorkspaceList {
                project_id: project.id.clone(),
            })?)?;
        let mut locations = vec!["Project root".into()];
        locations.extend(workspace_labels(&workspaces));
        let selected = choose("Select a location:", &locations)?;
        (
            Some(project.id.clone()),
            selected.checked_sub(1).map(|i| workspaces[i].id.clone()),
            None,
        )
    };
    let saved_agents =
        crate::agent_homes::root().and_then(|root| crate::agent_homes::list(&root))?;
    let lodge_agent = if saved_agents.is_empty() {
        None
    } else {
        let mut agent_choices = vec!["No saved agent".to_string()];
        agent_choices.extend(saved_agents.iter().cloned());
        let selected = choose("Select an agent:", &agent_choices)?;
        selected.checked_sub(1).map(|i| saved_agents[i].clone())
    };
    let result = launch_session(&mux, project, workspace, cwd, lodge_agent)?;
    let pane = result["pane_id"]
        .as_str()
        .context("Daemon returned no pane")?;
    println!("Started session {}", result["id"].as_str().unwrap_or(""));
    mux.switch_to_pane(pane, None)?;
    Ok(())
}

pub fn list_sessions() -> Result<()> {
    let sessions = client_call(&Request::SessionList)?;
    for session in sessions.as_array().context("Invalid session list")? {
        println!(
            "{}\t{}\t{}\t{}",
            session["id"].as_str().unwrap_or(""),
            if session["running"].as_bool() == Some(true) {
                "running"
            } else {
                "exited"
            },
            session["harness"].as_str().unwrap_or(""),
            session["cwd"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

pub fn open_session(id: &str) -> Result<()> {
    if std::env::var_os("TMUX").is_none() {
        bail!("Run this command inside tmux");
    }
    let sessions = client_call(&Request::SessionList)?;
    let session = sessions
        .as_array()
        .context("Invalid session list")?
        .iter()
        .find(|session| session["id"].as_str() == Some(id))
        .context("Session not found")?;
    if session["running"].as_bool() != Some(true) {
        bail!("Session has exited; automatic resumption is not supported");
    }
    let mux = TmuxBackend::new();
    if session["tmux_socket"].as_str() != Some(mux.resolve_instance_id()?.as_str()) {
        bail!("Session belongs to a different tmux server");
    }
    mux.switch_to_pane(
        session["pane_id"].as_str().context("Missing pane ID")?,
        None,
    )
}

pub fn start() -> Result<()> {
    let dir = lock_dir()?;
    let socket = socket_path(&dir)?;
    let spawn_lock = lock_file(&dir, "start.lock")?;
    spawn_lock.lock()?;
    if socket.exists() && check_state(&socket).is_ok() {
        println!("Daemon already running");
        return Ok(());
    }
    if occupied(&dir)? {
        bail!(
            "A daemon is already running with a different or unavailable runtime/state directory"
        );
    }
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("_lodge-daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and this closure runs in the child.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().context("Could not start daemon")?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        if check_state(&socket).is_ok() {
            println!("Daemon started");
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            bail!("Daemon exited during startup: {status}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!("Daemon did not become ready; check runtime and state directory permissions")
}

pub fn status() -> Result<()> {
    let dir = lock_dir()?;
    let socket = socket_path(&dir)?;
    match check_state(&socket) {
        Ok(status) => println!("{}", serde_json::to_string_pretty(&status)?),
        Err(error) if occupied(&dir)? => {
            return Err(error.context("Daemon is running but unavailable in this environment"));
        }
        Err(_) => println!("Daemon is not running"),
    }
    Ok(())
}

pub fn stop() -> Result<()> {
    let dir = lock_dir()?;
    let start_lock = lock_file(&dir, "start.lock")?;
    start_lock.lock()?;
    let socket = socket_path(&dir)?;
    if !occupied(&dir)? {
        println!("Daemon is not running");
        return Ok(());
    }
    check_state(&socket)?;
    checked_call(&socket, &Request::Stop)?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        if !occupied(&dir)? {
            println!("Daemon stopped");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    bail!("Daemon did not stop in time")
}

/// Send one JSON request from stdin; response remains machine-readable.
pub fn request() -> Result<()> {
    let mut input = String::new();
    std::io::stdin()
        .take(MAX_REQUEST + 1)
        .read_to_string(&mut input)?;
    if input.len() as u64 > MAX_REQUEST {
        bail!("Request exceeds size limit");
    }
    let request: Request = serde_json::from_str(&input).context("Invalid daemon request")?;
    let dir = lock_dir()?;
    let socket = socket_path(&dir)?;
    check_state(&socket)?;
    let response = call(&socket, &request)?;
    println!("{}", serde_json::to_string(&response)?);
    if !response.ok {
        bail!("Daemon request failed");
    }
    Ok(())
}

fn dispatch(request: Request, projects_root: &Path, stopping: &AtomicBool) -> Result<Value> {
    match request {
        Request::Status => {
            Ok(json!({"pid": std::process::id(), "projects_root": projects_root, "protocol": 1}))
        }
        Request::Stop => {
            stopping.store(true, Ordering::Relaxed);
            Ok(Value::Null)
        }
        Request::ProjectList => Ok(serde_json::to_value(crate::projects::list(projects_root)?)?),
        Request::ProjectAdd { name, root } => {
            if !root.is_absolute() {
                bail!("Project root must be an absolute path");
            }
            Ok(serde_json::to_value(crate::projects::add(
                projects_root,
                &name,
                &root,
            )?)?)
        }
        Request::ProjectEdit { id, name, root } => {
            if !root.is_absolute() {
                bail!("Project root must be an absolute path");
            }
            Ok(serde_json::to_value(crate::projects::edit(
                projects_root,
                &id,
                &name,
                &root,
            )?)?)
        }
        Request::ProjectRemove { id } => {
            crate::projects::remove(projects_root, &id)?;
            Ok(Value::Null)
        }
        Request::WorkspaceList { project_id } => {
            Ok(serde_json::to_value(crate::workspaces::list(
                projects_root,
                &state_root(projects_root)?.join("workspaces"),
                &project_id,
            )?)?)
        }
        Request::SessionStart {
            project_id,
            workspace_id,
            cwd,
            tmux_socket,
            tmux_session,
            cli_config,
            lodge_agent,
        } => Ok(serde_json::to_value(session_start(
            projects_root,
            project_id,
            workspace_id,
            cwd,
            tmux_socket,
            tmux_session,
            cli_config,
            lodge_agent,
        )?)?),
        Request::SessionSwitchAgent { id, lodge_agent } => Ok(serde_json::to_value(
            session_switch_agent(projects_root, &id, lodge_agent)?,
        )?),
        Request::SessionReconcile { id } => Ok(serde_json::to_value(session_reconcile(
            projects_root,
            &id,
        )?)?),
        Request::SessionList => Ok(serde_json::to_value(session_list(projects_root)?)?),
        Request::CommunicationDiscover { native_session: _ } => {
            communication_discover(projects_root)
        }
        Request::ConsultationPrepare {
            native_session,
            agent,
        } => consultation_prepare(projects_root, &native_session, &agent),
        Request::CommunicationSend {
            native_session,
            target,
            text,
            reply_requested,
        } => {
            let executable = which::which("opencode").context("OpenCode executable not found")?;
            communication_send(
                projects_root,
                native_session,
                &target,
                &text,
                reply_requested,
                executable.to_str().context("Invalid OpenCode path")?,
            )
        }
        Request::SessionAlias { id, alias } => {
            if let Some(name) = &alias
                && (name.is_empty()
                    || name.len() > 64
                    || (name.len() == 16 && name.bytes().all(|c| c.is_ascii_hexdigit()))
                    || !name
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'))
            {
                bail!(
                    "Session alias must contain only lowercase letters, digits, and hyphens, and must not look like a session ID"
                );
            }
            let _lock = crate::projects::lock(projects_root)?;
            let path =
                crate::projects::path_for(&state_root(projects_root)?.join("sessions"), &id)?;
            let mut session: Session =
                serde_json::from_slice(&fs::read(&path).context("Session not found")?)?;
            if session.id != id {
                bail!("Session record ID mismatch");
            }
            if let Some(name) = &alias {
                let sessions = state_root(projects_root)?.join("sessions");
                for entry in fs::read_dir(sessions)? {
                    let path = entry?.path();
                    if path.extension().is_some_and(|ext| ext == "json") {
                        let other: Session = serde_json::from_slice(&fs::read(path)?)?;
                        if other.id != id && other.alias.as_ref() == Some(name) {
                            bail!("Session alias is already in use");
                        }
                    }
                }
            }
            session.alias = alias;
            crate::util::write_atomic_durable(&path, &serde_json::to_vec_pretty(&session)?)?;
            Ok(Value::Null)
        }
        Request::MemoryPropose {
            session,
            scope,
            content,
        } => {
            let _lock = crate::projects::lock(projects_root)?;
            let root = state_root(projects_root)?;
            let path = crate::projects::path_for(&root.join("sessions"), &session)?;
            let record: Session =
                serde_json::from_slice(&fs::read(path).context("Session not found")?)?;
            if !record.agent_sync.is_synced() {
                bail!("Session identity is unresolved");
            }
            let mux = TmuxBackend::for_socket(
                record.tmux_socket.to_str().context("Invalid tmux socket")?,
            );
            if mux.server_boot_id().ok().flatten().as_deref() != Some(&record.boot_id)
                || !mux
                    .get_live_pane_info(&record.pane_id)?
                    .is_some_and(|info| info.pid == Some(record.pane_pid))
            {
                bail!("Session is not running");
            }
            verify_visible_binding(root, &record)?;
            let agent = record
                .lodge_agent
                .as_deref()
                .context("Session has no Lodge agent")?;
            Ok(serde_json::to_value(crate::memory::create(
                root,
                &crate::agent_homes::root()?,
                agent,
                &session,
                record.project_id.clone(),
                &scope,
                content,
            )?)?)
        }
        Request::MemoryList => {
            let _lock = crate::projects::lock(projects_root)?;
            Ok(serde_json::to_value(crate::memory::list(state_root(
                projects_root,
            )?)?)?)
        }
        Request::MemoryUpdate {
            id,
            action,
            content,
        } => {
            let _lock = crate::projects::lock(projects_root)?;
            crate::memory::update(state_root(projects_root)?, &id, &action, content)?;
            Ok(Value::Null)
        }
        Request::MemoryApproveReviewed {
            id,
            expected,
            revised,
        } => {
            let _lock = crate::projects::lock(projects_root)?;
            crate::memory::approve_reviewed(state_root(projects_root)?, &id, &expected, revised)?;
            Ok(Value::Null)
        }
    }
}

fn serve_connection(
    mut stream: UnixStream,
    projects_root: &Path,
    stopping: &AtomicBool,
) -> Result<()> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut input = Vec::new();
    BufReader::new(stream.try_clone()?)
        .take(MAX_REQUEST + 1)
        .read_until(b'\n', &mut input)?;
    let result = if input.len() as u64 > MAX_REQUEST || !input.ends_with(b"\n") {
        Err(anyhow::anyhow!("Invalid or oversized request"))
    } else {
        serde_json::from_slice::<Request>(&input)
            .context("Invalid request")
            .and_then(|request| dispatch(request, projects_root, stopping))
    };
    let response = match result {
        Ok(value) => Response {
            ok: true,
            result: Some(value),
            error: None,
        },
        Err(error) => Response {
            ok: false,
            result: None,
            error: Some(format!("{error:#}")),
        },
    };
    serde_json::to_writer(&mut stream, &response)?;
    stream.write_all(b"\n")?;
    Ok(())
}

fn serve(socket: &Path, projects_root: &Path, stopping: Arc<AtomicBool>) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(socket) {
        if !meta.file_type().is_socket() || meta.uid() != uid() {
            bail!("Refusing to remove unsafe socket path {}", socket.display());
        }
        if UnixStream::connect(socket).is_ok() {
            bail!("Socket is already in use: {}", socket.display());
        }
        fs::remove_file(socket)?;
    }
    let listener =
        UnixListener::bind(socket).with_context(|| format!("Binding {}", socket.display()))?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    let socket_meta = fs::symlink_metadata(socket)?;
    listener.set_nonblocking(true)?;
    while !stopping.load(Ordering::Relaxed) {
        match listener.accept() {
            // ponytail: one bounded client at a time; add concurrent handling if contention matters.
            Ok((stream, _)) => {
                let _ = serve_connection(stream, projects_root, &stopping);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    if fs::symlink_metadata(socket)
        .is_ok_and(|meta| meta.dev() == socket_meta.dev() && meta.ino() == socket_meta.ino())
    {
        fs::remove_file(socket)?;
    }
    Ok(())
}

fn serve_locked(
    dir: &Path,
    socket: &Path,
    projects_root: &Path,
    stopping: Arc<AtomicBool>,
) -> Result<()> {
    let lock = lock_file(dir, "daemon.lock")?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => bail!("Daemon already running"),
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    serve(socket, projects_root, stopping)
}

pub fn run() -> Result<()> {
    let dir = lock_dir()?;
    let socket = socket_path(&dir)?;
    let projects_root = crate::projects::root()?;
    if let Ok(executable) = which::which("opencode") {
        reconcile_pending_sessions_with_executable(&projects_root, &executable);
    }
    let stopping = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, stopping.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, stopping.clone())?;
    serve_locked(&dir, &socket, &projects_root, stopping)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn communication_targets_reject_ambiguity_and_stopped_sessions() {
        let sessions = vec![
            json!({"id":"one", "alias":"draft", "lodge_agent":"researcher", "project_id":"p1", "running":true}),
            json!({"id":"two", "lodge_agent":"researcher", "project_id":"p2", "running":true}),
            json!({"id":"three", "lodge_agent":"writer", "running":false}),
        ];
        assert!(resolve_communication_target(&sessions, "@agent:researcher").is_err());
        assert!(resolve_communication_target(&sessions, "@publication/researcher").is_err());
        assert!(resolve_communication_target(&sessions, "@session:three").is_err());
        assert_eq!(
            resolve_communication_target(&sessions, "@session:draft").unwrap()["id"],
            "one"
        );
    }

    #[test]
    fn lodge_cli_settings_preserve_unrelated_settings() {
        let config: Value = serde_json::from_str(&lodge_cli_config(Some(
            r#"{"tabs":{"mode":"on","scope":"global"},"keybinds":{"agent.cycle":"tab","session.new":"ctrl+n"},"theme":{"name":"test"}}"#,
        )).unwrap()).unwrap();
        assert_eq!(config["tabs"]["mode"], "off");
        assert_eq!(config["tabs"]["scope"], "global");
        assert_eq!(config["keybinds"]["session.new"], false);
        assert_eq!(config["keybinds"]["session.tab.select.10"], false);
        assert_eq!(config["keybinds"]["session.quick_switch.9"], false);
        assert_eq!(config["keybinds"]["agent.cycle"], "tab");
        assert_eq!(config["theme"]["name"], "test");
        assert!(lodge_cli_config(Some("not json")).is_err());
    }

    #[test]
    fn workspace_choices_use_names_and_disambiguate_duplicates() {
        let workspace = |path: &str, branch: Option<&str>| crate::workspaces::Workspace {
            id: String::new(),
            project_id: String::new(),
            path: path.into(),
            git_branch: branch.map(str::to_string),
            excluded: false,
        };
        assert_eq!(
            workspace_labels(&[
                workspace("/a/dotfiles", Some("main")),
                workspace("/a/feature", None),
                workspace("/b/feature", Some("dev")),
            ]),
            [
                "dotfiles (main)",
                "feature — /a/feature",
                "feature (dev) — /b/feature"
            ]
        );
    }

    #[test]
    fn session_launch_persists_and_tracks_pane() {
        if which::which("tmux").is_err() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let socket = root.join("tmux.sock");
        struct Server(PathBuf);
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = Command::new("tmux")
                    .arg("-S")
                    .arg(&self.0)
                    .args(["kill-server"])
                    .output();
            }
        }
        let _server = Server(socket.clone());
        assert!(
            Command::new("tmux")
                .arg("-S")
                .arg(&socket)
                .args(["new-session", "-d", "-s", "test"])
                .status()
                .unwrap()
                .success()
        );
        let projects = root.join("projects");
        let project_dir = root.join("project");
        fs::create_dir(&project_dir).unwrap();
        let project = crate::projects::add(&projects, "Test", &project_dir).unwrap();
        let workspace = crate::workspaces::add(
            &projects,
            &root.join("workspaces"),
            &project.id,
            &project_dir,
        )
        .unwrap();
        let listed = dispatch(
            Request::WorkspaceList {
                project_id: project.id.clone(),
            },
            &projects,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(listed[0]["id"], workspace.id);
        let other_dir = root.join("other");
        fs::create_dir(&other_dir).unwrap();
        let other = crate::projects::add(&projects, "Other", &other_dir).unwrap();
        let agents_root = root.join("agents");
        let executable = root.join("opencode");
        fs::write(
            &executable,
            "#!/bin/sh\nif [ \"$1\" = --version ]; then printf 'opencode v2.4.5\\n'; exit; fi\nif [ \"$1\" = api ]; then printf '%s' '{\"data\":{\"id\":\"ses_test123\"}}'; exit; fi\npwd > launched-in\nprintf '%s' \"$*\" > launch-args\nprintf '%s' \"$OPENCODE_CLI_CONFIG_CONTENT\" > cli-config\nexec sleep 60\n",
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            session_start_with_executable(
                &projects,
                &agents_root,
                Some(other.id),
                Some(workspace.id.clone()),
                None,
                socket.clone(),
                "test".into(),
                &executable,
                None,
                None,
            )
            .is_err()
        );
        assert!(
            session_start_with_executable(
                &projects,
                &agents_root,
                Some(project.id.clone()),
                Some(workspace.id.clone()),
                None,
                socket.clone(),
                "missing".into(),
                &executable,
                None,
                None,
            )
            .is_err()
        );
        assert!(session_list(&projects).unwrap().is_empty());
        let session = session_start_with_executable(
            &projects,
            &agents_root,
            Some(project.id.clone()),
            Some(workspace.id.clone()),
            None,
            socket.clone(),
            "test".into(),
            &executable,
            None,
            None,
        )
        .unwrap();
        let start = Instant::now();
        while !project_dir.join("cli-config").exists() && start.elapsed() < TIMEOUT {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            fs::read_to_string(project_dir.join("launched-in"))
                .unwrap()
                .trim(),
            project_dir.canonicalize().unwrap().to_str().unwrap()
        );
        let config: Value =
            serde_json::from_slice(&fs::read(project_dir.join("cli-config")).unwrap()).unwrap();
        assert_eq!(config["tabs"]["mode"], "off");
        assert_eq!(config["keybinds"]["session.new"], false);
        assert_eq!(session.agent_session_id.as_deref(), Some("ses_test123"));
        assert_eq!(
            fs::read_to_string(project_dir.join("launch-args")).unwrap(),
            "--session ses_test123"
        );
        let listed = session_list(&projects).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], session.id);
        assert_eq!(listed[0]["harness"], "opencode");
        assert_eq!(listed[0]["workspace_id"], workspace.id);
        assert_eq!(listed[0]["running"], true);
        let visible_dir = root.join("visible");
        fs::create_dir_all(&visible_dir).unwrap();
        let report = visible_dir.join(format!("{}.json", session.id));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        fs::write(
            &report,
            serde_json::to_vec(&json!({
                "sessionID": "ses_child", "rootID": "ses_root",
                "pane": session.pane_id, "pid": session.pane_pid, "time": now
            }))
            .unwrap(),
        )
        .unwrap();
        let listed = session_list(&projects).unwrap();
        assert_eq!(listed[0]["visible_session_id"], "ses_child");
        assert_eq!(listed[0]["visible_root_id"], "ses_root");
        assert_eq!(listed[0]["binding_matches_report"], false);
        fs::write(
            &report,
            serde_json::to_vec(&json!({
                "sessionID": "ses_test123", "rootID": "ses_test123",
                "pane": session.pane_id, "pid": session.pane_pid, "time": now
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            session_list(&projects).unwrap()[0]["binding_matches_report"],
            true
        );
        fs::write(
            &report,
            serde_json::to_vec(&json!({
                "sessionID": "ses_wrong", "rootID": "ses_wrong",
                "pane": session.pane_id, "pid": session.pane_pid, "time": now.saturating_sub(4000)
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            session_list(&projects).unwrap()[0]
                .get("visible_session_id")
                .is_none()
        );
        let mux = TmuxBackend::for_socket(socket.to_str().unwrap());
        let labels = dashboard_session_labels(
            &projects,
            socket.to_str().unwrap(),
            &session.boot_id,
            &mux.get_all_live_pane_info().unwrap(),
        )
        .unwrap();
        assert_eq!(labels[&session.pane_id], ("Test".into(), "project".into()));
        assert!(
            dashboard_session_labels(
                &projects,
                socket.to_str().unwrap(),
                "wrong-boot",
                &mux.get_all_live_pane_info().unwrap(),
            )
            .unwrap()
            .is_empty()
        );
        mux.kill_pane(&session.pane_id).unwrap();
        let listed = session_list(&projects).unwrap();
        assert_eq!(listed[0]["id"], session.id);
        assert_eq!(listed[0]["running"], false);

        assert!(
            session_start_with_executable(
                &projects,
                &agents_root,
                None,
                Some(workspace.id.clone()),
                None,
                socket.clone(),
                "test".into(),
                &executable,
                None,
                None,
            )
            .is_err()
        );
        let root_session = session_start_with_executable(
            &projects,
            &agents_root,
            Some(project.id.clone()),
            None,
            None,
            socket.clone(),
            "test".into(),
            &executable,
            None,
            None,
        )
        .unwrap();
        assert_eq!(root_session.cwd, project_dir.canonicalize().unwrap());
        assert!(root_session.workspace_id.is_none());
        let labels = dashboard_session_labels(
            &projects,
            socket.to_str().unwrap(),
            &root_session.boot_id,
            &mux.get_all_live_pane_info().unwrap(),
        )
        .unwrap();
        assert_eq!(labels[&root_session.pane_id], ("Test".into(), "—".into()));
        mux.kill_pane(&root_session.pane_id).unwrap();

        let current = session_start_with_executable(
            &projects,
            &agents_root,
            None,
            None,
            Some(other_dir.canonicalize().unwrap()),
            socket.clone(),
            "test".into(),
            &executable,
            None,
            None,
        )
        .unwrap();
        assert!(current.project_id.is_none());
        assert!(current.workspace_id.is_none());
        assert_eq!(current.cwd, other_dir.canonicalize().unwrap());
        let labels = dashboard_session_labels(
            &projects,
            socket.to_str().unwrap(),
            &current.boot_id,
            &mux.get_all_live_pane_info().unwrap(),
        )
        .unwrap();
        assert_eq!(labels[&current.pane_id], ("No project".into(), "—".into()));
        mux.kill_pane(&current.pane_id).unwrap();
    }

    #[test]
    fn lodge_agent_lifecycle_binding_checks_and_reconciliation() {
        if which::which("tmux").is_err() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let socket = root.join("tmux.sock");
        struct Server(PathBuf);
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = Command::new("tmux")
                    .arg("-S")
                    .arg(&self.0)
                    .args(["kill-server"])
                    .output();
            }
        }
        let _server = Server(socket.clone());
        assert!(
            Command::new("tmux")
                .arg("-S")
                .arg(&socket)
                .args(["new-session", "-d", "-s", "test"])
                .status()
                .unwrap()
                .success()
        );

        let projects = root.join("projects");
        let work_dir = root.join("workspace");
        fs::create_dir(&work_dir).unwrap();
        let project = crate::projects::add(&projects, "Test", &work_dir).unwrap();
        let other_dir = root.join("other-project");
        fs::create_dir(&other_dir).unwrap();
        let other = crate::projects::add(&projects, "Other", &other_dir).unwrap();
        let workspace =
            crate::workspaces::add(&projects, &root.join("workspaces"), &project.id, &work_dir)
                .unwrap();
        let agents_root = root.join("agents");
        crate::agent_homes::create_with_skills(&agents_root, "alice", "Security reviewer", &[])
            .unwrap();
        crate::agent_homes::create_with_skills(&agents_root, "bob", "Performance engineer", &[])
            .unwrap();
        let memory = agents_root
            .join("alice/memory/projects")
            .join(format!("test--{}.md", project.id));
        fs::write(&memory, "original project memory").unwrap();
        fs::write(
            agents_root
                .join("alice/memory/projects")
                .join(format!("other--{}.md", other.id)),
            "other project memory",
        )
        .unwrap();
        fs::create_dir_all(agents_root.join("empty")).unwrap();
        fs::write(agents_root.join("empty/identity.md"), "   \n").unwrap();

        let state_dir = root.join("oc-state");
        fs::create_dir_all(&state_dir).unwrap();
        let executable = root.join("opencode");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, sys
state = {state_dir:?}
mode_file = os.path.join(state, "mode")
mode = open(mode_file).read().strip() if os.path.exists(mode_file) else "ok"
args = sys.argv[1:]
if args == ["--version"]:
    print("opencode v1.18.29" if mode == "v1" else "opencode v2.4.5")
    sys.exit(0)
if args[:1] == ["api"]:
    method = args[1]
    path = args[2]
    data = None
    if "--data" in args:
        data = json.loads(args[args.index("--data") + 1])
    if method == "post" and path == "/api/session":
        counter_file = os.path.join(state, "counter")
        n = int(open(counter_file).read()) + 1 if os.path.exists(counter_file) else 1
        open(counter_file, "w").write(str(n))
        sid = f"ses_test{{n}}"
        open(os.path.join(state, f"{{sid}}.json"), "w").write(json.dumps({{}}))
        print(json.dumps({{"data": {{"id": sid}}}}))
        sys.exit(0)
    if method == "post" and path.endswith("/prompt"):
        open(os.path.join(state, "prompt.json"), "w").write(json.dumps({{"path": path, "body": data}}))
        print(json.dumps({{"data": {{"id": "msg_test", "delivery": "queue"}}}}))
        sys.exit(0)
    if method == "delete" and path.startswith("/api/session/"):
        sid = path.split("/")[3]
        p = os.path.join(state, f"{{sid}}.json")
        if os.path.exists(p):
            os.remove(p)
        sys.exit(0)
    if "/instructions/entries" in path:
        if mode == "404":
            print("HTTP 404 Not Found", file=sys.stderr)
            sys.exit(1)
        parts = path.split("/")
        sid = parts[4]
        sfile = os.path.join(state, f"{{sid}}.json")
        entries = json.load(open(sfile)) if os.path.exists(sfile) else {{}}
        if method == "get":
            if mode == "get_fail":
                print("HTTP 500 Server Error", file=sys.stderr)
                sys.exit(1)
            print(json.dumps({{"data": [{{"key": k, "value": v}} for k, v in entries.items()]}}))
            sys.exit(0)
        key = parts[7]
        if method == "put":
            if mode == "put_fail_before":
                print("HTTP 500 Before Write", file=sys.stderr)
                sys.exit(1)
            entries[key] = data["value"]
            open(sfile, "w").write(json.dumps(entries))
            if mode == "put_fail_after":
                print("HTTP 500 After Write", file=sys.stderr)
                sys.exit(1)
            sys.exit(0)
        if method == "delete":
            entries.pop(key, None)
            open(sfile, "w").write(json.dumps(entries))
            sys.exit(0)
os.execv("/bin/sleep", ["sleep", "60"])
"#,
            state_dir = state_dir.to_str().unwrap()
        );
        fs::write(&executable, script).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();

        // Missing or empty agent fails cleanly.
        assert!(
            session_start_with_executable(
                &projects,
                &agents_root,
                Some(project.id.clone()),
                Some(workspace.id.clone()),
                None,
                socket.clone(),
                "test".into(),
                &executable,
                None,
                Some("missing".into()),
            )
            .is_err()
        );
        assert!(
            session_start_with_executable(
                &projects,
                &agents_root,
                Some(project.id.clone()),
                Some(workspace.id.clone()),
                None,
                socket.clone(),
                "test".into(),
                &executable,
                None,
                Some("empty".into()),
            )
            .is_err()
        );

        // Unsupported OpenCode version fails cleanly.
        fs::write(state_dir.join("mode"), "v1").unwrap();
        let err = session_start_with_executable(
            &projects,
            &agents_root,
            Some(project.id.clone()),
            Some(workspace.id.clone()),
            None,
            socket.clone(),
            "test".into(),
            &executable,
            None,
            Some("alice".into()),
        )
        .err()
        .unwrap();
        assert!(
            err.to_string().contains("OpenCode V2 is required"),
            "{err:#}"
        );

        // Unsupported experimental instructions endpoint (404) cleans up session.
        fs::write(state_dir.join("mode"), "404").unwrap();
        let err = session_start_with_executable(
            &projects,
            &agents_root,
            Some(project.id.clone()),
            Some(workspace.id.clone()),
            None,
            socket.clone(),
            "test".into(),
            &executable,
            None,
            Some("alice".into()),
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("404"), "{err:#}");
        assert!(!state_dir.join("ses_test1.json").exists());

        // Create two sessions in the SAME workspace with different Lodge agents.
        fs::write(state_dir.join("mode"), "ok").unwrap();
        let s1 = session_start_with_executable(
            &projects,
            &agents_root,
            Some(project.id.clone()),
            Some(workspace.id.clone()),
            None,
            socket.clone(),
            "test".into(),
            &executable,
            None,
            Some("alice".into()),
        )
        .unwrap();
        let s2 = session_start_with_executable(
            &projects,
            &agents_root,
            Some(project.id.clone()),
            Some(workspace.id.clone()),
            None,
            socket.clone(),
            "test".into(),
            &executable,
            None,
            None,
        )
        .unwrap();
        let nid1 = s1.agent_session_id.clone().unwrap();
        let nid2 = s2.agent_session_id.clone().unwrap();
        assert_ne!(nid1, nid2);
        let e1: Value =
            serde_json::from_slice(&fs::read(state_dir.join(format!("{nid1}.json"))).unwrap())
                .unwrap();
        let e2: Value =
            serde_json::from_slice(&fs::read(state_dir.join(format!("{nid2}.json"))).unwrap())
                .unwrap();
        assert!(
            e1[LODGE_INSTRUCTION_KEY]
                .as_str()
                .unwrap()
                .contains("Security reviewer")
        );
        assert!(
            e1[LODGE_INSTRUCTION_KEY]
                .as_str()
                .unwrap()
                .contains("original project memory")
        );
        assert!(e2.as_object().unwrap().is_empty());

        // Switching fails closed without a fresh matching visible report.
        let err = session_switch_agent_with_executable(
            &projects,
            &agents_root,
            &s1.id,
            Some("bob".into()),
            &executable,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("missing or stale"), "{err:#}");

        let visible_dir = root.join("visible");
        fs::create_dir_all(&visible_dir).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let report1 = visible_dir.join(format!("{}.json", s1.id));

        let stopping = AtomicBool::new(false);
        dispatch(
            Request::SessionAlias {
                id: s1.id.clone(),
                alias: Some("research".into()),
            },
            &projects,
            &stopping,
        )
        .unwrap();
        assert!(
            dispatch(
                Request::SessionAlias {
                    id: s2.id.clone(),
                    alias: Some("research".into())
                },
                &projects,
                &stopping,
            )
            .is_err()
        );
        assert!(
            dispatch(
                Request::SessionAlias {
                    id: s2.id.clone(),
                    alias: Some(s1.id.clone())
                },
                &projects,
                &stopping,
            )
            .is_err()
        );

        // Subagent view is refused.
        fs::write(
            &report1,
            serde_json::to_vec(&json!({
                "sessionID": "ses_subagent", "rootID": nid1,
                "pane": s1.pane_id, "pid": s1.pane_pid, "time": now
            }))
            .unwrap(),
        )
        .unwrap();
        let err = session_switch_agent_with_executable(
            &projects,
            &agents_root,
            &s1.id,
            Some("bob".into()),
            &executable,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("subagent"), "{err:#}");

        // Different root session is refused.
        fs::write(
            &report1,
            serde_json::to_vec(&json!({
                "sessionID": nid2, "rootID": nid2,
                "pane": s1.pane_id, "pid": s1.pane_pid, "time": now
            }))
            .unwrap(),
        )
        .unwrap();
        let err = session_switch_agent_with_executable(
            &projects,
            &agents_root,
            &s1.id,
            Some("bob".into()),
            &executable,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("different session"), "{err:#}");

        // Matching root+session allows switching s1 to bob without affecting s2.
        fs::write(
            &report1,
            serde_json::to_vec(&json!({
                "sessionID": nid1, "rootID": nid1,
                "pane": s1.pane_id, "pid": s1.pane_pid, "time": now
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            communication_send(
                &projects,
                Some(nid1.clone()),
                &format!("@session:{}", s2.id),
                "hello",
                true,
                executable.to_str().unwrap(),
            )
            .is_err()
        );
        assert!(!state_dir.join("prompt.json").exists());
        fs::write(
            visible_dir.join(format!("{}.json", s2.id)),
            serde_json::to_vec(&json!({
                "sessionID": nid2, "rootID": nid2,
                "pane": s2.pane_id, "pid": s2.pane_pid, "time": now
            }))
            .unwrap(),
        )
        .unwrap();
        let consultation =
            consultation_prepare_at(&projects, &agents_root, &nid1, "@agent:alice").unwrap();
        assert_eq!(consultation["agent"], "alice");
        assert!(
            consultation["instructions"]
                .as_str()
                .unwrap()
                .contains("original project memory")
        );
        let scoped =
            consultation_prepare_at(&projects, &agents_root, &nid1, "@Other/alice").unwrap();
        assert_eq!(scoped["project_id"], other.id);
        let scoped_text = scoped["instructions"].as_str().unwrap();
        assert!(scoped_text.contains("other project memory"));
        assert!(!scoped_text.contains("original project memory"));
        assert!(scoped_text.contains("working directory remains"));
        let all =
            consultation_prepare_at(&projects, &agents_root, &nid1, "@agent-all:alice").unwrap();
        assert_eq!(all["scope"], "all");
        assert!(
            all["instructions"]
                .as_str()
                .unwrap()
                .contains("other project memory")
        );
        assert!(
            all["instructions"]
                .as_str()
                .unwrap()
                .contains("original project memory")
        );
        assert!(consultation_prepare_at(&projects, &agents_root, &nid1, "@missing/alice").is_err());
        assert_eq!(
            consultation_prepare_at(
                &projects,
                &agents_root,
                &nid1,
                &format!("@{}/alice", other.id)
            )
            .unwrap()["project_id"],
            other.id
        );
        let duplicate_dir = root.join("duplicate-project");
        fs::create_dir(&duplicate_dir).unwrap();
        crate::projects::add(&projects, "Other", &duplicate_dir).unwrap();
        assert!(
            consultation_prepare_at(&projects, &agents_root, &nid1, "@Other/alice")
                .unwrap_err()
                .to_string()
                .contains("Ambiguous project")
        );
        assert!(consultation_prepare_at(&projects, &agents_root, &nid1, "@agent:missing").is_err());
        assert!(
            consultation_prepare_at(&projects, &agents_root, &nid1, "alice")
                .unwrap_err()
                .to_string()
                .contains("exact")
        );
        let result = communication_send(
            &projects,
            Some(nid1.clone()),
            &format!("@session:{}", s2.id),
            "hello",
            true,
            executable.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(result["status"], "accepted");
        let prompt: Value =
            serde_json::from_slice(&fs::read(state_dir.join("prompt.json")).unwrap()).unwrap();
        assert_eq!(prompt["path"], format!("/api/session/{nid2}/prompt"));
        assert_eq!(prompt["body"]["delivery"], "queue");
        assert!(prompt["body"]["text"].as_str().unwrap().contains("alice"));
        assert!(
            prompt["body"]["text"]
                .as_str()
                .unwrap()
                .contains(&format!("@session:{}", s1.id))
        );
        assert!(
            prompt["body"]["text"]
                .as_str()
                .unwrap()
                .contains("reply_requested=false")
        );
        communication_send(
            &projects,
            Some(nid2.clone()),
            &format!("@session:{}", s1.id),
            "answer",
            false,
            executable.to_str().unwrap(),
        )
        .unwrap();
        let reply: Value =
            serde_json::from_slice(&fs::read(state_dir.join("prompt.json")).unwrap()).unwrap();
        assert!(
            reply["body"]["text"]
                .as_str()
                .unwrap()
                .contains("No reply was requested")
        );
        assert!(
            communication_send(
                &projects,
                Some(nid1.clone()),
                &format!("@session:{}", s1.id),
                "hello",
                false,
                executable.to_str().unwrap(),
            )
            .is_err()
        );
        fs::write(&memory, "updated project memory").unwrap();
        session_switch_agent_with_executable(
            &projects,
            &agents_root,
            &s1.id,
            Some("alice".into()),
            &executable,
        )
        .unwrap();
        let refreshed: Value =
            serde_json::from_slice(&fs::read(state_dir.join(format!("{nid1}.json"))).unwrap())
                .unwrap();
        let instructions = refreshed[LODGE_INSTRUCTION_KEY].as_str().unwrap();
        assert!(instructions.contains("updated project memory"));
        assert!(!instructions.contains("original project memory"));
        let updated = session_switch_agent_with_executable(
            &projects,
            &agents_root,
            &s1.id,
            Some("bob".into()),
            &executable,
        )
        .unwrap();
        assert_eq!(updated.lodge_agent.as_deref(), Some("bob"));
        assert_eq!(updated.agent_sync, AgentSyncState::Synced);
        let e1: Value =
            serde_json::from_slice(&fs::read(state_dir.join(format!("{nid1}.json"))).unwrap())
                .unwrap();
        let e2: Value =
            serde_json::from_slice(&fs::read(state_dir.join(format!("{nid2}.json"))).unwrap())
                .unwrap();
        assert!(
            e1[LODGE_INSTRUCTION_KEY]
                .as_str()
                .unwrap()
                .contains("Performance engineer")
        );
        assert!(e2.as_object().unwrap().is_empty());

        // Partial failure before OpenCode write cleanly reverts to Synced (bob).
        fs::write(state_dir.join("mode"), "put_fail_before").unwrap();
        assert!(
            session_switch_agent_with_executable(
                &projects,
                &agents_root,
                &s1.id,
                Some("alice".into()),
                &executable,
            )
            .is_err()
        );
        let mux = TmuxBackend::for_socket(socket.to_str().unwrap());
        let panes = mux.get_all_live_pane_info().unwrap();
        let info = &dashboard_sessions(&projects, socket.to_str().unwrap(), &s1.boot_id, &panes)
            .unwrap()[&s1.pane_id];
        assert_eq!(info.lodge_agent.as_deref(), Some("bob"));
        assert!(info.is_synced);

        // Partial failure AFTER OpenCode write marks Uncertain and does NOT falsely claim bob or alice!
        fs::write(state_dir.join("mode"), "put_fail_after").unwrap();
        assert!(
            session_switch_agent_with_executable(
                &projects,
                &agents_root,
                &s1.id,
                Some("alice".into()),
                &executable,
            )
            .is_err()
        );
        let info = &dashboard_sessions(&projects, socket.to_str().unwrap(), &s1.boot_id, &panes)
            .unwrap()[&s1.pane_id];
        assert!(!info.is_synced);
        assert_eq!(info.agent_label, "uncertain");
        let error = session_switch_agent_with_executable(
            &projects,
            &agents_root,
            &s1.id,
            None,
            &executable,
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("reconcile"));

        // Startup / explicit reconciliation detects OpenCode actually has alice and resolves to Synced!
        fs::write(state_dir.join("mode"), "ok").unwrap();
        reconcile_pending_sessions_with_executable(&projects, &executable);
        let info = &dashboard_sessions(&projects, socket.to_str().unwrap(), &s1.boot_id, &panes)
            .unwrap()[&s1.pane_id];
        assert!(info.is_synced);
        assert_eq!(info.lodge_agent.as_deref(), Some("alice"));
        assert_eq!(info.agent_label, "alice");

        // Removing agent clears OpenCode instruction entry and persists None.
        let cleared = session_switch_agent_with_executable(
            &projects,
            &agents_root,
            &s1.id,
            None,
            &executable,
        )
        .unwrap();
        assert!(cleared.lodge_agent.is_none());
        assert_eq!(cleared.agent_sync, AgentSyncState::Synced);
        let e1: Value =
            serde_json::from_slice(&fs::read(state_dir.join(format!("{nid1}.json"))).unwrap())
                .unwrap();
        assert!(e1.as_object().unwrap().is_empty());

        // Legacy unbound session cannot be switched.
        let legacy_id = "deadbeef01234567";
        let legacy = Session {
            id: legacy_id.into(),
            alias: None,
            project_id: Some(project.id.clone()),
            workspace_id: Some(workspace.id.clone()),
            cwd: work_dir.canonicalize().unwrap(),
            harness: "opencode".into(),
            tmux_socket: socket.clone(),
            pane_id: s2.pane_id.clone(),
            pane_pid: s2.pane_pid,
            boot_id: s2.boot_id.clone(),
            agent_session_id: None,
            lodge_agent: None,
            lodge_agent_hash: None,
            agent_sync: AgentSyncState::Synced,
        };
        fs::write(
            root.join("sessions").join(format!("{legacy_id}.json")),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();
        let err = session_switch_agent_with_executable(
            &projects,
            &agents_root,
            legacy_id,
            Some("alice".into()),
            &executable,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("no OpenCode binding"), "{err:#}");

        mux.kill_pane(&s1.pane_id).unwrap();
        mux.kill_pane(&s2.pane_id).unwrap();
    }

    #[test]
    fn socket_project_requests_and_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("daemon.sock");
        let projects_root = temp.path().join("projects");
        let directory = temp.path().join("project");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("keep"), "safe").unwrap();
        let stopping = Arc::new(AtomicBool::new(false));
        let thread = {
            let dir = temp.path().to_path_buf();
            let socket = socket.clone();
            let projects_root = projects_root.clone();
            let stopping = stopping.clone();
            std::thread::spawn(move || {
                serve_locked(&dir, &socket, &projects_root, stopping).unwrap()
            })
        };
        let start = Instant::now();
        while !socket.exists() && start.elapsed() < TIMEOUT {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            serve_locked(
                temp.path(),
                &temp.path().join("other.sock"),
                &projects_root,
                Arc::new(AtomicBool::new(true)),
            )
            .is_err()
        );
        let added = checked_call(
            &socket,
            &Request::ProjectAdd {
                name: "Example".into(),
                root: directory.clone(),
            },
        )
        .unwrap();
        let id = added["id"].as_str().unwrap().to_string();
        let edited = checked_call(
            &socket,
            &Request::ProjectEdit {
                id: id.clone(),
                name: "Renamed".into(),
                root: directory.clone(),
            },
        )
        .unwrap();
        assert_eq!(edited["name"], "Renamed");
        assert_eq!(
            checked_call(&socket, &Request::ProjectList)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let mut stream = UnixStream::connect(&socket).unwrap();
        stream.write_all(b"{invalid}\n").unwrap();
        let mut response = String::new();
        BufReader::new(stream).read_line(&mut response).unwrap();
        assert!(!serde_json::from_str::<Response>(&response).unwrap().ok);
        checked_call(&socket, &Request::ProjectRemove { id }).unwrap();
        assert_eq!(fs::read_to_string(directory.join("keep")).unwrap(), "safe");
        checked_call(&socket, &Request::Stop).unwrap();
        thread.join().unwrap();
        assert!(!socket.exists());
        assert!(call(&socket, &Request::Status).is_err());
        serve_locked(
            temp.path(),
            &socket,
            &projects_root,
            Arc::new(AtomicBool::new(true)),
        )
        .unwrap();
    }

    #[test]
    fn singleton_lock_and_socket_collision_are_safe() {
        let temp = tempfile::tempdir().unwrap();
        let first = lock_file(temp.path(), "daemon.lock").unwrap();
        first.try_lock().unwrap();
        assert!(occupied(temp.path()).unwrap());
        drop(first);
        assert!(!occupied(temp.path()).unwrap());

        let socket = temp.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let result = serve(
            &socket,
            &temp.path().join("projects"),
            Arc::new(AtomicBool::new(true)),
        );
        assert!(result.is_err());
        assert!(socket.exists());
        drop(listener);
        serve(
            &socket,
            &temp.path().join("projects"),
            Arc::new(AtomicBool::new(true)),
        )
        .unwrap();
        assert!(!socket.exists());
    }

    #[test]
    fn refuses_non_socket_at_socket_path() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("daemon.sock");
        fs::write(&socket, "do not delete").unwrap();
        assert!(
            serve(
                &socket,
                &temp.path().join("projects"),
                Arc::new(AtomicBool::new(true)),
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(socket).unwrap(), "do not delete");
    }
}
