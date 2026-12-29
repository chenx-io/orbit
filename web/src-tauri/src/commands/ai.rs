//! AI assistant command layer: BYOK credentials, sessions, agent turns, tool authorization, and event polling.
//!
//! Transport model: **no Tauri event push**. The project has learned this the hard way - a background thread calling `app.emit` competes with the window
//! message loop for the same webview lock, freezing the app while dragging/resizing the window (tauri#9453, see the top comment in `load.rs`).
//! So the agent's streaming events all go into `orbit_ai::EventBus`, and the frontend polls
//! `ai_drain_events` to drain them (the same pattern as load-testing's `load_progress`).
//!
//! Lifecycle of one "user turn":
//! 1. `ai_start_turn`: write the user message -> assemble context and prompt -> spawn the agent loop in the background -> immediately return `turnId`;
//! 2. during the loop, events go into the buffer and the frontend polls and renders them;
//! 3. writes in Agent mode persist directly (each one is recorded so the change card / the turn can revert it);
//!    execution tools (run_request / run_scenario / ...) wait for `ai_approve_tool` to resolve their oneshot;
//! 4. on completion, append this turn's new messages to the session and persist, and the frontend reloads the session after receiving `TurnFinished`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use orbit_ai::auth::{CredentialInput, CredentialStore, CredentialView};
use orbit_ai::prompt::ContextSummary;
use orbit_ai::session::{AiSession, SessionStore, SessionSummary};
use orbit_ai::{Agent, AgentLimits, AiError, Approval, Approver, EventBus, ProviderConfig};
use orbit_data::model::AiPrefs;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::State;
use tokio::sync::{oneshot, Mutex};
use tokio_util::sync::CancellationToken;

use crate::commands::ai_host::{self, TauriToolHost};
use crate::state::AppState;

/// AI runtime state (hangs off `AppState`, cloneable into background tasks).
#[derive(Clone)]
pub struct AiState {
    /// App data directory (run reports and the like are stored under it).
    pub app_data_dir: PathBuf,
    /// Session store.
    pub sessions: SessionStore,
    /// Credentials file path.
    pub credentials_path: PathBuf,
    /// Event buffer (drained by frontend polling).
    pub bus: EventBus,
    /// In-flight turns: turn_id -> (owning session, cancellation token).
    /// The session id lets us enforce **one active turn per session** (concurrent turns would race on the
    /// load-append-save cycle and lose messages) and the token lets the approval table be scoped per turn.
    turns: Arc<Mutex<HashMap<String, ActiveTurn>>>,
    /// Tools awaiting authorization: call_id -> (owning turn, decision channel).
    approvals: Arc<Mutex<HashMap<String, PendingApproval>>>,
    /// "Always allow for this session" whitelist: (session id, tool name). In-process only: restarting the app asks again.
    session_allows: Arc<Mutex<HashSet<(String, String)>>>,
    /// Applied AI writes that can still be undone, in application order (proposal id -> inverse op).
    /// In-process only: it lives exactly as long as the change cards in the current run.
    applied: ai_host::AppliedWrites,
}

/// One in-flight turn.
struct ActiveTurn {
    session_id: String,
    token: CancellationToken,
}

/// A tool call waiting for the user's confirmation.
struct PendingApproval {
    turn_id: String,
    /// Session / tool name, recorded so "always allow" can whitelist the pair when the user ticks it.
    session_id: String,
    tool_name: String,
    tx: oneshot::Sender<Approval>,
}

impl AiState {
    /// Created with `<app_data_dir>/ai` as its root.
    pub fn new(app_data_dir: &std::path::Path) -> Self {
        Self {
            sessions: SessionStore::new(app_data_dir.join("ai").join("sessions")),
            credentials_path: orbit_ai::auth::default_credentials_path(app_data_dir),
            app_data_dir: app_data_dir.to_path_buf(),
            // Buffer widened to 8192: streaming text is pushed in character increments, so one long answer can produce over a thousand events;
            // the frontend drains by polling every 120ms, normally far below the cap, so this is just headroom.
            bus: EventBus::with_capacity(8192),
            turns: Arc::new(Mutex::new(HashMap::new())),
            approvals: Arc::new(Mutex::new(HashMap::new())),
            session_allows: Arc::new(Mutex::new(HashSet::new())),
            applied: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    pub fn credentials(&self) -> Result<CredentialStore, String> {
        CredentialStore::load(&self.credentials_path).map_err(|e| e.user_message())
    }

    fn save_credentials(&self, store: &CredentialStore) -> Result<(), String> {
        store
            .save(&self.credentials_path)
            .map_err(|e| e.user_message())
    }
}

/// An Approver that waits for the frontend's authorization decision (resolved via `ai_approve_tool`).
struct UiApprover {
    /// Turn this approver serves; recorded with each pending entry so a finishing turn only clears its own approvals.
    turn_id: String,
    /// Session this turn belongs to: keys the "always allow" whitelist together with the tool name.
    session_id: String,
    approvals: Arc<Mutex<HashMap<String, PendingApproval>>>,
    session_allows: Arc<Mutex<HashSet<(String, String)>>>,
}

#[async_trait::async_trait]
impl Approver for UiApprover {
    fn preapproved(&self, call: &orbit_ai::ToolCall, _kind: orbit_ai::ToolKind) -> bool {
        self.session_allows
            .try_lock()
            .map(|set| set.contains(&(self.session_id.clone(), call.name.clone())))
            .unwrap_or(false)
    }

    async fn request(
        &self,
        call: &orbit_ai::ToolCall,
        _kind: orbit_ai::ToolKind,
        cancel: &CancellationToken,
    ) -> Approval {
        let (tx, rx) = oneshot::channel::<Approval>();
        self.approvals.lock().await.insert(
            call.id.clone(),
            PendingApproval {
                turn_id: self.turn_id.clone(),
                session_id: self.session_id.clone(),
                tool_name: call.name.clone(),
                tx,
            },
        );
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                // Drop our own pending entry on abort: otherwise the sender would linger in the table (and a late
                // `ai_approve_tool` would "succeed" against a turn that is already gone).
                let mut map = self.approvals.lock().await;
                if map.get(&call.id).is_some_and(|p| p.turn_id == self.turn_id) {
                    map.remove(&call.id);
                }
                Approval::deny("the user aborted this turn")
            }
            decided = rx => decided.unwrap_or_else(|_| Approval::deny("the approval channel was closed")),
        }
    }
}

// ─── Request/response types ───────────────────────────────────────

/// Input for starting a turn.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartTurnRequest {
    /// Session id; an empty string = new session.
    pub session_id: String,
    /// User input text.
    pub text: String,
    /// Workspace/environment/selection context assembled by the frontend.
    #[serde(default)]
    pub context: ContextSummary,
    /// Work mode (`ask` / `agent` / `plan`). When omitted, falls back in order to the session, global prefs, then Agent.
    #[serde(default)]
    pub mode: Option<String>,
    /// Override model (defaults to the model in prefs).
    #[serde(default)]
    pub model: Option<String>,
    /// Override credential id (defaults to the provider_id in prefs).
    #[serde(default)]
    pub provider_id: Option<String>,
    /// Retry / edit-resend: drop the session's messages from this index on before appending the new user message.
    /// `None` = continue the conversation as-is. Out-of-range values are rejected instead of silently truncating.
    #[serde(default)]
    pub rewind_to: Option<usize>,
}

/// Start result.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartTurnResponse {
    /// Turn id.
    pub turn_id: String,
    /// Session id (generated by the backend when creating).
    pub session_id: String,
}

/// Test-connection input.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestConnectionRequest {
    /// Credential id (used to read the real key).
    pub provider_id: String,
    /// Optional model override.
    #[serde(default)]
    pub model: Option<String>,
}

// ─── Preferences and credentials ─────────────────────────────────────────

/// Read AI preferences.
#[tauri::command]
pub async fn ai_config_get(state: State<'_, AppState>) -> Result<AiPrefs, String> {
    Ok(state.data.ai_prefs())
}

/// Overwrite AI preferences.
#[tauri::command]
pub async fn ai_config_save(state: State<'_, AppState>, prefs: AiPrefs) -> Result<(), String> {
    state
        .data
        .set_ai_prefs(prefs)
        .await
        .map_err(|e| e.to_string())
}

/// Credential list (masked; the plaintext key is never returned).
#[tauri::command]
pub fn ai_credential_list(state: State<'_, AppState>) -> Result<Vec<CredentialView>, String> {
    Ok(state.ai.credentials()?.views())
}

/// Create / update a credential; when `api_key` is omitted the existing value is kept. Returns the credential id.
#[tauri::command]
pub fn ai_credential_save(
    state: State<'_, AppState>,
    input: CredentialInput,
) -> Result<String, String> {
    let mut store = state.ai.credentials()?;
    let id = store.upsert(input).map_err(|e| e.user_message())?;
    state.ai.save_credentials(&store)?;
    Ok(id)
}

/// Delete a credential.
#[tauri::command]
pub fn ai_credential_remove(state: State<'_, AppState>, id: String) -> Result<bool, String> {
    let mut store = state.ai.credentials()?;
    let removed = store.remove(&id);
    state.ai.save_credentials(&store)?;
    Ok(removed)
}

/// Resolve the provider kind and effective Base URL from a credential (empty falls back to the kind's default address).
fn resolve_provider(credential: &orbit_ai::auth::AiCredential) -> (orbit_ai::ProviderKind, String) {
    let kind = match credential.kind.as_str() {
        "anthropic" => orbit_ai::ProviderKind::Anthropic,
        _ => orbit_ai::ProviderKind::OpenAi,
    };
    let base = if credential.base_url.trim().is_empty() {
        kind.default_base_url().to_string()
    } else {
        credential.base_url.trim().to_string()
    };
    (kind, base)
}

/// Fetch the model list available for this credential (`GET {base}/models`), for the settings UI to pick tracked models.
///
/// A few self-hosted gateways don't implement this endpoint; a readable error is returned and the user can still type the model name.
#[tauri::command]
pub async fn ai_list_models(
    state: State<'_, AppState>,
    provider_id: String,
) -> Result<Vec<String>, String> {
    let store = state.ai.credentials()?;
    let credential = store
        .get(&provider_id)
        .ok_or_else(|| format!("credential {provider_id} does not exist"))?;
    let (kind, base_url) = resolve_provider(credential);
    let cfg = orbit_ai::ProviderConfig {
        id: provider_id,
        kind,
        base_url,
        api_key: credential.api_key.clone(),
        headers: credential.headers.clone(),
        auth_style: credential.auth_style.clone(),
    };
    let (url, headers) = orbit_ai::provider::models_request(&cfg);
    let (status, _headers, body) =
        orbit_ai::transport::get_json_once(&url, headers, std::time::Duration::from_secs(20))
            .await
            .map_err(|e| e.user_message())?;
    if !orbit_ai::transport::is_success(status) {
        return Err(format!(
            "model-list endpoint returned {status}: {}",
            orbit_ai::transport::truncate(&String::from_utf8_lossy(&body), 300)
        ));
    }
    orbit_ai::provider::parse_models_response(&body).map_err(|e| e.user_message())
}

/// Test connectivity: send a minimal non-streaming request and return the status and latency.
#[tauri::command]
pub async fn ai_test_connection(
    state: State<'_, AppState>,
    request: TestConnectionRequest,
) -> Result<Value, String> {
    let store = state.ai.credentials()?;
    let credential = store
        .get(&request.provider_id)
        .ok_or_else(|| format!("credential {} does not exist", request.provider_id))?;
    let (kind, base) = resolve_provider(credential);
    let model = request
        .model
        .clone()
        .or_else(|| credential.default_model.clone())
        .unwrap_or_else(|| kind.default_model().to_string());

    // The auth header is built in **the same place** as real conversations: otherwise you get false impressions like "test connection passes but real messages 401"
    let auth = orbit_ai::provider::auth_header(kind, &credential.auth_style, &credential.api_key);
    let (url, headers, body) = match kind {
        orbit_ai::ProviderKind::OpenAi => (
            format!("{}/chat/completions", base.trim_end_matches('/')),
            vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                auth,
            ],
            serde_json::json!({
                "model": model,
                "messages": [{ "role": "user", "content": "ping" }],
                "max_tokens": 8,
            }),
        ),
        orbit_ai::ProviderKind::Anthropic => (
            format!("{}/messages", base.trim_end_matches('/')),
            vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                auth,
                ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ],
            serde_json::json!({
                "model": model,
                "max_tokens": 8,
                "messages": [{ "role": "user", "content": "ping" }],
            }),
        ),
    };
    // Custom headers must travel with "test connection": otherwise you get the false impression of "test passes but conversation fails"
    let headers = orbit_ai::provider::merge_custom_headers(headers, &credential.headers);

    let started = std::time::Instant::now();
    let payload = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
    let result = orbit_ai::transport::post_json_once(
        &url,
        headers,
        payload,
        std::time::Duration::from_secs(20),
    )
    .await;
    let elapsed = started.elapsed().as_millis() as u64;
    match result {
        Ok((status, _headers, body)) => Ok(serde_json::json!({
            "ok": (200..300).contains(&status),
            "status": status,
            "latencyMs": elapsed,
            "model": model,
            "message": orbit_ai::transport::truncate(
                &String::from_utf8_lossy(&body), 400),
        })),
        Err(e) => Ok(serde_json::json!({
            "ok": false,
            "status": 0,
            "latencyMs": elapsed,
            "model": model,
            "message": e.user_message(),
        })),
    }
}

// ─── Sessions ───────────────────────────────────────────────

/// Session list (filterable by workspace).
#[tauri::command]
pub fn ai_session_list(
    state: State<'_, AppState>,
    workspace_id: Option<String>,
) -> Result<Vec<SessionSummary>, String> {
    let mut rows = state.ai.sessions.list().map_err(|e| e.user_message())?;
    if let Some(ws) = workspace_id.filter(|w| !w.is_empty()) {
        rows.retain(|r| r.workspace_id.as_deref() == Some(ws.as_str()));
    }
    Ok(rows)
}

/// Load a single session.
#[tauri::command]
pub fn ai_session_load(state: State<'_, AppState>, id: String) -> Result<AiSession, String> {
    state.ai.sessions.load(&id).map_err(|e| e.user_message())
}

/// Save a session (rename / toggle auto-apply / manual edit).
///
/// Whole-object save: the caller's copy replaces the stored file, **including `messages`**. Prefer [`ai_session_patch`]
/// for metadata edits — a stale frontend copy (turn still streaming, or the turn just finished and the session has not
/// been reloaded yet) would otherwise overwrite messages the backend has already appended.
#[tauri::command]
pub fn ai_session_save(state: State<'_, AppState>, session: AiSession) -> Result<(), String> {
    state
        .ai
        .sessions
        .save(&session)
        .map_err(|e| e.user_message())
}

/// Metadata-only session edit (rename / mode / model). Messages are never part of it.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPatch {
    /// New title (trimmed; empty is rejected).
    #[serde(default)]
    pub title: Option<String>,
    /// New working mode (`ask` / `agent` / `plan`).
    #[serde(default)]
    pub mode: Option<String>,
    /// Provider config id.
    #[serde(default)]
    pub provider_id: Option<String>,
    /// Model id.
    #[serde(default)]
    pub model: Option<String>,
}

/// Apply a metadata patch to an already loaded session. `messages`, `plan` and `lastUsage` stay untouched.
fn apply_session_patch(session: &mut AiSession, patch: SessionPatch) -> Result<(), String> {
    if let Some(title) = patch.title {
        let title = title.trim();
        if title.is_empty() {
            return Err("session title cannot be empty".to_string());
        }
        session.title = title.chars().take(80).collect();
    }
    if let Some(tag) = patch.mode {
        session.mode = match tag.trim().to_ascii_lowercase().as_str() {
            "ask" => orbit_ai::AiMode::Ask,
            "agent" => orbit_ai::AiMode::Agent,
            "plan" => orbit_ai::AiMode::Plan,
            other => {
                return Err(format!(
                    "unknown mode `{other}`: expected ask, agent or plan"
                ))
            }
        };
    }
    if let Some(provider_id) = patch.provider_id {
        session.provider_id = Some(provider_id);
    }
    if let Some(model) = patch.model {
        session.model = Some(model);
    }
    Ok(())
}

/// Update only the metadata fields of a session (rename / mode / model).
///
/// Why not reuse `ai_session_save`: that command overwrites the whole session file from the frontend's copy. Renaming
/// or switching mode while a turn is streaming — or in the gap between `TurnFinished` and the session reload — would
/// write back a stale `messages` list and silently drop the turn's messages. Here the backend loads the current file,
/// changes the requested fields and saves, so concurrent turn writes cannot be rolled back. Returns the saved session.
#[tauri::command]
pub fn ai_session_patch(
    state: State<'_, AppState>,
    id: String,
    patch: SessionPatch,
) -> Result<AiSession, String> {
    let mut session = state
        .ai
        .sessions
        .load(&id)
        .map_err(|e| e.user_message())?;
    apply_session_patch(&mut session, patch)?;
    session.updated_at = jiff::Timestamp::now().as_millisecond();
    state
        .ai
        .sessions
        .save(&session)
        .map_err(|e| e.user_message())?;
    Ok(session)
}

/// Retry / edit-resend: drop everything from `idx` on. An out-of-range index is an error rather than a silent
/// full wipe (a stale frontend index must never erase the whole conversation).
fn rewind_session(session: &mut AiSession, idx: usize) -> Result<(), String> {
    if idx > session.messages.len() {
        return Err(format!(
            "cannot rewind to message {idx}: this session has only {} message(s)",
            session.messages.len()
        ));
    }
    session.messages.truncate(idx);
    Ok(())
}

/// Delete a session.
#[tauri::command]
pub fn ai_session_delete(state: State<'_, AppState>, id: String) -> Result<bool, String> {
    // Stop any turn still running for this session: otherwise its background task would append messages and save the
    // session file again right after the delete.
    if let Ok(turns) = state.ai.turns.try_lock() {
        for active in turns.values() {
            if active.session_id == id {
                active.token.cancel();
            }
        }
    }
    // Drop the session's "always allow" entries along with it (session ids are never reused).
    if let Ok(mut set) = state.ai.session_allows.try_lock() {
        set.retain(|(session_id, _)| session_id != &id);
    }
    state.ai.sessions.delete(&id).map_err(|e| e.user_message())
}

/// Context usage of a session (the indicator at the bottom of the composer).
///
/// Computed by the exact same `orbit_ai::session::context_usage` the agent uses to trim history, so the number shown
/// and what is actually sent cannot drift apart: `sent*` is what will go out after budget trimming, `total*` is the whole
/// session. Token counts are the budget's own rough estimate (2 chars ≈ 1 token), not billing-grade numbers.
/// An empty id (a session not yet persisted) returns zeros instead of an error.
#[tauri::command]
pub fn ai_context_usage(state: State<'_, AppState>, session_id: String) -> Result<Value, String> {
    let budget = orbit_ai::session::DEFAULT_CONTEXT_BUDGET;
    let messages = if session_id.trim().is_empty() {
        Vec::new()
    } else {
        state
            .ai
            .sessions
            .load(&session_id)
            .map_err(|e| e.user_message())?
            .messages
    };
    let usage = orbit_ai::session::context_usage(&messages, budget);
    Ok(serde_json::json!({
        "totalMessages": usage.total_messages,
        "sentMessages": usage.sent_messages,
        "totalChars": usage.total_chars,
        "sentChars": usage.sent_chars,
        "budgetChars": usage.budget_chars,
        "sentTokens": orbit_ai::session::chars_to_tokens(usage.sent_chars),
        "totalTokens": orbit_ai::session::chars_to_tokens(usage.total_chars),
        "budgetTokens": orbit_ai::session::chars_to_tokens(usage.budget_chars),
        "ratio": usage.ratio(),
        "trimmed": usage.trimmed(),
    }))
}

// ─── External API-definition file references ─────────────────────────────────

/// Definition-file extensions allowed for reference (allowlist: read-only textual API descriptions, not arbitrary files).
const REFERENCE_EXTS: &[&str] = &[
    "json", "yaml", "yml", "har", "http", "rest", "graphql", "gql", "proto", "md", "txt",
];

/// Maximum characters injected into the prompt for a single reference.
///
/// Better to truncate than to burn the entire context budget at once: a real-world OAS is often hundreds of KB,
/// and the truncated form is still enough for the model to see paths and field conventions; the rest is left for the user to split as needed.
const MAX_REFERENCE_CHARS: usize = 24_000;

/// Reference-file read result.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceFile {
    /// File name.
    pub name: String,
    /// Absolute path.
    pub path: String,
    /// File size in bytes.
    pub bytes: u64,
    /// Text content (truncated when too long).
    pub text: String,
    /// Whether truncation occurred.
    pub truncated: bool,
}

/// Read the external API-definition file selected by the user.
///
/// Security boundary: **read-only, allowlisted extensions, size-capped**. The file content is then inlined by the frontend alongside
/// [`orbit_ai::prompt::Reference`] into the prompt, rather than giving the model a "read file by path" tool -
/// the latter would hand the model read access to the entire filesystem (a single prompt injection would escalate privileges).
#[tauri::command]
pub fn ai_read_definition_file(path: String) -> Result<ReferenceFile, String> {
    read_definition_file(&path).map_err(|e| e.user_message())
}

/// Implementation of [`ai_read_definition_file`] (split out to ease testing).
pub fn read_definition_file(path: &str) -> orbit_ai::AiResult<ReferenceFile> {
    use orbit_ai::AiError;

    let p = std::path::Path::new(path);
    if !p.is_file() {
        return Err(AiError::Invalid(format!(
            "file does not exist or is not a regular file: {path}"
        )));
    }
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !REFERENCE_EXTS.contains(&ext.as_str()) {
        return Err(AiError::Invalid(format!(
            "unsupported file type .{ext} (supported: {})",
            REFERENCE_EXTS.join(" / ")
        )));
    }
    let meta = std::fs::metadata(p).map_err(AiError::Io)?;
    let bytes = meta.len();
    // Hard cap: refuse to read anything over 4MB (to avoid exhausting memory); character-level truncation is handled separately
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    if bytes > MAX_BYTES {
        return Err(AiError::Invalid(format!(
            "file too large ({:.1} MB, limit 4 MB): split it or save a smaller definition file",
            bytes as f64 / 1_048_576.0
        )));
    }
    let raw = std::fs::read(p).map_err(AiError::Io)?;
    let text = String::from_utf8_lossy(&raw).to_string();
    let truncated = text.chars().count() > MAX_REFERENCE_CHARS;
    let text = if truncated {
        text.chars().take(MAX_REFERENCE_CHARS).collect::<String>()
            + "\n...(file too long, truncated)"
    } else {
        text
    };
    Ok(ReferenceFile {
        name: p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("definition")
            .to_string(),
        path: path.to_string(),
        bytes,
        text,
        truncated,
    })
}

// ─── Turns and authorization ─────────────────────────────────────────

/// Start a turn (non-blocking; returns `turnId` immediately).
#[tauri::command]
pub async fn ai_start_turn(
    state: State<'_, AppState>,
    request: StartTurnRequest,
) -> Result<StartTurnResponse, String> {
    let workspace_id = state
        .data
        .active_workspace_id()
        .unwrap_or_else(|| orbit_data::model::DEFAULT_WORKSPACE_ID.to_string());
    let prefs = state.data.ai_prefs();

    // Session: an empty id = create new. Kept in memory until the provider / credential / busy checks below pass.
    let mut session = if request.session_id.trim().is_empty() {
        AiSession::new(Some(workspace_id.clone()))
    } else {
        state
            .ai
            .sessions
            .load(&request.session_id)
            .map_err(|e| e.user_message())?
    };

    // Provider and credentials (validated BEFORE anything is written: saving the user message first left an orphan
    // session on disk - with a title, but an id the frontend never received - whenever no credential was configured)
    let provider_id = request
        .provider_id
        .clone()
        .or(prefs.provider_id.clone())
        .ok_or_else(|| {
            "no model credential configured; enter an API Key in AI settings first".to_string()
        })?;
    let credential = state
        .ai
        .credentials()?
        .get(&provider_id)
        .cloned()
        .ok_or_else(|| {
            format!("credential {provider_id} does not exist; reconfigure it in AI settings")
        })?;
    let (kind, credential_base) = resolve_provider(&credential);
    let model = request
        .model
        .clone()
        .or_else(|| session.model.clone())
        .unwrap_or_else(|| {
            if prefs.model.trim().is_empty() {
                credential
                    .default_model
                    .clone()
                    .unwrap_or_else(|| kind.default_model().to_string())
            } else {
                prefs.model.clone()
            }
        });
    session.model = Some(model.clone());
    session.provider_id = Some(provider_id.clone());
    // Priority: Base URL in global prefs > the credential's own > the kind's default address
    let base_url = if prefs.base_url.trim().is_empty() {
        credential_base
    } else {
        prefs.base_url.trim().to_string()
    };

    let provider = orbit_ai::build_provider(ProviderConfig {
        id: provider_id,
        kind,
        base_url,
        api_key: credential.api_key.clone(),
        headers: credential.headers.clone(),
        auth_style: credential.auth_style.clone(),
    });

    // Work mode: request > session (what this session used last) > global prefs (new-session default) > Agent
    let is_new_session = request.session_id.trim().is_empty();
    let mode = request
        .mode
        .as_deref()
        .map(orbit_ai::AiMode::from_tag)
        .unwrap_or_else(|| {
            if is_new_session {
                orbit_ai::AiMode::from_tag(&prefs.mode)
            } else {
                session.mode
            }
        });
    session.mode = mode;

    // Reserve the turn BEFORE writing the user message: the busy check and the insert must happen under the same lock,
    // otherwise two quick sends on the same session could both pass the check and then race on the load-append-save cycle.
    let turn_id = uuid::Uuid::new_v4().to_string();
    let cancel = CancellationToken::new();
    {
        let mut turns = state.ai.turns.lock().await;
        if turns.values().any(|t| t.session_id == session.id) {
            return Err(
                "this session already has a turn in progress; wait for it to finish or stop it first"
                    .to_string(),
            );
        }
        turns.insert(
            turn_id.clone(),
            ActiveTurn {
                session_id: session.id.clone(),
                token: cancel.clone(),
            },
        );
    }

    // Retry / edit-resend: rewind before appending. Done only now, after every check above has passed, so a rejected
    // request never mutates the stored history.
    if let Some(idx) = request.rewind_to {
        if let Err(e) = rewind_session(&mut session, idx) {
            state.ai.turns.lock().await.remove(&turn_id);
            return Err(e);
        }
    }

    // Every validation passed: now it is safe to record the user message and persist the session.
    if session.title.is_empty() {
        session.title = orbit_ai::session::derive_title(&request.text);
    }
    session.push(orbit_ai::ChatMessage::user(request.text.clone()));
    if let Err(e) = state.ai.sessions.save(&session) {
        // Roll back the reservation so the session is not left permanently "busy".
        state.ai.turns.lock().await.remove(&turn_id);
        return Err(e.user_message());
    }

    // Tools / prompt / host
    let tools = orbit_ai::tools::catalog::all_tools();
    let language = orbit_ai::Language::from_tag(&prefs.language);
    let system = orbit_ai::prompt::system_prompt(language, &request.context, mode);
    let host = Arc::new(TauriToolHost {
        data: state.data.clone(),
        data_sources: state.data_sources.clone(),
        cookie_jar: state.cookie_jar.clone(),
        workspace_id: workspace_id.clone(),
        app_data_dir: state.ai.app_data_dir.clone(),
        bus: state.ai.bus.clone(),
        sessions: state.ai.sessions.clone(),
        session_id: session.id.clone(),
        cancel: cancel.clone(),
        turn_id: turn_id.clone(),
        applied: state.ai.applied.clone(),
    });

    let agent_req = orbit_ai::AgentRunRequest {
        turn_id: turn_id.clone(),
        model: model.clone(),
        system,
        messages: session.messages.clone(),
        tools,
        mode,
        // Temperature is not user-configurable: agent scenarios need stable tool calls, so a low temperature is fixed
        temperature: orbit_ai::DEFAULT_TEMPERATURE,
        max_tokens: prefs.max_tokens,
        context_budget: orbit_ai::session::DEFAULT_CONTEXT_BUDGET,
    };

    let agent = Agent::new(
        provider,
        host,
        Arc::new(UiApprover {
            turn_id: turn_id.clone(),
            session_id: session.id.clone(),
            approvals: state.ai.approvals.clone(),
            session_allows: state.ai.session_allows.clone(),
        }),
        state.ai.bus.sink(None),
        AgentLimits {
            max_rounds: prefs.max_rounds.clamp(1, 20) as usize,
            max_tool_output_chars: 12_000,
            ..AgentLimits::default()
        },
    );

    let ai = state.ai.clone();
    let session_id = session.id.clone();
    let task_turn_id = turn_id.clone();
    let task_session_id = session_id.clone();
    tauri::async_runtime::spawn(async move {
        let outcome = agent.run(agent_req, cancel).await;
        // Re-read from disk before appending, to avoid concurrent turns overwriting each other's messages.
        // If the file is gone (the user deleted the session while the turn was running), skip the save instead of
        // resurrecting the deleted session from the in-memory copy.
        let mut updated = match ai.sessions.load(&task_session_id) {
            Ok(session) => session,
            Err(e) => {
                tracing::warn!(
                    target: "orbit_ai",
                    "session {} could not be reloaded, turn result not saved: {}",
                    task_session_id,
                    e.user_message()
                );
                ai.approvals
                    .lock()
                    .await
                    .retain(|_, pending| pending.turn_id != task_turn_id);
                ai.turns.lock().await.remove(&task_turn_id);
                return;
            }
        };
        for message in outcome.messages {
            updated.messages.push(message);
        }
        updated.updated_at = jiff::Timestamp::now().as_millisecond();
        // `mode` is already persisted when the turn starts (the turn was launched with it); writing the turn's copy
        // again here would roll back a mode switch the user made through `ai_session_patch` while the turn was running.
        // `plan` is written by the host during tool calls and may have just been written — do not touch it either.
        // Report actual token usage of the latest completed turn (providers that do not report usage leave the previous value).
        if outcome.usage.total() > 0 {
            updated.last_usage = Some(outcome.usage);
        }
        if let Err(e) = ai.sessions.save(&updated) {
            tracing::warn!(target: "orbit_ai", "failed to save session: {}", e.user_message());
        }
        // Only clean up this turn's own approvals: another session may have a concurrent turn awaiting confirmation.
        ai.approvals
            .lock()
            .await
            .retain(|_, pending| pending.turn_id != task_turn_id);
        ai.turns.lock().await.remove(&task_turn_id);
    });

    Ok(StartTurnResponse {
        turn_id,
        session_id,
    })
}

/// Abort a turn.
#[tauri::command]
pub async fn ai_abort_turn(state: State<'_, AppState>, turn_id: String) -> Result<bool, String> {
    let turns = state.ai.turns.lock().await;
    match turns.get(&turn_id) {
        Some(active) => {
            active.token.cancel();
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Decide on a pending tool call (currently only execution-type tools reach here).
#[tauri::command]
pub async fn ai_approve_tool(
    state: State<'_, AppState>,
    call_id: String,
    allow: bool,
    note: Option<String>,
    remember: Option<bool>,
) -> Result<bool, String> {
    let pending = state.ai.approvals.lock().await.remove(&call_id);
    let Some(pending) = pending else {
        return Ok(false);
    };
    // "Always allow" applies to this session + tool name only; denied calls are never remembered.
    if allow && remember == Some(true) {
        state
            .ai
            .session_allows
            .lock()
            .await
            .insert((pending.session_id.clone(), pending.tool_name.clone()));
    }
    let approval = if allow {
        Approval::allow()
    } else {
        Approval::deny(note.unwrap_or_else(|| "the user rejected this operation".into()))
    };
    Ok(pending.tx.send(approval).is_ok())
}

/// Undo one applied AI write (the revert button on a proposal card).
///
/// The undo record lives in process for the current run only - the change cards do too - so after an app restart the
/// error says so plainly instead of pretending the change is still revertible.
#[tauri::command]
pub async fn ai_revert_proposal(
    state: State<'_, AppState>,
    proposal_id: String,
) -> Result<(), String> {
    let entry = {
        let applied = state
            .ai
            .applied
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        applied
            .iter()
            .find(|e| e.proposal_id == proposal_id)
            .cloned()
    };
    let Some(entry) = entry else {
        return Err(
            "this change can no longer be reverted (it was already reverted, or the app was restarted)".into(),
        );
    };
    ai_host::revert_applied(&state.data, &state.data_sources, &entry.workspace_id, &entry.undo).await?;
    state
        .ai
        .applied
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|e| e.proposal_id != proposal_id);
    state.ai.bus.push(orbit_ai::AiEvent::DataChanged {
        scope: entry.scope.to_string(),
    });
    Ok(())
}

/// Undo every change applied during one turn, newest first.
///
/// Reverting in reverse order matters: later writes may depend on earlier ones (a request created in a collection
/// created in the same turn), so the dependent objects have to go first.
#[tauri::command]
pub async fn ai_revert_turn(state: State<'_, AppState>, turn_id: String) -> Result<(), String> {
    // Take this turn's records out of the registry so a concurrent revert cannot pick them up twice.
    let mut entries: Vec<ai_host::AppliedWrite> = {
        let mut applied = state
            .ai
            .applied
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut taken = Vec::new();
        let mut keep = Vec::new();
        for entry in applied.drain(..) {
            if entry.turn_id == turn_id {
                taken.push(entry);
            } else {
                keep.push(entry);
            }
        }
        *applied = keep;
        taken
    };
    entries.reverse();
    let mut failures: Vec<String> = Vec::new();
    let mut failed: Vec<ai_host::AppliedWrite> = Vec::new();
    for entry in entries {
        match ai_host::revert_applied(&state.data, &state.data_sources, &entry.workspace_id, &entry.undo).await {
            Ok(()) => {
                state.ai.bus.push(orbit_ai::AiEvent::DataChanged {
                    scope: entry.scope.to_string(),
                });
            }
            Err(e) => {
                failures.push(format!("{}: {e}", entry.title));
                failed.push(entry);
            }
        }
    }
    if !failed.is_empty() {
        // Keep what could not be undone so the user can fix the cause and retry.
        state
            .ai
            .applied
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend(failed);
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "could not revert every change: {}",
            failures.join("; ")
        ))
    }
}

/// Drain and clear the AI event buffer (frontend polling).
#[tauri::command]
pub async fn ai_drain_events(state: State<'_, AppState>) -> Result<Vec<orbit_ai::AiEvent>, String> {
    Ok(state.ai.bus.drain())
}

/// Abort: expose the underlying error type so callers can present a unified message (keeping the `String` error consistent with other commands).
#[allow(dead_code)]
fn to_message(e: &AiError) -> String {
    e.user_message()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Create a temp file and return its path (reclaimed by the system when the test ends).
    fn temp_file(name: &str, content: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("orbit-ai-ref-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    /// "Always allow for this session" is keyed by (session, tool name): another session or another tool still asks,
    /// and the whitelist is cleared when the session is deleted.
    #[tokio::test]
    async fn preapproved_matches_only_the_whitelisted_session_and_tool() {
        let allows = Arc::new(Mutex::new(HashSet::new()));
        allows
            .lock()
            .await
            .insert(("s1".to_string(), "run_request".to_string()));
        let approver = UiApprover {
            turn_id: "t1".into(),
            session_id: "s1".into(),
            approvals: Arc::new(Mutex::new(HashMap::new())),
            session_allows: allows.clone(),
        };
        let call = |name: &str| orbit_ai::ToolCall {
            id: "c1".into(),
            name: name.into(),
            arguments: serde_json::json!({}),
        };
        assert!(approver.preapproved(&call("run_request"), orbit_ai::ToolKind::Execute));
        assert!(
            !approver.preapproved(&call("run_load_test"), orbit_ai::ToolKind::Execute),
            "a different tool must still ask"
        );
        let other_session = UiApprover {
            turn_id: "t2".into(),
            session_id: "s2".into(),
            approvals: Arc::new(Mutex::new(HashMap::new())),
            session_allows: allows.clone(),
        };
        assert!(
            !other_session.preapproved(&call("run_request"), orbit_ai::ToolKind::Execute),
            "the whitelist must not leak into another session"
        );
    }

    /// Retry / edit-resend truncates from the given index; a stale index is rejected instead of wiping history.
    #[test]
    fn rewind_session_truncates_and_rejects_out_of_range() {
        let mut session = AiSession::new(Some("ws".into()));
        session.messages = vec![
            orbit_ai::ChatMessage::user("first"),
            orbit_ai::ChatMessage::assistant("answer"),
            orbit_ai::ChatMessage::user("second"),
        ];
        rewind_session(&mut session, 2).unwrap();
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[1].text, "answer");
        let err = rewind_session(&mut session, 9).unwrap_err();
        assert!(err.contains("only 2 message"), "{err}");
        assert_eq!(
            session.messages.len(),
            2,
            "a rejected rewind must not change history"
        );
    }

    /// A metadata patch changes only the requested fields: messages (and the rest of the session) stay exactly as
    /// stored, so a rename typed in the UI can never overwrite messages the backend appended meanwhile.
    #[test]
    fn session_patch_updates_metadata_and_keeps_messages() {
        let mut session = AiSession::new(Some("ws".into()));
        session.push(orbit_ai::ChatMessage::user("hello"));
        let before = session.messages.clone();

        apply_session_patch(
            &mut session,
            SessionPatch {
                title: Some("  Renamed chat  ".into()),
                mode: Some("plan".into()),
                provider_id: Some("prov-2".into()),
                model: Some("model-x".into()),
            },
        )
        .unwrap();
        assert_eq!(session.title, "Renamed chat");
        assert_eq!(session.mode, orbit_ai::AiMode::Plan);
        assert_eq!(session.provider_id.as_deref(), Some("prov-2"));
        assert_eq!(session.model.as_deref(), Some("model-x"));
        assert_eq!(
            session.messages.len(),
            before.len(),
            "messages must be untouched by a metadata patch"
        );
        assert_eq!(session.messages[0].text, before[0].text);

        // An empty title and an unknown mode are rejected instead of silently wiping the title / falling back to Agent.
        let err = apply_session_patch(
            &mut session,
            SessionPatch {
                title: Some("   ".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("empty"), "{err}");
        let err = apply_session_patch(
            &mut session,
            SessionPatch {
                mode: Some("turbo".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("unknown mode"), "{err}");
        assert_eq!(session.mode, orbit_ai::AiMode::Plan);
        assert_eq!(session.title, "Renamed chat");
    }

    #[test]
    fn reads_supported_definition_file() {
        let path = temp_file("petstore.yaml", "openapi: 3.0.0\n");
        let file = read_definition_file(path.to_str().unwrap()).unwrap();
        assert_eq!(file.name, "petstore.yaml");
        assert_eq!(file.text, "openapi: 3.0.0\n");
        assert!(!file.truncated);
        assert_eq!(
            file.bytes, 15,
            "byte count is shown as the file size on chips"
        );
    }

    #[test]
    fn rejects_unknown_extension_with_actionable_message() {
        // The allowlist is half the security boundary: it must not become an "arbitrary file read" tool
        let path = temp_file("secrets.env", "TOKEN=abc");
        let err = read_definition_file(path.to_str().unwrap()).unwrap_err();
        let msg = err.user_message();
        assert!(msg.contains("unsupported file type"), "{msg}");
        assert!(
            msg.contains("json"),
            "must tell the user which types are supported: {msg}"
        );
    }

    #[test]
    fn rejects_missing_path_and_directory() {
        assert!(read_definition_file("").is_err());
        let path = temp_file("x.json", "{}");
        let dir = path.parent().unwrap();
        assert!(read_definition_file(dir.to_str().unwrap()).is_err());
    }

    #[test]
    fn truncates_oversized_content_before_injecting() {
        let big = "a".repeat(MAX_REFERENCE_CHARS + 500);
        let path = temp_file("big.json", &big);
        let file = read_definition_file(path.to_str().unwrap()).unwrap();
        assert!(file.truncated);
        assert!(file.text.chars().count() < big.chars().count());
        assert!(file.text.ends_with("truncated)"));
    }
}
