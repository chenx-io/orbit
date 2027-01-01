//! Execution host for AI tools (Tauri side): binds the `orbit_ai::ToolHost` contract to real data and the execution engine.
//!
//! Division of labor (boundary with `orbit-ai`):
//! - **Mode gating and confirmation** are handled solely by the Agent (this file does no second-guessing and assumes the invoked tools are already approved);
//! - This file owns "how to change data", "how to run", "how to write plans", and "explaining results in plain language";
//! - Write operations first pass strong-typed validation via `orbit_ai::tools::validate`, then emit a `DataChanged` event after persisting,
//!   so the frontend reloads its snapshot accordingly.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use orbit_ai::plan::PlanArtifact;
use orbit_ai::proposal::{Proposal, ProposalAction};
use orbit_ai::session::SessionStore;
use orbit_ai::tools::validate as vd;
use orbit_ai::tools::{ToolHost, ToolOutcome};
use orbit_ai::{AiError, AiResult, EventBus};
use orbit_config::{ActionTemplate, DataSourceConfig, RequestAction};
use orbit_data::model::{
    ActionTemplateEntry, ApiRequest, Collection, CollectionItem, Environment, HttpRequest,
    Scenario, ScenarioDataSet, ScenarioFolder, ScenarioStep, TestSuite, Workspace,
};
use orbit_data::{DataService, FileStorage};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::commands::ai_plan;

/// Hard cap for a single load test (AI-triggered load tests must be bounded, to avoid an accidental overload taking down the target service).
pub const MAX_AI_VUS: u32 = 100;
/// Duration cap for a single load test (seconds).
pub const MAX_AI_DURATION_SECS: u64 = 120;
/// Arrival-rate cap for an AI-run open-model load test (requests per second).
pub const MAX_AI_RATE: u32 = 500;
/// Cap on the number of plan executions one data-driven scenario run may issue (rows × iterations).
const MAX_AI_DATA_RUNS: usize = 50;
/// Character cap for the response body fed back to the model.
const BODY_EXCERPT_CHARS: usize = 4_000;

/// Everything about one write operation: argument validation -> validated entity -> persist action -> diff for display.
///
/// Separating "prepare" from "persist" ensures **validation errors happen before persisting** (error text is fed back to the model to correct),
/// rather than writing bad data and rolling back afterwards.
enum WriteOp {
    CreateCollection(Collection),
    CreateRequest {
        request: ApiRequest,
        collection_id: String,
        parent_id: Option<String>,
    },
    UpdateRequest(ApiRequest),
    /// Create / update a script-library entry (a workspace-level reusable action).
    SaveActionTemplate(ActionTemplateEntry),
    /// Delete a script-library entry (requests referencing it become dangling; requests keep working but an error is logged).
    DeleteActionTemplate(String),
    CreateScenarioFolder(ScenarioFolder),
    CreateScenario(Scenario),
    UpdateScenario(Scenario),
    CreateSuite(TestSuite),
    UpdateSuite(TestSuite),
    CreateDataSet(ScenarioDataSet),
    UpdateDataSet(ScenarioDataSet),
    CreateEnvironment(Environment),
    UpdateEnvironment(Environment),
    /// Create / update a data source in the global connection registry (also re-registers in the runtime registry).
    CreateDataSource(DataSourceConfig),
    UpdateDataSource(DataSourceConfig),
    DeleteDataSource(String),
    DeleteRequest {
        id: String,
        collection_id: Option<String>,
        parent_id: Option<String>,
    },
    DeleteScenario(String),
    DeleteSuite(String),
    DeleteDataSet(String),
}

struct Prepared {
    scope: &'static str,
    title: String,
    target: String,
    action: ProposalAction,
    before: Option<Value>,
    after: Value,
    op: WriteOp,
}

/// Registry of applied AI writes that can still be undone, in application order.
///
/// The frontend's change cards live for the current run only, so an in-process registry is enough: it is paired with
/// the proposal ids the cards carry. Survives only until the app exits (reverting after a restart is intentionally not offered).
pub type AppliedWrites = Arc<std::sync::Mutex<Vec<AppliedWrite>>>;

/// One applied AI write plus everything needed to undo it.
#[derive(Clone)]
pub struct AppliedWrite {
    /// Proposal id (the handle the frontend sends back when the user hits "revert").
    pub proposal_id: String,
    /// Turn that produced the write, so "revert this turn" can walk its writes newest-first.
    pub turn_id: String,
    /// Data scope reported through `DataChanged`.
    pub scope: &'static str,
    /// Human-readable title, reused in revert error messages.
    pub title: String,
    /// Workspace the write landed in (guards such as "collection is empty" need it).
    pub workspace_id: String,
    /// The inverse operation.
    pub undo: UndoOp,
}

/// Inverse of one persisted write.
///
/// Updates restore the proposal's `before` snapshot; creations are removed again. Removal carries emptiness guards so a
/// revert can never orphan objects that were not part of the same change.
#[derive(Clone)]
pub enum UndoOp {
    RemoveCollection {
        id: String,
    },
    RemoveRequest {
        id: String,
        collection_id: Option<String>,
    },
    RestoreRequest(Box<ApiRequest>),
    RemoveActionTemplate {
        id: String,
    },
    RestoreActionTemplate {
        template: Box<ActionTemplate>,
    },
    RemoveScenarioFolder {
        id: String,
    },
    RemoveScenario {
        id: String,
    },
    RestoreScenario(Box<Scenario>),
    RemoveSuite {
        id: String,
    },
    RestoreSuite(Box<TestSuite>),
    RemoveDataSet {
        id: String,
    },
    RestoreDataSet(Box<ScenarioDataSet>),
    RemoveEnvironment {
        id: String,
    },
    RestoreEnvironment(Box<Environment>),
    RemoveDataSource {
        id: String,
    },
    RestoreDataSource(Box<DataSourceConfig>),
    /// Undo of a deletion: re-insert the request entity and (when it lived in a collection tree) its node.
    RestoreDeletedRequest {
        request: Box<ApiRequest>,
        collection_id: Option<String>,
        parent_id: Option<String>,
    },
}

/// Tauri host.
pub struct TauriToolHost {
    pub data: Arc<DataService<FileStorage>>,
    pub data_sources: Arc<orbit_datasource::DataSourceRegistry>,
    pub cookie_jar: Arc<tokio::sync::Mutex<orbit_engine::cookie_jar::CookieJar>>,
    pub workspace_id: String,
    pub app_data_dir: std::path::PathBuf,
    pub bus: EventBus,
    /// Session store (plan-mode plans are persisted along with the session).
    pub sessions: SessionStore,
    /// Session id this turn belongs to.
    pub session_id: String,
    /// Cancellation token of the turn this host serves: long-running execution tools (HTTP request / scenario / suite /
    /// load test) watch it so pressing "stop" interrupts the real traffic instead of only stopping the UI.
    pub cancel: CancellationToken,
    /// Turn this host belongs to (tagged onto applied writes for "revert this turn").
    pub turn_id: String,
    /// Applied writes that can still be undone.
    pub applied: AppliedWrites,
}

impl TauriToolHost {
    fn ws(&self) -> String {
        self.workspace_id.clone()
    }

    fn tool_err(name: &str, msg: impl Into<String>) -> AiError {
        AiError::Tool {
            name: name.to_string(),
            message: msg.into(),
        }
    }

    /// Scenario steps must reference **HTTP** requests: the assistant cannot run other protocols, so a scenario carrying
    /// a non-HTTP request step would be unverifiable here. Unknown ids are left alone (they may be created later).
    fn ensure_http_only_steps(&self, steps: &[ScenarioStep]) -> Result<(), String> {
        for step in steps {
            match step {
                ScenarioStep::Request(req) => {
                    if let Some(rid) = req.request_id.as_deref() {
                        if let Some(existing) = self.data.request(rid) {
                            if !matches!(existing, ApiRequest::Http(_)) {
                                return Err(format!(
                                    "step `{}` references request {rid}, which uses protocol `{}`: the assistant can only build and run HTTP scenarios — drop that step or use an HTTP request",
                                    req.base.name,
                                    existing.protocol()
                                ));
                            }
                        }
                    }
                }
                ScenarioStep::Loop(s) => self.ensure_http_only_steps(&s.children)?,
                ScenarioStep::Condition(s) => {
                    self.ensure_http_only_steps(&s.children)?;
                    self.ensure_http_only_steps(&s.else_children)?;
                }
                ScenarioStep::Group(s) => self.ensure_http_only_steps(&s.children)?,
                ScenarioStep::Wait(_) | ScenarioStep::Setvar(_) => {}
            }
        }
        Ok(())
    }

    fn notify_changed(&self, scope: &str) {
        self.bus.push(orbit_ai::AiEvent::DataChanged {
            scope: scope.into(),
        });
    }

    // ─── Read ───────────────────────────────────────────

    fn collections_tree(&self) -> Value {
        let ws = self.ws();
        let collections = self.data.collections_in(&ws);
        let tree: Vec<Value> = collections
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "name": c.name,
                    "items": self.items_json(&c.items),
                })
            })
            .collect();
        json!({ "collections": tree })
    }

    fn items_json(&self, items: &[CollectionItem]) -> Vec<Value> {
        items
            .iter()
            .map(|item| match item {
                CollectionItem::Folder { id, name, items } => json!({
                    "type": "folder",
                    "id": id,
                    "name": name,
                    "items": self.items_json(items),
                }),
                CollectionItem::Request { id, request_id } => {
                    let (name, protocol, method, url) = match self.data.request(request_id) {
                        Some(r) => (
                            r.name().to_string(),
                            r.protocol().to_string(),
                            match &r {
                                ApiRequest::Http(h) => h.method.clone(),
                                _ => String::new(),
                            },
                            match &r {
                                ApiRequest::Http(h) => ai_plan::resolve_request_url(h),
                                _ => String::new(),
                            },
                        ),
                        None => (
                            "(deleted)".into(),
                            String::new(),
                            String::new(),
                            String::new(),
                        ),
                    };
                    json!({
                        "type": "request",
                        "id": id,
                        "requestId": request_id,
                        "name": name,
                        "protocol": protocol,
                        "method": method,
                        "url": url,
                    })
                }
                other => json!({ "type": "grpc", "id": other.id() }),
            })
            .collect()
    }

    /// Walk the collection tree collecting "request id -> owning collection/parent node".
    fn request_owners(&self) -> HashMap<String, (String, Option<String>)> {
        fn walk(
            items: &[CollectionItem],
            collection_id: &str,
            parent: Option<&str>,
            out: &mut HashMap<String, (String, Option<String>)>,
        ) {
            for item in items {
                match item {
                    CollectionItem::Request { request_id, .. } => {
                        out.insert(
                            request_id.clone(),
                            (collection_id.to_string(), parent.map(str::to_string)),
                        );
                    }
                    CollectionItem::Folder { id, items, .. } => {
                        walk(items, collection_id, Some(id), out);
                    }
                    _ => {}
                }
            }
        }
        let mut out = HashMap::new();
        for c in self.data.collections_in(&self.ws()) {
            walk(&c.items, &c.id, None, &mut out);
        }
        out
    }

    fn list_requests(&self, collection_id: Option<&str>, limit: usize) -> Value {
        let ws = self.ws();
        let owners = self.request_owners();
        let mut rows = Vec::new();
        for (id, req) in self.data.requests() {
            let owner = owners.get(&id);
            if let Some(filter) = collection_id {
                if owner.map(|(c, _)| c.as_str()) != Some(filter) {
                    continue;
                }
            }
            let (method, url) = match &req {
                ApiRequest::Http(h) => (h.method.clone(), ai_plan::resolve_request_url(h)),
                other => (String::new(), other.name().to_string()),
            };
            rows.push(json!({
                "id": id,
                "name": req.name(),
                "protocol": req.protocol(),
                "method": method,
                "url": url,
                // Only HTTP is open to the assistant: non-HTTP requests are listed for reference but must not be edited or run.
                "runnable": matches!(req, ApiRequest::Http(_)),
                "collectionId": owner.map(|(c, _)| c.clone()),
                "hasPrereqScript": req.prereq_script().is_some_and(|s| !s.trim().is_empty()),
                "hasPostreqScript": req.postreq_script().is_some_and(|s| !s.trim().is_empty()),
            }));
        }
        let _ = ws;
        cap_rows(rows, limit, "requests", "Pass collectionId to filter by collection, or a larger limit (max 200); read one request in full with get_request.")
    }

    fn environments_json(&self) -> Value {
        let ws = self.ws();
        let active = self.data.active_env_in(&ws);
        let envs: Vec<Value> = self
            .data
            .environments_in(&ws)
            .iter()
            .map(|e| {
                json!({
                    "id": e.id,
                    "name": e.name,
                    "variables": e.variables.keys().cloned().collect::<Vec<_>>(),
                    "secrets": e.secrets.keys().cloned().collect::<Vec<_>>(),
                    "active": Some(&e.id) == active.as_ref(),
                })
            })
            .collect();
        let global = self.data.global_variables_in(&ws);
        json!({
            "environments": envs,
            "globalVariables": global.keys().cloned().collect::<Vec<_>>(),
            "globalSecrets": self.data.global_secrets_in(&ws).keys().cloned().collect::<Vec<_>>(),
        })
    }

    fn models_json(&self) -> Value {
        let ws = self.ws();
        let rows: Vec<Value> = self
            .data
            .models_in(&ws)
            .iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "name": m.name,
                    "description": m.description,
                    "fields": m.fields.iter().map(|f| json!({
                        "name": f.name,
                        "type": f.r#type,
                        "required": f.required.unwrap_or(false),
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        json!({ "models": rows })
    }

    fn scenarios_json(&self, limit: usize) -> Value {
        let ws = self.ws();
        let folders = self.data.scenario_folders_in(&ws);
        let scenarios: Vec<Value> = self
            .data
            .scenarios_in(&ws)
            .iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "name": s.name,
                    "folderId": s.folder_id,
                    "folderName": s.folder_id.as_deref()
                        .and_then(|f| folders.iter().find(|x| x.id == f))
                        .map(|f| f.name.clone()),
                    "priority": s.priority,
                    "stepCount": s.steps.len(),
                    "envId": s.env_id,
                    "useDataSet": s.use_data_set.unwrap_or(false),
                })
            })
            .collect();
        let suites: Vec<Value> = self
            .data
            .scenario_suites_in(&ws)
            .iter()
            .map(|s| json!({ "id": s.id, "name": s.name, "runMode": s.run_mode, "memberCount": s.member_ids.len() }))
            .collect();
        let folders_json: Vec<Value> = folders
            .iter()
            .map(|f| json!({ "id": f.id, "name": f.name, "parentId": f.parent_id }))
            .collect();
        let data_sets: Vec<Value> = self
            .data
            .scenario_data_sets_in(&ws)
            .iter()
            .map(|d| {
                json!({
                    "id": d.id,
                    "name": d.name,
                    "columns": d.columns,
                    "rowCount": d.row_count,
                    "mode": d.mode,
                })
            })
            .collect();
        let counts = json!({
            "scenarios": scenarios.len(),
            "suites": suites.len(),
            "folders": folders_json.len(),
            "dataSets": data_sets.len(),
        });
        let truncated = scenarios.len() > limit
            || suites.len() > limit
            || folders_json.len() > limit
            || data_sets.len() > limit;
        let mut out = json!({
            "total": counts,
            "truncated": truncated,
            "scenarios": cap_ts(scenarios, limit),
            "suites": cap_ts(suites, limit),
            "folders": cap_ts(folders_json, limit),
            "dataSets": cap_ts(data_sets, limit),
        });
        if truncated {
            out["hint"] = json!(
                "Each list above is capped and total.* holds the real counts: pass a larger limit (max 200) if the item you need is missing."
            );
        }
        out
    }

    fn history_json(&self, limit: usize) -> Value {
        let ws = self.ws();
        let rows: Vec<Value> = self
            .data
            .history_in(&ws)
            .into_iter()
            .take(limit.clamp(1, 100))
            .map(|h| {
                json!({
                    "name": h.name,
                    "method": h.method,
                    "url": h.url,
                    "status": h.status,
                    "durationMs": h.duration,
                    "at": h.timestamp,
                })
            })
            .collect();
        json!({ "history": rows })
    }

    /// Read automation run-report summaries (`<app_data>/scenario_reports/*.json`).
    /// Raw run-report objects from `<app_data>/scenario_reports/*.json` (used by list_reports summaries and get_report detail).
    fn raw_reports(&self) -> Vec<Value> {
        let dir = self.app_data_dir.join("scenario_reports");
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(&path) {
                    if let Ok(mut v) = serde_json::from_str::<Value>(&text) {
                        // Some older reports may lack an inline id: fall back to the file stem so it can still be addressed
                        if v.get("id")
                            .and_then(|s| s.as_str())
                            .is_none_or(str::is_empty)
                        {
                            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                                v["id"] = json!(stem);
                            }
                        }
                        out.push(v);
                    }
                }
            }
        }
        out.sort_by_key(|r| {
            std::cmp::Reverse(r.get("startedAt").and_then(|v| v.as_i64()).unwrap_or(0))
        });
        out
    }

    fn reports_json(&self, limit: usize) -> Value {
        let mut rows: Vec<Value> = self
            .raw_reports()
            .into_iter()
            .map(|v| {
                json!({
                    "id": v.get("id"),
                    "targetName": v.get("targetName"),
                    "targetType": v.get("targetType"),
                    "status": v.get("status"),
                    "startedAt": v.get("startedAt"),
                    "durationMs": v.get("durationMs"),
                    "totalPass": v.get("totalPass"),
                    "totalFail": v.get("totalFail"),
                    "runMode": v.get("runMode"),
                })
            })
            .collect();
        rows.truncate(limit.clamp(1, 50));
        json!({ "reports": rows })
    }

    /// Script-library entry list (with full actions): used by `list_action_templates` and action validation.
    fn action_templates(&self) -> Vec<ActionTemplate> {
        self.data.action_templates_in(&self.ws())
    }

    /// External lists needed for action validation: available data-source ids + workspace entry ids.
    ///
    /// If an AI-fabricated id (data source / library entry) were let through, it would only fail at **execution time**,
    /// showing the user "query failed" instead of "the id is wrong" - so we block them before persisting and feed back the available lists.
    fn action_env(&self) -> vd::ActionEnv {
        vd::ActionEnv::new(
            self.data.data_sources().into_iter().map(|c| c.id).collect(),
            self.action_templates().into_iter().map(|t| t.id).collect(),
        )
    }

    /// Names of the requests referencing this library entry (the blast radius of an update / deletion).
    /// Workspace-scoped through `request_owners`, so refs living in other workspaces are not reported.
    fn template_usage_names(&self, template_id: &str) -> Vec<String> {
        let mut names: Vec<String> = self
            .request_owners()
            .keys()
            .filter_map(|id| {
                let req = self.data.request(id)?;
                let used = req
                    .pre_resolve_actions()
                    .iter()
                    .chain(req.pre_actions())
                    .chain(req.post_actions())
                    .any(|a| {
                        matches!(
                            a,
                            RequestAction::Ref { library_id, .. } if library_id == template_id
                        )
                    });
                used.then(|| req.name().to_string())
            })
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Short list of referencing request names for a change card / summary (keeps the model-side text small).
    fn template_usage_hint(&self, template_id: &str) -> (usize, String) {
        let names = self.template_usage_names(template_id);
        let shown: Vec<&str> = names.iter().take(5).map(String::as_str).collect();
        let mut hint = shown.join(", ");
        if names.len() > shown.len() {
            hint.push_str(&format!(", +{} more", names.len() - shown.len()));
        }
        (names.len(), hint)
    }

    fn template_usages(&self, template_id: &str) -> usize {
        self.template_usage_names(template_id).len()
    }

    /// `list_action_templates` response body: id / name / description / kind / full action / reference count.
    fn action_templates_json(&self, limit: usize) -> Value {
        let rows: Vec<Value> = self
            .action_templates()
            .iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "name": t.name,
                    "description": t.description,
                    "kind": t.action.kind(),
                    "action": serde_json::to_value(&t.action).unwrap_or(Value::Null),
                    "usages": self.template_usages(&t.id),
                })
            })
            .collect();
        cap_rows(
            rows,
            limit,
            "templates",
            "Pass a larger limit (max 200) to list more library items.",
        )
    }

    /// `list_data_sources` response body: **only id / name / kind**, never connection strings or credentials.
    fn data_sources_json(&self) -> Value {
        let rows: Vec<Value> = self
            .data
            .data_sources()
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "name": c.name,
                    "kind": c.kind.to_string(),
                })
            })
            .collect();
        json!({ "dataSources": rows })
    }

    // ─── Write-operation preparation (shared by preview and call) ────────────────

    fn prepare(&self, name: &str, args: &Value) -> AiResult<Option<Prepared>> {
        let ws = self.ws();
        let prepared = match name {
            "create_collection" => {
                let name_arg = vd::require_str(args, "name")?;
                let entity = vd::normalize_collection(
                    &json!({ "name": name_arg, "description": vd::opt_str(args, "description") }),
                    &ws,
                )
                .map_err(|e| Self::tool_err(name, e.user_message()))?;
                Prepared {
                    scope: "collection",
                    title: format!("Create collection: {}", entity.name),
                    target: format!("Workspace {}", self.workspace_name()),
                    action: ProposalAction::CreateCollection,
                    before: None,
                    after: serde_json::to_value(&entity)?,
                    op: WriteOp::CreateCollection(entity),
                }
            }
            "create_request" => {
                let collection_id = vd::require_str(args, "collectionId")?;
                let parent_id = vd::opt_str(args, "parentId");
                let raw = args
                    .get("request")
                    .ok_or_else(|| Self::tool_err(name, "missing request argument"))?;
                let entity = vd::normalize_request_with_env(raw, &self.action_env())
                    .map_err(|e| Self::tool_err(name, e.user_message()))?;
                let collection = self
                    .data
                    .collections_in(&ws)
                    .into_iter()
                    .find(|c| c.id == collection_id)
                    .ok_or_else(|| {
                        Self::tool_err(
                            name,
                            format!("collection {collection_id} does not exist; call list_collections first"),
                        )
                    })?;
                if let Some(pid) = parent_id.as_deref() {
                    if !collection_has_node(&collection.items, pid) {
                        return Err(Self::tool_err(
                            name,
                            format!("folder {pid} is not in that collection"),
                        ));
                    }
                }
                Prepared {
                    scope: "request",
                    title: format!("Create request: {}", entity.name()),
                    target: format!("Collection {}", collection.name),
                    action: ProposalAction::CreateRequest {
                        collection_id: collection_id.clone(),
                        parent_id: parent_id.clone(),
                    },
                    before: None,
                    after: serde_json::to_value(&entity)?,
                    op: WriteOp::CreateRequest {
                        request: entity,
                        collection_id,
                        parent_id,
                    },
                }
            }
            "update_request" => {
                let request_id = vd::require_str(args, "requestId")?;
                let patch = args
                    .get("patch")
                    .ok_or_else(|| Self::tool_err(name, "missing patch argument"))?;
                let existing = self.data.request(&request_id).ok_or_else(|| {
                    Self::tool_err(
                        name,
                        format!(
                            "request {request_id} does not exist: the id must come from a list_requests / get_request result, \
                             or this turn's create_request summary; do not spell it from memory"
                        ),
                    )
                })?;
                let before_json = serde_json::to_value(&existing)?;
                let mut merged = before_json.clone();
                vd::merge_patch(&mut merged, patch);
                merged["id"] = json!(request_id);
                // Only the action fields the patch actually resends are re-checked. A patch that leaves the actions
                // alone must not be blocked by a legacy bad reference stored on the request (e.g. a db action whose
                // datasource was deleted): the model has no tool to create datasources and cannot repair it.
                //
                // When the patch DOES resend an action array, the stored entries it merely repeats are not the
                // model's output either: the array is compared item by item (canonical view, so the items match what
                // the model read from get_request) and only the added / changed positions are validated. Checking the
                // whole field again would make "append one action by resending the list" fail on a legacy bad entry —
                // the very incident this scoping exists for.
                let mut touched_fields: Vec<&'static str> = Vec::new();
                if ["preActions", "preResolveActions", "prereqScript"]
                    .iter()
                    .any(|f| patch.get(*f).is_some())
                {
                    touched_fields.push("preActions");
                }
                if ["postActions", "postreqScript"]
                    .iter()
                    .any(|f| patch.get(*f).is_some())
                {
                    touched_fields.push("postActions");
                }
                let positions = if touched_fields.is_empty() {
                    None
                } else {
                    changed_action_positions(&before_json, &merged, &touched_fields)
                };
                let scope = match (&positions, touched_fields.is_empty()) {
                    (_, true) => vd::ActionRefScope::Skip,
                    (Some(pos), false) => vd::ActionRefScope::Only(pos),
                    // Canonicalizing either side failed (e.g. an unparsable stored action): keep the coarse check.
                    (None, false) => vd::ActionRefScope::Fields(&touched_fields),
                };
                let entity =
                    vd::normalize_request_with_env_scope(&merged, &self.action_env(), scope)
                        .map_err(|e| Self::tool_err(name, e.user_message()))?;
                Prepared {
                    scope: "request",
                    title: format!("Update request: {}", entity.name()),
                    target: format!("Request {}", existing.name()),
                    action: ProposalAction::UpdateRequest {
                        request_id: request_id.clone(),
                    },
                    before: Some(before_json.clone()),
                    after: serde_json::to_value(&entity)?,
                    op: WriteOp::UpdateRequest(entity),
                }
            }
            // ── Action-level editing (a single action in the pre / post list) ──
            //
            // Why not let the model resend the whole preActions table: patch uses JSON Merge Patch, and arrays are **replaced wholesale**,
            // so one missing field loses content. Here the host reads the current action, edits it at the given index, then persists the whole thing.
            "edit_action" => {
                let request_id = vd::require_str(args, "requestId")?;
                let list = vd::ActionList::parse(&vd::require_str(args, "list")?)?;
                let op_name = vd::require_str(args, "op")?.to_ascii_lowercase();
                let existing = self.data.request(&request_id).ok_or_else(|| {
                    Self::tool_err(
                        name,
                        format!(
                            "request {request_id} does not exist: the id must come from a list_requests / get_request result"
                        ),
                    )
                })?;
                let mut value = serde_json::to_value(&existing)?;
                // Work on the canonical (execution-order) list right away: the indices then mean the same thing for
                // lookup, for the proposal summary and for the validation scope below (get_request returns that view).
                if let Some(obj) = value.as_object_mut() {
                    vd::canonicalize_actions(obj)
                        .map_err(|e| Self::tool_err(name, e.user_message()))?;
                }
                let field = list.field();
                let index_of = |key: &str| -> AiResult<usize> {
                    vd::require_index(args, key).map_err(|e| Self::tool_err(name, e.user_message()))
                };
                let target_of = |index: usize| value.get(field).and_then(|v| v.get(index)).cloned();
                let len_before = value
                    .get(field)
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);

                // `touched` = the index in the canonical list this call writes to; only that action is checked
                // afterwards (see ActionRefScope). delete / move introduce no new references.
                let (op, target, touched, verb) = match op_name.as_str() {
                    "update" => {
                        let index = index_of("index")?;
                        // `action` is accepted as an alias for `patch`: the model sometimes sends the whole action
                        // instead of just the changed fields (merge patch keeps this harmless).
                        let patch = args
                            .get("patch")
                            .or_else(|| args.get("action"))
                            .cloned()
                            .ok_or_else(|| {
                                Self::tool_err(
                                    name,
                                    "op=update needs a `patch` object with the fields to change (e.g. {\"sql\":\"SELECT 1\"})",
                                )
                            })?;
                        (
                            vd::ActionOp::Update { index, patch },
                            target_of(index),
                            Some(index),
                            "Update",
                        )
                    }
                    "insert" => {
                        let raw = args
                            .get("action")
                            .cloned()
                            .ok_or_else(|| {
                                Self::tool_err(
                                    name,
                                    "op=insert needs an `action` object to insert (e.g. {\"type\":\"script\",\"code\":\"…\"})",
                                )
                            })?;
                        // Normalize first (tolerating a bare string / missing type), while blocking "inserting the built-in interpolation node"
                        let action = vd::normalize_single_action(&raw)
                            .map_err(|e| Self::tool_err(name, e.user_message()))?;
                        let at = vd::opt_u64(args, "index")
                            .map(|v| v as usize)
                            .unwrap_or(len_before);
                        (
                            vd::ActionOp::Insert {
                                index: vd::opt_u64(args, "index").map(|v| v as usize),
                                action: action.clone(),
                            },
                            Some(action),
                            Some(at),
                            "Insert",
                        )
                    }
                    "delete" => {
                        let index = index_of("index")?;
                        (
                            vd::ActionOp::Delete { index },
                            target_of(index),
                            None,
                            "Delete",
                        )
                    }
                    "move" => {
                        // `from` is accepted for index so a model used to a "from/to" pair is not punished for it.
                        let from = if args.get("index").is_some() {
                            index_of("index")?
                        } else {
                            index_of("from")?
                        };
                        let to = index_of("to")?;
                        (
                            vd::ActionOp::Move { from, to },
                            target_of(from),
                            None,
                            "Move",
                        )
                    }
                    other => {
                        return Err(Self::tool_err(
                            name,
                            format!(
                                "unknown op `{other}`: use \"update\" (patch index), \"insert\" (action at index), \"delete\" (index) or \"move\" (index -> to)"
                            ),
                        ));
                    }
                };
                let what = target
                    .as_ref()
                    .map(vd::action_summary)
                    .unwrap_or_else(|| "action".to_string());
                let title = format!("{verb} {}: {what}", list.label());
                vd::edit_actions(&mut value, list, op)
                    .map_err(|e| Self::tool_err(name, e.user_message()))?;
                value["id"] = json!(request_id);
                let touched_slots: Vec<(&str, usize)> =
                    touched.map(|i| (field, i)).into_iter().collect();
                let scope = if touched_slots.is_empty() {
                    vd::ActionRefScope::Skip
                } else {
                    vd::ActionRefScope::Only(&touched_slots)
                };
                let entity =
                    vd::normalize_request_with_env_scope(&value, &self.action_env(), scope)
                        .map_err(|e| Self::tool_err(name, e.user_message()))?;
                Prepared {
                    scope: "request",
                    title,
                    target: format!("Request {}", existing.name()),
                    action: ProposalAction::UpdateRequest {
                        request_id: request_id.clone(),
                    },
                    before: Some(serde_json::to_value(&existing)?),
                    after: serde_json::to_value(&entity)?,
                    op: WriteOp::UpdateRequest(entity),
                }
            }
            // ── Script-library entries (workspace-level reusable actions) ──
            "save_action_template" => {
                let template_id = vd::opt_str(args, "templateId");
                let input = vd::normalize_action_template(
                    &vd::require_str(args, "name")?,
                    vd::opt_str(args, "description"),
                    args.get("action")
                        .ok_or_else(|| Self::tool_err(name, "missing action argument"))?,
                )
                .map_err(|e| Self::tool_err(name, e.user_message()))?;
                let templates = self.action_templates();
                let existing = template_id
                    .as_ref()
                    .and_then(|id| templates.iter().find(|t| &t.id == id).cloned());
                if let (Some(id), None) = (&template_id, &existing) {
                    return Err(Self::tool_err(
                        name,
                        format!("library entry {id} does not exist (use list_action_templates to get a real id)"),
                    ));
                }
                // On create append to the end (sort value = max + 1); on update keep it unchanged
                let sort_index = existing.as_ref().map(|t| t.sort_index).unwrap_or_else(|| {
                    templates
                        .iter()
                        .map(|t| t.sort_index + 1)
                        .max()
                        .unwrap_or(0)
                });
                let mut template = match &existing {
                    Some(t) => t.clone(),
                    None => ActionTemplate::new(
                        uuid::Uuid::new_v4().to_string(),
                        input.name.clone(),
                        input.action.clone(),
                    ),
                };
                template.name = input.name.clone();
                template.description = input.description.clone();
                template.action = input.action.clone();
                template.sort_index = sort_index;
                let verb = if existing.is_some() {
                    "Update"
                } else {
                    "Create"
                };
                // Updating an entry changes the expanded action in every referencing request at once:
                // put the blast radius on the change card, not just in the tool description.
                let (usage_count, usage_hint) = template_id
                    .as_ref()
                    .map(|id| self.template_usage_hint(id))
                    .unwrap_or((0, String::new()));
                let target = if usage_count > 0 {
                    format!(
                        "Script library (workspace {}; affects {} request(s): {})",
                        self.workspace_name(),
                        usage_count,
                        usage_hint
                    )
                } else {
                    format!("Script library (workspace {})", self.workspace_name())
                };
                Prepared {
                    scope: "actionlib",
                    title: format!("{verb} script-library entry: {}", template.name),
                    target,
                    action: ProposalAction::SaveActionTemplate {
                        template_id: template_id.clone(),
                    },
                    before: existing.as_ref().map(serde_json::to_value).transpose()?,
                    after: serde_json::to_value(&template)?,
                    op: WriteOp::SaveActionTemplate(ActionTemplateEntry::new(ws.clone(), template)),
                }
            }
            "delete_action_template" => {
                let id = vd::require_str(args, "templateId")?;
                let existing = self
                    .action_templates()
                    .into_iter()
                    .find(|t| t.id == id)
                    .ok_or_else(|| {
                        Self::tool_err(
                            name,
                            format!("library entry {id} does not exist (use list_action_templates to get a real id)"),
                        )
                    })?;
                let (usages, usage_hint) = self.template_usage_hint(&id);
                let target = if usages > 0 {
                    format!("Script library ({usages} request(s) referencing it: {usage_hint})")
                } else {
                    "Script library (no referencing requests)".to_string()
                };
                Prepared {
                    scope: "actionlib",
                    title: format!("Delete script-library entry: {}", existing.name),
                    target,
                    action: ProposalAction::DeleteActionTemplate {
                        template_id: id.clone(),
                    },
                    before: Some(serde_json::to_value(&existing)?),
                    // "The whole thing is gone": the change card reports Removed per field, not a vague one-line "changed"
                    after: json!({}),
                    op: WriteOp::DeleteActionTemplate(id),
                }
            }
            "create_scenario_folder" => {
                let folder = vd::normalize_scenario_folder(
                    &json!({
                        "name": vd::require_str(args, "name")?,
                        "parentId": vd::opt_str(args, "parentId"),
                    }),
                    &ws,
                )
                .map_err(|e| Self::tool_err(name, e.user_message()))?;
                Prepared {
                    scope: "scenario",
                    title: format!("Create scenario folder: {}", folder.name),
                    target: "Automation scenario library".into(),
                    action: ProposalAction::CreateScenarioFolder,
                    before: None,
                    after: serde_json::to_value(&folder)?,
                    op: WriteOp::CreateScenarioFolder(folder),
                }
            }
            "create_scenario" => {
                let mut scenario_value = args
                    .get("scenario")
                    .cloned()
                    .ok_or_else(|| Self::tool_err(name, "missing scenario argument"))?;
                if let Some(folder) = vd::opt_str(args, "folderId") {
                    scenario_value["folderId"] = json!(folder);
                }
                let entity = vd::normalize_scenario(&scenario_value, &ws)
                    .map_err(|e| Self::tool_err(name, e.user_message()))?;
                self.ensure_http_only_steps(&entity.steps)
                    .map_err(|m| Self::tool_err(name, m))?;
                let count = entity.steps.len();
                Prepared {
                    scope: "scenario",
                    title: format!("Create scenario: {} ({} steps)", entity.name, count),
                    target: "Automation scenario library".into(),
                    action: ProposalAction::CreateScenario {
                        folder_id: entity.folder_id.clone(),
                    },
                    before: None,
                    after: serde_json::to_value(&entity)?,
                    op: WriteOp::CreateScenario(entity),
                }
            }
            "update_scenario" => {
                let scenario_id = vd::require_str(args, "scenarioId")?;
                let patch = args
                    .get("patch")
                    .ok_or_else(|| Self::tool_err(name, "missing patch argument"))?;
                let existing = self
                    .data
                    .scenarios_in(&ws)
                    .into_iter()
                    .find(|s| s.id == scenario_id)
                    .ok_or_else(|| {
                        Self::tool_err(
                            name,
                            format!(
                                "scenario {scenario_id} does not exist: the id must come from a list_scenarios result, \
                                 or this turn's create_scenario summary"
                            ),
                        )
                    })?;
                let mut merged = serde_json::to_value(&existing)?;
                vd::merge_patch(&mut merged, patch);
                merged["id"] = json!(scenario_id);
                let entity = vd::normalize_scenario(&merged, &ws)
                    .map_err(|e| Self::tool_err(name, e.user_message()))?;
                self.ensure_http_only_steps(&entity.steps)
                    .map_err(|m| Self::tool_err(name, m))?;
                Prepared {
                    scope: "scenario",
                    title: format!("Update scenario: {}", entity.name),
                    target: format!("Scenario {}", existing.name),
                    action: ProposalAction::UpdateScenario {
                        scenario_id: scenario_id.clone(),
                    },
                    before: Some(serde_json::to_value(&existing)?),
                    after: serde_json::to_value(&entity)?,
                    op: WriteOp::UpdateScenario(entity),
                }
            }
            "create_suite" => {
                let raw = args
                    .get("suite")
                    .cloned()
                    .ok_or_else(|| Self::tool_err(name, "missing suite argument"))?;
                let entity = vd::normalize_suite(&raw, &ws)
                    .map_err(|e| Self::tool_err(name, e.user_message()))?;
                Prepared {
                    scope: "scenario",
                    title: format!(
                        "Create test suite: {} ({} scenarios)",
                        entity.name,
                        entity.member_ids.len()
                    ),
                    target: "Automation scenario library".into(),
                    action: ProposalAction::CreateSuite,
                    before: None,
                    after: serde_json::to_value(&entity)?,
                    op: WriteOp::CreateSuite(entity),
                }
            }
            "update_suite" => {
                let suite_id = vd::require_str(args, "suiteId")?;
                let patch = args
                    .get("patch")
                    .ok_or_else(|| Self::tool_err(name, "missing patch argument"))?;
                let existing = self
                    .data
                    .scenario_suites_in(&ws)
                    .into_iter()
                    .find(|s| s.id == suite_id)
                    .ok_or_else(|| {
                        Self::tool_err(
                            name,
                            format!(
                                "suite {suite_id} does not exist: the id must come from a list_scenarios result"
                            ),
                        )
                    })?;
                let mut merged = serde_json::to_value(&existing)?;
                vd::merge_patch(&mut merged, patch);
                merged["id"] = json!(suite_id);
                let entity = vd::normalize_suite(&merged, &ws)
                    .map_err(|e| Self::tool_err(name, e.user_message()))?;
                Prepared {
                    scope: "scenario",
                    title: format!(
                        "Update test suite: {} ({} scenarios)",
                        entity.name,
                        entity.member_ids.len()
                    ),
                    target: format!("Test suite {}", existing.name),
                    action: ProposalAction::UpdateSuite {
                        suite_id: suite_id.clone(),
                    },
                    before: Some(serde_json::to_value(&existing)?),
                    after: serde_json::to_value(&entity)?,
                    op: WriteOp::UpdateSuite(entity),
                }
            }
            "create_data_set" => {
                let raw = args
                    .get("dataSet")
                    .cloned()
                    .ok_or_else(|| Self::tool_err(name, "missing dataSet argument"))?;
                let entity = vd::normalize_data_set(&raw, &ws)
                    .map_err(|e| Self::tool_err(name, e.user_message()))?;
                Prepared {
                    scope: "scenario",
                    title: format!(
                        "Create data set: {} ({} rows)",
                        entity.name, entity.row_count
                    ),
                    target: "Automation scenario library".into(),
                    action: ProposalAction::CreateDataSet,
                    before: None,
                    after: serde_json::to_value(&entity)?,
                    op: WriteOp::CreateDataSet(entity),
                }
            }
            "update_data_set" => {
                let data_set_id = vd::require_str(args, "dataSetId")?;
                let patch = args
                    .get("patch")
                    .ok_or_else(|| Self::tool_err(name, "missing patch argument"))?;
                let existing = self
                    .data
                    .scenario_data_sets_in(&ws)
                    .into_iter()
                    .find(|d| d.id == data_set_id)
                    .ok_or_else(|| {
                        Self::tool_err(
                            name,
                            format!(
                                "data set {data_set_id} does not exist: the id must come from a list_scenarios result"
                            ),
                        )
                    })?;
                let mut merged = serde_json::to_value(&existing)?;
                vd::merge_patch(&mut merged, patch);
                merged["id"] = json!(data_set_id);
                let entity = vd::normalize_data_set(&merged, &ws)
                    .map_err(|e| Self::tool_err(name, e.user_message()))?;
                Prepared {
                    scope: "scenario",
                    title: format!(
                        "Update data set: {} ({} rows)",
                        entity.name, entity.row_count
                    ),
                    target: format!("Data set {}", existing.name),
                    action: ProposalAction::UpdateDataSet {
                        data_set_id: data_set_id.clone(),
                    },
                    before: Some(serde_json::to_value(&existing)?),
                    after: serde_json::to_value(&entity)?,
                    op: WriteOp::UpdateDataSet(entity),
                }
            }
            "create_environment" => {
                // A missing variables/secrets key is passed as null and treated as "none" by the normalizer
                let raw = json!({
                    "name": vd::require_str(args, "name")?,
                    "variables": args.get("variables").cloned().unwrap_or(Value::Null),
                    "secrets": args.get("secrets").cloned().unwrap_or(Value::Null),
                });
                let entity = vd::normalize_environment(&raw, &ws)
                    .map_err(|e| Self::tool_err(name, e.user_message()))?;
                // Secret values never leave the host: both the proposal (UI) and the tool payload (model) see masks only
                let after = redact_environment(&entity, None);
                Prepared {
                    scope: "environment",
                    title: format!("Create environment: {}", entity.name),
                    target: format!("Workspace {}", self.workspace_name()),
                    action: ProposalAction::CreateEnvironment,
                    before: None,
                    after,
                    op: WriteOp::CreateEnvironment(entity),
                }
            }
            "update_environment" => {
                let environment_id = vd::require_str(args, "environmentId")?;
                let patch = args
                    .get("patch")
                    .ok_or_else(|| Self::tool_err(name, "missing patch argument"))?;
                let existing = self
                    .data
                    .environments_in(&ws)
                    .into_iter()
                    .find(|e| e.id == environment_id)
                    .ok_or_else(|| {
                        Self::tool_err(
                            name,
                            format!(
                                "environment {environment_id} does not exist: the id must come from list_environments"
                            ),
                        )
                    })?;
                let mut merged = serde_json::to_value(&existing)?;
                vd::merge_patch(&mut merged, patch);
                merged["id"] = json!(environment_id);
                let entity = vd::normalize_environment(&merged, &ws)
                    .map_err(|e| Self::tool_err(name, e.user_message()))?;
                let before = redact_environment(&existing, None);
                let after = redact_environment(&entity, Some(&existing));
                Prepared {
                    scope: "environment",
                    title: format!("Update environment: {}", entity.name),
                    target: format!("Environment {}", existing.name),
                    action: ProposalAction::UpdateEnvironment {
                        environment_id: environment_id.clone(),
                    },
                    before: Some(before),
                    after,
                    op: WriteOp::UpdateEnvironment(entity),
                }
            }
            "create_data_source" => {
                let mut raw = json!({
                    "name": vd::require_str(args, "name")?,
                    "kind": vd::opt_str(args, "kind").unwrap_or_else(|| "mysql".into()),
                    "url": vd::require_str(args, "url")?,
                    "username": args.get("username").cloned().unwrap_or(Value::Null),
                    "password": args.get("password").cloned().unwrap_or(Value::Null),
                });
                // Only pass booleans that were actually given: JSON null would fail the bool field's deserialization.
                if let Some(v) = vd::opt_bool(args, "readonly") {
                    raw["readonly"] = json!(v);
                }
                if let Some(v) = vd::opt_bool(args, "enabled") {
                    raw["enabled"] = json!(v);
                }
                let entity = vd::normalize_data_source(&raw)
                    .map_err(|e| Self::tool_err(name, e.user_message()))?;
                Prepared {
                    scope: "datasource",
                    title: format!("Create data source: {}", entity.name),
                    target: "Data sources".into(),
                    action: ProposalAction::CreateDataSource,
                    before: None,
                    after: redact_data_source(&entity, None),
                    op: WriteOp::CreateDataSource(entity),
                }
            }
            "update_data_source" => {
                let id = vd::require_str(args, "dataSourceId")?;
                let patch = args
                    .get("patch")
                    .ok_or_else(|| Self::tool_err(name, "missing patch argument"))?;
                let existing = self
                    .data
                    .data_sources()
                    .into_iter()
                    .find(|c| c.id == id)
                    .ok_or_else(|| {
                        Self::tool_err(
                            name,
                            format!(
                                "data source {id} does not exist: the id must come from list_data_sources"
                            ),
                        )
                    })?;
                let mut merged = serde_json::to_value(&existing)?;
                vd::merge_patch(&mut merged, patch);
                merged["id"] = json!(id);
                let entity = vd::normalize_data_source(&merged)
                    .map_err(|e| Self::tool_err(name, e.user_message()))?;
                Prepared {
                    scope: "datasource",
                    title: format!("Update data source: {}", entity.name),
                    target: format!("Data source {}", existing.name),
                    action: ProposalAction::UpdateDataSource {
                        data_source_id: id.clone(),
                    },
                    before: Some(redact_data_source(&existing, None)),
                    after: redact_data_source(&entity, Some(&existing)),
                    op: WriteOp::UpdateDataSource(entity),
                }
            }
            "delete_data_source" => {
                let id = vd::require_str(args, "dataSourceId")?;
                let existing = self
                    .data
                    .data_sources()
                    .into_iter()
                    .find(|c| c.id == id)
                    .ok_or_else(|| {
                        Self::tool_err(
                            name,
                            format!("data source {id} does not exist; call list_data_sources first"),
                        )
                    })?;
                // Removing a source also strips db actions that reference it from every request: refuse while in use
                // so the model updates those actions consciously instead of silently losing them.
                let users: Vec<String> = self
                    .data
                    .requests()
                    .into_iter()
                    .filter(|(_, req)| {
                        req.pre_resolve_actions()
                            .iter()
                            .chain(req.pre_actions())
                            .chain(req.post_actions())
                            .any(|a| {
                                matches!(a, RequestAction::Db { datasource, .. } if datasource == &id)
                            })
                    })
                    .map(|(rid, req)| format!("{} ({rid})", req.name()))
                    .collect();
                if !users.is_empty() {
                    return Err(Self::tool_err(
                        name,
                        format!(
                            "data source {id} is still referenced by request(s): {}; update those requests first",
                            users.join(", ")
                        ),
                    ));
                }
                Prepared {
                    scope: "datasource",
                    title: format!("Delete data source: {}", existing.name),
                    target: format!("Data source {}", existing.name),
                    action: ProposalAction::DeleteDataSource {
                        data_source_id: id.clone(),
                    },
                    before: Some(redact_data_source(&existing, None)),
                    after: json!({}),
                    op: WriteOp::DeleteDataSource(id),
                }
            }
            "delete_request" => {
                let request_id = vd::require_str(args, "requestId")?;
                let existing = self.data.request(&request_id).ok_or_else(|| {
                    Self::tool_err(
                        name,
                        format!("request {request_id} does not exist; call list_requests first"),
                    )
                })?;
                if !matches!(existing, ApiRequest::Http(_)) {
                    return Err(Self::tool_err(
                        name,
                        format!(
                            "request {request_id} uses protocol `{}`: non-HTTP requests are read-only for the assistant and cannot be deleted here - ask the user to remove it in the interface module",
                            existing.protocol()
                        ),
                    ));
                }
                // Deleting a request that scenario steps still point at would leave them dangling (the scenario would fail
                // at run time with "endpoint does not exist"); refuse and name the scenarios so the model can update them first.
                let users: Vec<String> = self
                    .data
                    .scenarios_in(&ws)
                    .into_iter()
                    .filter(|sc| steps_reference_request(&sc.steps, &request_id))
                    .map(|sc| format!("{} ({})", sc.name, sc.id))
                    .collect();
                if !users.is_empty() {
                    return Err(Self::tool_err(
                        name,
                        format!(
                            "request {request_id} is still referenced by scenario steps: {}; update those scenarios first",
                            users.join(", ")
                        ),
                    ));
                }
                // Remember where the tree node lives so a revert can put the request back in the same place
                let placement = self.data.collections_in(&ws).into_iter().find_map(|c| {
                    locate_request_node(&c.items, &request_id).map(|parent| (c.id, parent))
                });
                let (collection_id, parent_id) = match placement {
                    Some((cid, parent)) => (Some(cid), parent),
                    None => (None, None),
                };
                Prepared {
                    scope: "request",
                    title: format!("Delete request: {}", existing.name()),
                    target: format!("Request {}", existing.name()),
                    action: ProposalAction::DeleteRequest {
                        request_id: request_id.clone(),
                    },
                    before: Some(serde_json::to_value(&existing)?),
                    after: Value::Null,
                    op: WriteOp::DeleteRequest {
                        id: request_id,
                        collection_id,
                        parent_id,
                    },
                }
            }
            "delete_scenario" => {
                let scenario_id = vd::require_str(args, "scenarioId")?;
                let existing = self
                    .data
                    .scenarios_in(&ws)
                    .into_iter()
                    .find(|sc| sc.id == scenario_id)
                    .ok_or_else(|| {
                        Self::tool_err(
                            name,
                            format!(
                                "scenario {scenario_id} does not exist; call list_scenarios first"
                            ),
                        )
                    })?;
                let suites: Vec<String> = self
                    .data
                    .scenario_suites_in(&ws)
                    .into_iter()
                    .filter(|s| s.member_ids.iter().any(|m| m == &scenario_id))
                    .map(|s| format!("{} ({})", s.name, s.id))
                    .collect();
                if !suites.is_empty() {
                    return Err(Self::tool_err(
                        name,
                        format!(
                            "scenario {scenario_id} is still a member of suite(s): {}; update those suites first",
                            suites.join(", ")
                        ),
                    ));
                }
                Prepared {
                    scope: "scenario",
                    title: format!("Delete scenario: {}", existing.name),
                    target: format!("Scenario {}", existing.name),
                    action: ProposalAction::DeleteScenario {
                        scenario_id: scenario_id.clone(),
                    },
                    before: Some(serde_json::to_value(&existing)?),
                    after: Value::Null,
                    op: WriteOp::DeleteScenario(scenario_id),
                }
            }
            "delete_suite" => {
                let suite_id = vd::require_str(args, "suiteId")?;
                let existing = self
                    .data
                    .scenario_suites_in(&ws)
                    .into_iter()
                    .find(|s| s.id == suite_id)
                    .ok_or_else(|| {
                        Self::tool_err(
                            name,
                            format!("suite {suite_id} does not exist; call list_scenarios first"),
                        )
                    })?;
                Prepared {
                    scope: "scenario",
                    title: format!(
                        "Delete suite: {} ({} members)",
                        existing.name,
                        existing.member_ids.len()
                    ),
                    target: format!("Suite {}", existing.name),
                    action: ProposalAction::DeleteSuite {
                        suite_id: suite_id.clone(),
                    },
                    before: Some(serde_json::to_value(&existing)?),
                    after: Value::Null,
                    op: WriteOp::DeleteSuite(suite_id),
                }
            }
            "delete_data_set" => {
                let data_set_id = vd::require_str(args, "dataSetId")?;
                let existing = self
                    .data
                    .scenario_data_sets_in(&ws)
                    .into_iter()
                    .find(|d| d.id == data_set_id)
                    .ok_or_else(|| {
                        Self::tool_err(
                            name,
                            format!(
                                "data set {data_set_id} does not exist; call list_scenarios first"
                            ),
                        )
                    })?;
                // Deleting a bound data set unbinds its scenarios; refuse so the binding is not silently lost
                // (and so a revert restores the exact previous state).
                let users: Vec<String> = self
                    .data
                    .scenarios_in(&ws)
                    .into_iter()
                    .filter(|sc| sc.data_set_id.as_deref() == Some(data_set_id.as_str()))
                    .map(|sc| format!("{} ({})", sc.name, sc.id))
                    .collect();
                if !users.is_empty() {
                    return Err(Self::tool_err(
                        name,
                        format!(
                            "data set {data_set_id} is still bound to scenario(s): {}; unbind or update those scenarios first",
                            users.join(", ")
                        ),
                    ));
                }
                Prepared {
                    scope: "scenario",
                    title: format!("Delete data set: {}", existing.name),
                    target: format!("Data set {}", existing.name),
                    action: ProposalAction::DeleteDataSet {
                        data_set_id: data_set_id.clone(),
                    },
                    before: Some(serde_json::to_value(&existing)?),
                    after: Value::Null,
                    op: WriteOp::DeleteDataSet(data_set_id),
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(prepared))
    }

    fn workspace_name(&self) -> String {
        self.data
            .workspaces()
            .into_iter()
            .find(|w: &Workspace| w.id == self.workspace_id)
            .map(|w| w.name)
            .unwrap_or_else(|| self.workspace_id.clone())
    }

    /// Build the inverse of a prepared write, using the `before` snapshot it already carries.
    ///
    /// Called **before** persisting, so a snapshot that cannot be read fails the tool call instead of leaving a write
    /// that can never be undone.
    fn undo_for(
        prepared: &Prepared,
        live_environment: Option<Environment>,
        live_data_source: Option<DataSourceConfig>,
    ) -> AiResult<UndoOp> {
        fn restore<T: serde::de::DeserializeOwned>(prepared: &Prepared, what: &str) -> AiResult<T> {
            let before = prepared.before.clone().ok_or_else(|| {
                AiError::Invalid(format!(
                    "{} has no before snapshot to restore",
                    prepared.title
                ))
            })?;
            serde_json::from_value(before).map_err(|e| {
                AiError::Invalid(format!("cannot read the previous {what} snapshot: {e}"))
            })
        }
        let undo = match &prepared.op {
            WriteOp::CreateCollection(c) => UndoOp::RemoveCollection { id: c.id.clone() },
            WriteOp::CreateRequest {
                request,
                collection_id,
                ..
            } => UndoOp::RemoveRequest {
                id: request.id().to_string(),
                collection_id: Some(collection_id.clone()),
            },
            WriteOp::UpdateRequest(_) => {
                UndoOp::RestoreRequest(Box::new(restore(prepared, "request")?))
            }
            // On create there is no before; on update `before` is the previous ActionTemplate (re-wrapped for the workspace on restore)
            WriteOp::SaveActionTemplate(entry) => {
                if prepared.before.is_some() {
                    UndoOp::RestoreActionTemplate {
                        template: Box::new(restore(prepared, "script-library entry")?),
                    }
                } else {
                    UndoOp::RemoveActionTemplate {
                        id: entry.template.id.clone(),
                    }
                }
            }
            WriteOp::DeleteActionTemplate(_) => UndoOp::RestoreActionTemplate {
                template: Box::new(restore(prepared, "script-library entry")?),
            },
            WriteOp::CreateScenarioFolder(f) => UndoOp::RemoveScenarioFolder { id: f.id.clone() },
            WriteOp::CreateScenario(s) => UndoOp::RemoveScenario { id: s.id.clone() },
            WriteOp::UpdateScenario(_) => {
                UndoOp::RestoreScenario(Box::new(restore(prepared, "scenario")?))
            }
            WriteOp::CreateSuite(s) => UndoOp::RemoveSuite { id: s.id.clone() },
            WriteOp::UpdateSuite(_) => UndoOp::RestoreSuite(Box::new(restore(prepared, "suite")?)),
            WriteOp::CreateDataSet(d) => UndoOp::RemoveDataSet { id: d.id.clone() },
            WriteOp::UpdateDataSet(_) => {
                UndoOp::RestoreDataSet(Box::new(restore(prepared, "data set")?))
            }
            WriteOp::CreateEnvironment(e) => UndoOp::RemoveEnvironment { id: e.id.clone() },
            // `prepared.before` is redacted (secret values masked), so the real previous entity is handed in by the caller
            WriteOp::UpdateEnvironment(e) => {
                UndoOp::RestoreEnvironment(Box::new(live_environment.ok_or_else(|| {
                    AiError::Invalid(format!("environment {} no longer exists", e.id))
                })?))
            }
            WriteOp::DeleteRequest {
                collection_id,
                parent_id,
                ..
            } => UndoOp::RestoreDeletedRequest {
                request: Box::new(restore(prepared, "request")?),
                collection_id: collection_id.clone(),
                parent_id: parent_id.clone(),
            },
            WriteOp::DeleteScenario(_) => {
                UndoOp::RestoreScenario(Box::new(restore(prepared, "scenario")?))
            }
            WriteOp::DeleteSuite(_) => UndoOp::RestoreSuite(Box::new(restore(prepared, "suite")?)),
            WriteOp::DeleteDataSet(_) => {
                UndoOp::RestoreDataSet(Box::new(restore(prepared, "data set")?))
            }
            WriteOp::CreateDataSource(c) => UndoOp::RemoveDataSource { id: c.id.clone() },
            // The proposal's before/after snapshots are redacted, so the real stored entity is handed in by the
            // caller for both updates and deletions (a revert must restore the actual credentials, not "(hidden)").
            WriteOp::UpdateDataSource(_) | WriteOp::DeleteDataSource(_) => {
                UndoOp::RestoreDataSource(Box::new(live_data_source.ok_or_else(|| {
                    AiError::Invalid(format!("{} no longer exists", prepared.title))
                })?))
            }
        };
        Ok(undo)
    }

    /// Persist.
    async fn apply(&self, op: &WriteOp) -> AiResult<()> {
        match op {
            WriteOp::CreateCollection(c) => self
                .data
                .upsert_collection(c.clone())
                .await
                .map_err(db_err)?,
            WriteOp::CreateRequest {
                request,
                collection_id,
                parent_id,
            } => {
                self.data
                    .upsert_request(request.clone())
                    .await
                    .map_err(db_err)?;
                let ws = self.ws();
                let mut collections = self.data.collections_in(&ws);
                if let Some(c) = collections.iter_mut().find(|c| c.id == *collection_id) {
                    let inserted =
                        insert_request_node(&mut c.items, request.id(), parent_id.as_deref());
                    if !inserted {
                        tracing::warn!(
                            target: "orbit_ai",
                            "request {} was written but could not be attached to collection {} (parent node {:?} not found)",
                            request.id(),
                            collection_id,
                            parent_id
                        );
                    }
                    self.data
                        .upsert_collection(c.clone())
                        .await
                        .map_err(db_err)?;
                }
            }
            WriteOp::UpdateRequest(r) => {
                self.data.upsert_request(r.clone()).await.map_err(db_err)?
            }
            WriteOp::SaveActionTemplate(entry) => self
                .data
                .upsert_action_template(entry.clone())
                .await
                .map_err(db_err)?,
            WriteOp::DeleteActionTemplate(id) => {
                self.data.remove_action_template(id).await.map_err(db_err)?
            }
            WriteOp::CreateScenarioFolder(f) => self
                .data
                .upsert_scenario_folder(f.clone())
                .await
                .map_err(db_err)?,
            WriteOp::CreateScenario(s) | WriteOp::UpdateScenario(s) => {
                self.data.upsert_scenario(s.clone()).await.map_err(db_err)?
            }
            WriteOp::CreateSuite(s) | WriteOp::UpdateSuite(s) => self
                .data
                .upsert_scenario_suite(s.clone())
                .await
                .map_err(db_err)?,
            WriteOp::CreateDataSet(d) | WriteOp::UpdateDataSet(d) => self
                .data
                .upsert_scenario_data_set(d.clone())
                .await
                .map_err(db_err)?,
            WriteOp::CreateEnvironment(e) | WriteOp::UpdateEnvironment(e) => self
                .data
                .upsert_environment(e.clone())
                .await
                .map_err(db_err)?,
            // Data sources live in both the snapshot (persistence) and the runtime registry (lazy connection pools).
            // Mirror the UI's ds_upsert / ds_remove so the next db action sees the new config immediately.
            WriteOp::CreateDataSource(c) | WriteOp::UpdateDataSource(c) => {
                self.data
                    .upsert_data_source(c.clone())
                    .await
                    .map_err(db_err)?;
                self.data_sources.register(c.clone()).await;
            }
            WriteOp::DeleteDataSource(id) => {
                self.data.remove_data_source(id).await.map_err(db_err)?;
                self.data_sources.remove(id).await;
            }
            WriteOp::DeleteRequest {
                id, collection_id, ..
            } => {
                if let Some(cid) = collection_id {
                    let ws = self.ws();
                    if let Some(mut collection) = self
                        .data
                        .collections_in(&ws)
                        .into_iter()
                        .find(|c| &c.id == cid)
                    {
                        if remove_request_node(&mut collection.items, id) {
                            self.data
                                .upsert_collection(collection)
                                .await
                                .map_err(db_err)?;
                        }
                    }
                }
                self.data.remove_request(id).await.map_err(db_err)?;
            }
            WriteOp::DeleteScenario(id) => self.data.remove_scenario(id).await.map_err(db_err)?,
            WriteOp::DeleteSuite(id) => {
                self.data.remove_scenario_suite(id).await.map_err(db_err)?
            }
            WriteOp::DeleteDataSet(id) => self
                .data
                .remove_scenario_data_set(id)
                .await
                .map_err(db_err)?,
        }
        Ok(())
    }

    // ─── Execution ───────────────────────────────────────────

    fn env_vars(&self, environment_id: Option<&str>) -> HashMap<String, String> {
        let ws = self.ws();
        // Merge order: global vars < environment vars < environment secrets (secrets only participate in interpolation and never enter the prompt)
        let mut vars = self.data.global_variables_in(&ws);
        let env_id = environment_id
            .map(str::to_string)
            .or_else(|| self.data.active_env_in(&ws));
        if let Some(env) = env_id.and_then(|id| {
            self.data
                .environments_in(&ws)
                .into_iter()
                .find(|e| e.id == id)
        }) {
            vars.extend(env.variables.clone());
            vars.extend(env.secrets.clone());
        }
        let mut globals = self.data.global_secrets_in(&ws);
        globals.extend(vars);
        globals
    }

    /// Actually send an HTTP request (through the unified pipeline: interpolation + scripts + assertions).
    async fn run_http_request(
        &self,
        http: &HttpRequest,
        environment_id: Option<&str>,
        cancel: &CancellationToken,
    ) -> AiResult<Value> {
        let mut headers = ai_plan::resolve_request_headers(http);
        // Text bodies (json / xml / raw) use `body_value` (an un-interpolated template) so the engine can, during interpolation,
        // replace the `{{var}}` placeholders, matching the frontend single-send / scenario paths.
        // Structured bodies (urlencoded / form-data) reuse bytes already assembled by the caller - their placeholders
        // are currently not interpolated (a known limitation, pending a unified move to request templates).
        let mode_key = ai_plan::body_mode_key(http.body_mode);
        let (payload, body_value) = if matches!(mode_key, "json" | "xml" | "raw") {
            (
                Vec::new(),
                Some(serde_yaml::Value::String(ai_plan::active_body(http))),
            )
        } else {
            let (payload, extra_ct) = ai_plan::resolve_request_body(http)
                .map_err(|m| Self::tool_err("run_request", m))?;
            if let Some(ct) = extra_ct {
                headers.insert("Content-Type".into(), ct);
            }
            (payload, None)
        };
        let env_vars = self.env_vars(environment_id);
        // Script-library table: AI tool execution has no frontend-supplied payload, so it is taken from the host's snapshot for the current workspace
        // (symmetric with the data-source registry); a missing entry degrades to an error log without breaking the request.
        let library = self.data.action_templates_in(&self.ws());
        let spec = orbit_engine::pipeline::PipelineSpec {
            protocol: detect_protocol(&http.url).to_string(),
            target: ai_plan::resolve_request_url(http),
            operation: http.method.clone(),
            headers,
            body: payload,
            body_value,
            timeout: Some(std::time::Duration::from_secs(30)),
            // Pre-actions: a single ordered list (including the built-in interpolation node); the previous "pre-interpolation actions" are merged before the anchor
            pre_actions: orbit_engine::pipeline::actions_to_pipeline(
                &orbit_config::merge_pre_actions(
                    &http.pre_actions,
                    None,
                    &http.pre_resolve_actions,
                    None,
                ),
                &library,
            ),
            post_actions: orbit_engine::pipeline::actions_to_pipeline(&http.post_actions, &library),
            pre_scripts: http
                .prereq_script
                .clone()
                .filter(|s| !s.trim().is_empty())
                .into_iter()
                .collect(),
            post_scripts: http
                .postreq_script
                .clone()
                .filter(|s| !s.trim().is_empty())
                .into_iter()
                .collect(),
            checks: http.assertions.clone(),
            // Key point: variable interpolation is left to the engine (same source as flow_runner); neither the frontend nor the tool side pre-replaces
            interpolate: true,
            ..Default::default()
        };
        let mut rt = orbit_engine::pipeline::PipelineRuntime::new(
            Box::new(orbit_protocol::http::HttpClient::new()),
            Box::new(orbit_codec::json::JsonCodec),
        );
        rt.with_datasources(Some(self.data_sources.clone()));
        let mut vars: HashMap<String, String> = HashMap::new();
        let outcome = {
            let mut jar = self.cookie_jar.lock().await;
            orbit_engine::pipeline::execute_pipeline(
                &mut rt,
                spec,
                &mut vars,
                &env_vars,
                cancel,
                Some(&mut jar),
            )
            .await
        };
        // The pipeline reports an aborted run as an ordinary error; for the agent loop it is a cancellation.
        if cancel.is_cancelled() {
            return Err(AiError::Cancelled);
        }
        Ok(self.summarize_pipeline(&outcome))
    }

    fn summarize_pipeline(&self, outcome: &orbit_engine::pipeline::PipelineOutcome) -> Value {
        let failed: Vec<Value> = outcome
            .tests
            .iter()
            .filter(|t| !t.passed)
            .map(|t| json!({ "name": t.name, "message": t.message }))
            .collect();
        match &outcome.response {
            Some(resp) => {
                let body = String::from_utf8_lossy(&resp.payload).to_string();
                let mut headers: Vec<(String, String)> = resp.headers.clone().into_iter().collect();
                headers.sort();
                json!({
                    "status": resp.status_code,
                    "durationMs": resp.duration_ms,
                    "sizeBytes": resp.payload.len(),
                    "headers": headers.into_iter().take(20).collect::<Vec<_>>(),
                    "bodyExcerpt": vd::clip_text(&body, BODY_EXCERPT_CHARS),
                    "assertions": outcome.tests.iter().map(|t| json!({
                        "name": t.name,
                        "passed": t.passed,
                        "message": t.message,
                        "hard": t.is_hard,
                    })).collect::<Vec<_>>(),
                    "failedAssertions": failed,
                    "scriptLogs": outcome.post_logs.iter().take(20).map(|l| l.message.clone()).collect::<Vec<_>>(),
                    "varsSet": outcome.vars_set,
                })
            }
            None => json!({
                "error": outcome.error.as_ref().map(|e| e.message()),
                "failedAssertions": failed,
            }),
        }
    }

    /// Execute one scenario plan (one row / one undifferentiated run) and return the raw runner result.
    async fn run_scenario_plan(
        &self,
        scenario: &Scenario,
        requests: &HashMap<String, ApiRequest>,
        extra_vars: &HashMap<String, String>,
        iterations: u32,
        row_label: Option<usize>,
    ) -> AiResult<Value> {
        if self.cancel.is_cancelled() {
            return Err(AiError::Cancelled);
        }
        // Script-library references are expanded into concrete actions here (the engine gets no library table via YAML)
        let library = self.data.action_templates_in(&self.ws());
        let yaml = ai_plan::build_scenario_plan_yaml_with_iterations(
            scenario,
            requests,
            extra_vars,
            iterations,
            &library,
        )
        .map_err(|m| Self::tool_err("run_scenario", m))?;
        let plan = orbit_config::from_str(&yaml)
            .map_err(|e| Self::tool_err("run_scenario", format!("plan parse failed: {e}")))?;
        let (tx, mut rx) = tokio::sync::broadcast::channel::<String>(64);
        // Step progress goes into the AI event buffer, so the frontend drawer shows which step the scenario is on
        let bus = self.bus.clone();
        tokio::spawn(async move {
            while let Ok(msg) = rx.recv().await {
                let message = match row_label {
                    Some(row) => format!("[row {row}] {msg}"),
                    None => msg,
                };
                bus.push(orbit_ai::AiEvent::Progress { message });
            }
        });
        let abort = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher = watch_cancel(&self.cancel, &abort);
        let runner = orbit_server::load::LoadRunner::new();
        let result = runner
            .run_plan_with_events_opts(plan, 1, "10s", Some(abort), tx, false)
            .await;
        watcher.abort();
        if self.cancel.is_cancelled() {
            return Err(AiError::Cancelled);
        }
        result.map_err(|e| Self::tool_err("run_scenario", e))
    }

    /// Run an automation scenario (via LoadRunner, the same executor as the automation module).
    ///
    /// `env_override` replaces the scenario's own environment for this run (`run_scenario.environmentId`, and suite runs
    /// where the suite environment wins). Cancellation (the user pressed "stop") flips the runner's abort flag so the real
    /// execution stops instead of continuing in the background.
    ///
    /// Data-driven scenarios (`useDataSet` + `dataSetId`) are expanded row by row exactly like the Automation module:
    /// every CSV row becomes its own plan with the row's variables merged over the environment (row wins), respecting
    /// `iterations`, `onError` (stop / continue / next-loop) and reporting which rows failed.
    async fn run_scenario_with_env(
        &self,
        scenario_id: &str,
        env_override: Option<&str>,
    ) -> AiResult<Value> {
        if self.cancel.is_cancelled() {
            return Err(AiError::Cancelled);
        }
        let ws = self.ws();
        let scenario = self
            .data
            .scenarios_in(&ws)
            .into_iter()
            .find(|s| s.id == scenario_id)
            .ok_or_else(|| {
                Self::tool_err(
                    "run_scenario",
                    format!("scenario {scenario_id} does not exist; call list_scenarios first"),
                )
            })?;
        let requests: HashMap<String, ApiRequest> = self.data.requests().into_iter().collect();
        let env_id = env_override
            .map(str::to_string)
            .or_else(|| scenario.env_id.clone());
        let base_vars = self.env_vars(env_id.as_deref());
        let iterations = scenario.iterations.unwrap_or(1).max(1);
        let data_driven = scenario.use_data_set.unwrap_or(false) && scenario.data_set_id.is_some();
        if !data_driven {
            return self
                .run_scenario_plan(&scenario, &requests, &base_vars, iterations, None)
                .await;
        }

        // Data-driven: resolve the bound data set; a missing / unparsable one falls back to a single pass with a warning
        // (same "record the warning, do not block the run" rule the Automation module applies).
        let data_set = scenario.data_set_id.as_deref().and_then(|id| {
            self.data
                .scenario_data_sets_in(&ws)
                .into_iter()
                .find(|d| d.id == id)
        });
        let Some(data_set) = data_set else {
            let mut value = self
                .run_scenario_plan(&scenario, &requests, &base_vars, iterations, None)
                .await?;
            insert_warning(
                &mut value,
                "this scenario is marked data-driven but its data set no longer exists; the steps ran once without row variables",
            );
            return Ok(value);
        };
        let (columns, rows) = match ai_plan::parse_csv_rows(&data_set.csv) {
            Ok(parsed) => parsed,
            Err(err) => {
                let mut value = self
                    .run_scenario_plan(&scenario, &requests, &base_vars, iterations, None)
                    .await?;
                insert_warning(
                    &mut value,
                    &format!(
                        "data set `{}` could not be parsed ({err}); the steps ran once without row variables",
                        data_set.name
                    ),
                );
                return Ok(value);
            }
        };
        let total_runs = rows.len().saturating_mul(iterations as usize);
        if total_runs > MAX_AI_DATA_RUNS {
            return Err(Self::tool_err(
                "run_scenario",
                format!(
                    "this data-driven scenario would run {} rows x {} iterations = {total_runs} runs, above the {MAX_AI_DATA_RUNS}-run cap for one AI run; \
                     lower the scenario's iterations or run it in the Automation module",
                    rows.len(),
                    iterations
                ),
            ));
        }
        let on_error = scenario.on_error.as_deref().unwrap_or("stop");
        let mut cases: Vec<Value> = Vec::new();
        let mut failed_rows: Vec<usize> = Vec::new();
        let mut passed_rows = 0usize;
        let mut attempted_rows = 0usize;
        let mut halted = false;
        for (idx, row) in rows.iter().enumerate() {
            let row_no = idx + 1;
            attempted_rows += 1;
            // Row variables override the environment, mirroring `{ ...envVars, ...rowVars }` in the frontend runner
            let mut run_vars = base_vars.clone();
            run_vars.extend(ai_plan::csv_row_vars(&columns, row));
            let mut row_failed = false;
            let mut row_error: Option<String> = None;
            let mut row_duration = 0u64;
            for _ in 0..iterations {
                if self.cancel.is_cancelled() {
                    return Err(AiError::Cancelled);
                }
                let started = std::time::Instant::now();
                let value = self
                    .run_scenario_plan(&scenario, &requests, &run_vars, 1, Some(row_no))
                    .await?;
                row_duration += started.elapsed().as_millis() as u64;
                if let Some(err) = scenario_run_failure(&value) {
                    row_failed = true;
                    if row_error.is_none() {
                        row_error = Some(err);
                    }
                    if on_error == "stop" {
                        halted = true;
                        break;
                    }
                    if on_error == "next-loop" {
                        break;
                    }
                }
            }
            if row_failed {
                failed_rows.push(row_no);
            } else {
                passed_rows += 1;
            }
            cases.push(json!({
                "name": format!("row {row_no}"),
                "status": if row_failed { "failed" } else { "passed" },
                "row": row_no,
                "runs": iterations,
                "durationMs": row_duration,
                "error": row_error,
            }));
            if halted {
                break;
            }
        }
        let mut value = json!({
            "status": "completed",
            "dataDriven": true,
            "dataSet": { "id": data_set.id, "name": data_set.name },
            "rows": rows.len(),
            "iterations": iterations,
            "passed": passed_rows,
            "failed": attempted_rows - passed_rows,
            "total": attempted_rows,
            "failedRows": failed_rows,
            "cases": cases,
        });
        if halted {
            value["warnings"] = json!([format!(
                "stopped at failed row {} because onError=stop; later rows did not run",
                failed_rows.last().copied().unwrap_or(0)
            )]);
        }
        Ok(value)
    }

    /// Run a test suite: its member scenarios in `memberIds` order, aggregated into one pass/fail summary.
    async fn run_suite(&self, suite_id: &str, env_override: Option<&str>) -> AiResult<Value> {
        let ws = self.ws();
        let suite = self
            .data
            .scenario_suites_in(&ws)
            .into_iter()
            .find(|s| s.id == suite_id)
            .ok_or_else(|| {
                Self::tool_err(
                    "run_suite",
                    format!("suite {suite_id} does not exist; call list_scenarios first"),
                )
            })?;
        if suite.member_ids.is_empty() {
            return Err(Self::tool_err(
                "run_suite",
                format!("suite {} has no member scenarios", suite.name),
            ));
        }
        let scenarios = self.data.scenarios_in(&ws);
        // Environment precedence: explicit argument > suite envId > each scenario's own environment (None here).
        let env = env_override
            .map(str::to_string)
            .or_else(|| suite.env_id.clone());
        let mut cases: Vec<Value> = Vec::new();
        let mut passed = 0usize;
        let mut failed = 0usize;
        for member in &suite.member_ids {
            if self.cancel.is_cancelled() {
                return Err(AiError::Cancelled);
            }
            let Some(scenario) = scenarios.iter().find(|s| &s.id == member) else {
                failed += 1;
                cases.push(json!({
                    "scenarioId": member,
                    "name": "(deleted)",
                    "ok": false,
                    "summary": "scenario no longer exists (deleted)",
                }));
                continue;
            };
            let raw = self.run_scenario_with_env(member, env.as_deref()).await?;
            let (summary, payload) = summarize_scenario_result(&raw);
            // Both payload shapes carry `passed` and `total` (aggregate path: `passed = total - failures`), so a scenario
            // passes exactly when every step/request passed.
            let ok = payload.get("error").is_none()
                && payload.get("passed").and_then(|v| v.as_u64())
                    == payload.get("total").and_then(|v| v.as_u64());
            if ok {
                passed += 1;
            } else {
                failed += 1;
            }
            cases.push(json!({
                "scenarioId": member,
                "name": scenario.name,
                "ok": ok,
                "summary": summary,
                "result": payload,
            }));
        }
        Ok(json!({
            "suiteId": suite.id,
            "name": suite.name,
            "total": cases.len(),
            "passed": passed,
            "failed": failed,
            "cases": cases,
        }))
    }

    /// Run a load test (bounded: concurrency <= [`MAX_AI_VUS`], duration <= [`MAX_AI_DURATION_SECS`]).
    ///
    /// `thresholds` are engine expressions (see [`ai_plan::normalize_thresholds`]); the result reports the applied values
    /// and whether the requested ones had to be clamped, so the model can tell the user honestly.
    async fn run_load_test(
        &self,
        request_id: &str,
        model: &ai_plan::LoadModel,
        applied: &Value,
        thresholds: &[String],
        environment_id: Option<&str>,
    ) -> AiResult<Value> {
        if self.cancel.is_cancelled() {
            return Err(AiError::Cancelled);
        }
        let request = self.data.request(request_id).ok_or_else(|| {
            Self::tool_err(
                "run_load_test",
                format!("request {request_id} does not exist"),
            )
        })?;
        let ApiRequest::Http(http) = request else {
            return Err(Self::tool_err(
                "run_load_test",
                "load tests currently support HTTP requests only",
            ));
        };
        // Mirror run_request: plan variables (incl. environment secrets) + the request's pre/post actions
        // (expanded against the script library), so auth/signing pre-scripts and {{var}} placeholders work under load.
        let env_vars = self.env_vars(environment_id);
        let library = self.data.action_templates_in(&self.ws());
        let yaml = ai_plan::build_load_plan_yaml(&http, model, thresholds, &env_vars, &library)
            .map_err(|m| Self::tool_err("run_load_test", m))?;
        let plan = orbit_config::from_str(&yaml)
            .map_err(|e| Self::tool_err("run_load_test", format!("plan parse failed: {e}")))?;
        // The runner applies its `vus` / `duration` arguments to constant-vus and arrival-rate plans, so pass the
        // clamped model values (ramping schedules are fully described by their stages and ignore these).
        let (runner_vus, runner_duration_secs) = match model {
            ai_plan::LoadModel::ConstantVus {
                vus, duration_secs, ..
            } => (*vus, *duration_secs),
            ai_plan::LoadModel::RampingVus { .. } => (1, 1),
            ai_plan::LoadModel::ConstantArrivalRate {
                pre_allocated_vus,
                duration_secs,
                ..
            } => (*pre_allocated_vus, *duration_secs),
        };
        let runner = orbit_server::load::LoadRunner::new();
        let abort = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher = watch_cancel(&self.cancel, &abort);
        let result = runner
            .run_plan(
                plan,
                runner_vus,
                &ai_plan::format_duration_ms(runner_duration_secs * 1000),
                Some(abort),
            )
            .await;
        watcher.abort();
        if self.cancel.is_cancelled() {
            return Err(AiError::Cancelled);
        }
        let mut value = result.map_err(|e| Self::tool_err("run_load_test", e))?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("applied".into(), applied.clone());
        }
        Ok(value)
    }
}

/// Flip `abort` as soon as `cancel` fires, so the load runner's own abort flag stops the real traffic.
fn watch_cancel(
    cancel: &CancellationToken,
    abort: &Arc<std::sync::atomic::AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    let cancel = cancel.clone();
    let abort = abort.clone();
    tokio::spawn(async move {
        cancel.cancelled().await;
        abort.store(true, std::sync::atomic::Ordering::SeqCst);
    })
}

/// Append a warning to a runner result payload (the summarizers surface it to both the model and the UI).
fn insert_warning(value: &mut Value, message: &str) {
    if let Some(obj) = value.as_object_mut() {
        let mut list = obj
            .get("warnings")
            .and_then(|w| w.as_array())
            .cloned()
            .unwrap_or_default();
        list.push(json!(message));
        obj.insert("warnings".into(), json!(list));
    }
}

/// Why one scenario plan execution failed (`None` = every step passed).
///
/// Reads the raw runner result: `status: "error"` wins, otherwise the aggregate `summary` counts decide
/// (`total_failures > 0`) — the same criterion the run report uses.
pub fn scenario_run_failure(value: &Value) -> Option<String> {
    if value.get("status").and_then(|s| s.as_str()) == Some("error") {
        return Some(
            value
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("run failed")
                .to_string(),
        );
    }
    let summary = value.get("summary");
    let total = summary
        .and_then(|s| s.get("total_requests"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let failures = summary
        .and_then(|s| s.get("total_failures"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if failures > 0 {
        return Some(format!("{failures} of {total} steps failed"));
    }
    if value.get("all_thresholds_passed").and_then(|v| v.as_bool()) == Some(false) {
        return Some("threshold checks failed".into());
    }
    None
}

/// Build the model-facing summary + structured payload of one run report, including a comparison with the previous
/// run of the same target (same `targetId`, or same `targetName` when ids are absent).
///
/// `report_id` wins over `target_name`; with neither, the newest report is used. Failed steps are capped at 25 in the
/// payload and 5 in the text — enough to diagnose, not enough to flood the context.
pub fn compile_report_detail(
    reports: &[Value],
    report_id: Option<&str>,
    target_name: Option<&str>,
) -> Result<(String, Value), String> {
    let str_of = |v: &Value, k: &str| -> String {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let num_of = |v: &Value, k: &str| -> i64 { v.get(k).and_then(|x| x.as_i64()).unwrap_or(0) };
    if reports.is_empty() {
        return Err(
            "no run reports yet: run a scenario or suite first (run_scenario / run_suite)".into(),
        );
    }
    let mut sorted: Vec<&Value> = reports.iter().collect();
    sorted.sort_by_key(|r| std::cmp::Reverse(num_of(r, "startedAt")));
    let chosen: &Value = if let Some(id) = report_id {
        sorted
            .iter()
            .find(|r| str_of(r, "id") == id)
            .copied()
            .ok_or_else(|| {
                format!("report {id} does not exist: use list_reports to get a real report id")
            })?
    } else if let Some(target) = target_name {
        let needle = target.trim().to_lowercase();
        sorted
            .iter()
            .find(|r| str_of(r, "targetName").to_lowercase() == needle)
            .or_else(|| {
                sorted
                    .iter()
                    .find(|r| str_of(r, "targetName").to_lowercase().contains(&needle))
            })
            .copied()
            .ok_or_else(|| {
                format!(
                    "no report found for target `{target}`: call list_reports to see the available targets"
                )
            })?
    } else {
        sorted[0]
    };
    let chosen_id = str_of(chosen, "id");
    let same_target = |r: &Value| -> bool {
        let same_id = !str_of(r, "targetId").is_empty()
            && str_of(r, "targetId") == str_of(chosen, "targetId");
        let same_name = !str_of(r, "targetName").is_empty()
            && str_of(r, "targetName") == str_of(chosen, "targetName");
        same_id || same_name
    };
    let previous: Option<&Value> = sorted
        .iter()
        .filter(|r| str_of(r, "id") != chosen_id)
        .copied()
        .find(|r| same_target(r));

    let cases: Vec<&Value> = chosen
        .get("cases")
        .and_then(|c| c.as_array())
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let failed_cases: Vec<Value> = cases
        .iter()
        .filter(|c| num_of(c, "fail") > 0 || !str_of(c, "error").is_empty())
        .map(|c| {
            let mut row = json!({
                "scenarioName": c.get("scenarioName"),
                "pass": c.get("pass"),
                "fail": c.get("fail"),
                "skip": c.get("skip"),
                "durationMs": c.get("durationMs"),
                "failedRows": c.get("failedRows"),
            });
            let error = str_of(c, "error");
            if !error.is_empty() {
                row["error"] = json!(error);
            }
            row
        })
        .collect();
    let case_names: HashMap<String, String> = cases
        .iter()
        .map(|c| (str_of(c, "scenarioId"), str_of(c, "scenarioName")))
        .collect();
    let failed_steps_all: Vec<Value> = chosen
        .get("steps")
        .and_then(|s| s.as_array())
        .map(|a| {
            a.iter()
                .filter(|s| str_of(s, "status") == "fail")
                .map(|s| {
                    let mut row = json!({
                        "scenarioName": case_names.get(&str_of(s, "caseId")).cloned().unwrap_or_default(),
                        "stepName": str_of(s, "name"),
                        "message": str_of(s, "message"),
                        "durationMs": num_of(s, "durationMs"),
                    });
                    if let Some(it) = s.get("iteration") {
                        row["iteration"] = it.clone();
                    }
                    if let Some(ri) = s.get("rowIndex") {
                        row["rowIndex"] = ri.clone();
                    }
                    row
                })
                .collect()
        })
        .unwrap_or_default();
    let failed_step_count = failed_steps_all.len();
    let failed_steps: Vec<Value> = failed_steps_all.into_iter().take(25).collect();

    let report = json!({
        "id": chosen_id,
        "targetName": chosen.get("targetName"),
        "targetType": chosen.get("targetType"),
        "runMode": chosen.get("runMode"),
        "status": chosen.get("status"),
        "startedAt": chosen.get("startedAt"),
        "durationMs": chosen.get("durationMs"),
        "envName": chosen.get("envName"),
        "totalPass": chosen.get("totalPass"),
        "totalFail": chosen.get("totalFail"),
        "totalSkip": chosen.get("totalSkip"),
        "failedCases": failed_cases,
        "failedSteps": failed_steps,
        "failedStepCount": failed_step_count,
    });
    let mut payload = json!({ "report": report });
    let cur_status = str_of(chosen, "status");
    let mut text = format!(
        "Report {} — {} ({}): status {cur_status}, {} passed / {} failed / {} skipped in {}ms",
        chosen_id,
        str_of(chosen, "targetName"),
        str_of(chosen, "targetType"),
        num_of(chosen, "totalPass"),
        num_of(chosen, "totalFail"),
        num_of(chosen, "totalSkip"),
        num_of(chosen, "durationMs"),
    );
    let env = str_of(chosen, "envName");
    if !env.is_empty() {
        text.push_str(&format!(" (env {env})"));
    }
    if let Some(prev) = previous {
        let fail_delta = num_of(chosen, "totalFail") - num_of(prev, "totalFail");
        let pass_delta = num_of(chosen, "totalPass") - num_of(prev, "totalPass");
        let dur_delta = num_of(chosen, "durationMs") - num_of(prev, "durationMs");
        let prev_status = str_of(prev, "status");
        payload["previous"] = json!({
            "id": prev.get("id"),
            "startedAt": prev.get("startedAt"),
            "status": prev.get("status"),
            "totalPass": prev.get("totalPass"),
            "totalFail": prev.get("totalFail"),
            "totalSkip": prev.get("totalSkip"),
            "durationMs": prev.get("durationMs"),
        });
        payload["comparison"] = json!({
            "failDelta": fail_delta,
            "passDelta": pass_delta,
            "durationDeltaMs": dur_delta,
            "status": format!("{prev_status} -> {cur_status}"),
        });
        text.push_str(&format!(
            ". Compared with the previous run {}: status {prev_status} -> {cur_status}, failed {} -> {} ({fail_delta:+}), passed {} -> {} ({pass_delta:+}), duration {dur_delta:+}ms",
            str_of(prev, "id"),
            num_of(prev, "totalFail"),
            num_of(chosen, "totalFail"),
            num_of(prev, "totalPass"),
            num_of(chosen, "totalPass"),
        ));
    } else {
        text.push_str(". No earlier run of the same target to compare with.");
    }
    if failed_cases.is_empty() {
        if cur_status != "error" {
            text.push_str(". No failed scenarios.");
        }
    } else {
        let parts: Vec<String> = failed_cases
            .iter()
            .map(|c| {
                let mut s = format!(
                    "{} ({} failed",
                    str_of(c, "scenarioName"),
                    num_of(c, "fail")
                );
                if let Some(rows) = c
                    .get("failedRows")
                    .and_then(|r| r.as_array())
                    .filter(|a| !a.is_empty())
                {
                    let joined: Vec<String> = rows.iter().map(|v| v.to_string()).collect();
                    s.push_str(&format!(", rows {}", joined.join(",")));
                }
                s.push(')');
                let err = str_of(c, "error");
                if !err.is_empty() {
                    s.push_str(&format!(": {err}"));
                }
                s
            })
            .collect();
        text.push_str(&format!(". Failed scenarios: {}", parts.join("; ")));
    }
    if failed_step_count > 0 {
        let shown: Vec<String> = failed_steps
            .iter()
            .take(5)
            .map(|s| {
                let scenario = str_of(s, "scenarioName");
                let prefix = if scenario.is_empty() {
                    String::new()
                } else {
                    format!("{scenario} › ")
                };
                format!(
                    "{prefix}{}: {}",
                    str_of(s, "stepName"),
                    str_of(s, "message")
                )
            })
            .collect();
        text.push_str(&format!(
            ". Failed steps ({failed_step_count} total, first {}): {}",
            shown.len(),
            shown.join("; ")
        ));
    }
    Ok((text, payload))
}

/// Undo one applied write. `workspace_id` is the workspace it landed in (the guards read workspace-scoped lists).
///
/// Missing targets are treated as already undone (Ok), so a stale card cannot fail noisily; non-empty containers refuse
/// with an explanation instead of orphaning whatever was created inside them (the caller reverts newest-first).
pub async fn revert_applied(
    data: &DataService<FileStorage>,
    data_sources: &orbit_datasource::DataSourceRegistry,
    workspace_id: &str,
    undo: &UndoOp,
) -> Result<(), String> {
    let err = |e: orbit_data::DataError| e.to_string();
    match undo {
        UndoOp::RemoveCollection { id } => {
            let Some(collection) = data
                .collections_in(workspace_id)
                .into_iter()
                .find(|c| c.id == *id)
            else {
                return Ok(());
            };
            if !collection.items.is_empty() {
                return Err(format!(
                    "collection `{}` still contains items; revert the changes made inside it first",
                    collection.name
                ));
            }
            data.remove_collection(id).await.map_err(err)?;
        }
        UndoOp::RemoveRequest { id, collection_id } => {
            if let Some(cid) = collection_id {
                if let Some(mut collection) = data
                    .collections_in(workspace_id)
                    .into_iter()
                    .find(|c| c.id == *cid)
                {
                    if remove_request_node(&mut collection.items, id) {
                        data.upsert_collection(collection).await.map_err(err)?;
                    }
                }
            }
            data.remove_request(id).await.map_err(err)?;
        }
        UndoOp::RestoreRequest(request) => {
            data.upsert_request((**request).clone())
                .await
                .map_err(err)?;
        }
        UndoOp::RemoveActionTemplate { id } => {
            let usages = data
                .requests()
                .into_iter()
                .filter(|(_, req)| {
                    req.pre_resolve_actions()
                        .iter()
                        .chain(req.pre_actions())
                        .chain(req.post_actions())
                        .any(|a| matches!(a, RequestAction::Ref { library_id, .. } if library_id == id))
                })
                .count();
            if usages > 0 {
                return Err(format!(
                    "the script-library entry is still referenced by {usages} request(s); revert those changes first"
                ));
            }
            data.remove_action_template(id).await.map_err(err)?;
        }
        UndoOp::RestoreActionTemplate { template } => {
            data.upsert_action_template(ActionTemplateEntry::new(
                workspace_id.to_string(),
                (**template).clone(),
            ))
            .await
            .map_err(err)?;
        }
        UndoOp::RemoveScenarioFolder { id } => {
            let has_children = data
                .scenario_folders_in(workspace_id)
                .iter()
                .any(|f| f.parent_id.as_deref() == Some(id.as_str()))
                || data
                    .scenarios_in(workspace_id)
                    .iter()
                    .any(|s| s.folder_id.as_deref() == Some(id.as_str()));
            if has_children {
                return Err(
                    "the scenario folder is not empty; revert the changes made inside it first"
                        .into(),
                );
            }
            data.remove_scenario_folder(id).await.map_err(err)?;
        }
        UndoOp::RemoveScenario { id } => data.remove_scenario(id).await.map_err(err)?,
        UndoOp::RestoreScenario(scenario) => {
            data.upsert_scenario((**scenario).clone())
                .await
                .map_err(err)?;
        }
        UndoOp::RemoveSuite { id } => data.remove_scenario_suite(id).await.map_err(err)?,
        UndoOp::RestoreSuite(suite) => {
            data.upsert_scenario_suite((**suite).clone())
                .await
                .map_err(err)?;
        }
        UndoOp::RemoveDataSet { id } => data.remove_scenario_data_set(id).await.map_err(err)?,
        UndoOp::RestoreDataSet(data_set) => {
            data.upsert_scenario_data_set((**data_set).clone())
                .await
                .map_err(err)?;
        }
        UndoOp::RemoveEnvironment { id } => data.remove_environment(id).await.map_err(err)?,
        UndoOp::RestoreEnvironment(env) => {
            data.upsert_environment((**env).clone())
                .await
                .map_err(err)?;
        }
        UndoOp::RemoveDataSource { id } => {
            // `remove_data_source` strips db actions referencing this id from every request, so refuse while in use.
            let usages = data
                .requests()
                .into_iter()
                .filter(|(_, req)| {
                    req.pre_resolve_actions()
                        .iter()
                        .chain(req.pre_actions())
                        .chain(req.post_actions())
                        .any(|a| matches!(a, RequestAction::Db { datasource, .. } if datasource == id))
                })
                .count();
            if usages > 0 {
                return Err(format!(
                    "the data source is still referenced by {usages} request(s); revert those changes first"
                ));
            }
            data.remove_data_source(id).await.map_err(err)?;
            data_sources.remove(id).await;
        }
        UndoOp::RestoreDataSource(cfg) => {
            data.upsert_data_source((**cfg).clone())
                .await
                .map_err(err)?;
            data_sources.register((**cfg).clone()).await;
        }
        UndoOp::RestoreDeletedRequest {
            request,
            collection_id,
            parent_id,
        } => {
            data.upsert_request((**request).clone())
                .await
                .map_err(err)?;
            if let Some(cid) = collection_id {
                let Some(mut collection) = data
                    .collections_in(workspace_id)
                    .into_iter()
                    .find(|c| c.id == *cid)
                else {
                    return Err(format!(
                        "collection {cid} no longer exists; the request entity was restored but its tree node could not be re-attached"
                    ));
                };
                // Prefer the original parent folder; fall back to the collection root if that folder is gone
                let placed = match parent_id {
                    Some(pid) => {
                        insert_request_node(&mut collection.items, request.id(), Some(pid))
                            || insert_request_node(&mut collection.items, request.id(), None)
                    }
                    None => insert_request_node(&mut collection.items, request.id(), None),
                };
                if !placed {
                    tracing::warn!(
                        target: "orbit_ai",
                        "reverted request {} but could not re-attach its tree node in collection {}",
                        request.id(),
                        collection.id
                    );
                }
                data.upsert_collection(collection).await.map_err(err)?;
            }
        }
    }
    Ok(())
}

/// Mask environment secret values for anything that leaves the host (proposal cards, tool payloads sent to the model).
///
/// Names stay visible so the model can reason about which secrets exist; values are replaced by a fixed mask. With a
/// `previous` snapshot, a secret whose value changed is marked "(updated)" — otherwise the masked before/after would look
/// identical and the change card would silently hide that a credential moved.
fn redact_environment(env: &Environment, previous: Option<&Environment>) -> Value {
    let mut value = serde_json::to_value(env).unwrap_or(Value::Null);
    if let Some(secrets) = value.get_mut("secrets").and_then(|s| s.as_object_mut()) {
        let keys: Vec<String> = secrets.keys().cloned().collect();
        for key in keys {
            let mask = match previous {
                Some(prev) if prev.secrets.get(&key) != env.secrets.get(&key) => "(hidden) updated",
                _ => "(hidden)",
            };
            secrets.insert(key, json!(mask));
        }
    }
    value
}

/// Data-source snapshot for the change card / tool result: never expose a password or an inline URL credential.
///
/// The real config is still persisted (and handed to the undo record separately); only the model-facing and UI-facing
/// copies are redacted, following the same rule as environment secrets.
fn redact_data_source(cfg: &DataSourceConfig, previous: Option<&DataSourceConfig>) -> Value {
    let mut value = serde_json::to_value(cfg).unwrap_or(Value::Null);
    if cfg.password.is_some() {
        let mask = match previous {
            Some(prev) if prev.password != cfg.password => "(hidden) updated",
            _ => "(hidden)",
        };
        value["password"] = json!(mask);
    }
    value["url"] = json!(mask_url_password(&cfg.url));
    value
}

/// Replace the password in a connection URL's userinfo (`scheme://user:pass@host`) with a mask.
fn mask_url_password(url: &str) -> String {
    let Some(sep) = url.find("://") else {
        return url.to_string();
    };
    let start = sep + 3;
    let authority_end = url[start..]
        .find(['/', '?', '#'])
        .map(|i| start + i)
        .unwrap_or(url.len());
    let authority = &url[start..authority_end];
    let Some(at) = authority.find('@') else {
        return url.to_string();
    };
    let userinfo = &authority[..at];
    let Some(colon) = userinfo.find(':') else {
        return url.to_string();
    };
    format!(
        "{}{}:***@{}{}",
        &url[..start],
        &userinfo[..colon],
        &authority[at + 1..],
        &url[authority_end..]
    )
}

/// Locate a request node in a collection tree: `Some(None)` = at the collection root, `Some(Some(folder_id))` = inside
/// that folder, `None` = not in this tree.
fn locate_request_node(items: &[CollectionItem], request_id: &str) -> Option<Option<String>> {
    for item in items {
        match item {
            CollectionItem::Request {
                request_id: rid, ..
            } if rid == request_id => return Some(None),
            CollectionItem::Folder { id, items, .. } => {
                if let Some(found) = locate_request_node(items, request_id) {
                    return Some(Some(found.unwrap_or_else(|| id.clone())));
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether any step (including nested loop / condition / group children) references the request.
fn steps_reference_request(steps: &[ScenarioStep], request_id: &str) -> bool {
    steps.iter().any(|step| match step {
        ScenarioStep::Request(r) => r.request_id.as_deref() == Some(request_id),
        ScenarioStep::Loop(s) => steps_reference_request(&s.children, request_id),
        ScenarioStep::Condition(s) => {
            steps_reference_request(&s.children, request_id)
                || steps_reference_request(&s.else_children, request_id)
        }
        ScenarioStep::Group(s) => steps_reference_request(&s.children, request_id),
        ScenarioStep::Wait(_) | ScenarioStep::Setvar(_) => false,
    })
}

/// Remove a request node (recursively) from a collection tree; returns true when it was found.
fn remove_request_node(items: &mut Vec<CollectionItem>, request_id: &str) -> bool {
    let before = items.len();
    items.retain(|item| match item {
        CollectionItem::Request {
            request_id: rid, ..
        } => rid != request_id,
        _ => true,
    });
    let mut removed = items.len() != before;
    for item in items.iter_mut() {
        if let CollectionItem::Folder { items, .. } = item {
            if remove_request_node(items, request_id) {
                removed = true;
            }
        }
    }
    removed
}

fn db_err(e: orbit_data::DataError) -> AiError {
    AiError::Tool {
        name: "data".into(),
        message: e.to_string(),
    }
}

/// Check whether the node id exists in the collection tree.
fn collection_has_node(items: &[CollectionItem], id: &str) -> bool {
    items.iter().any(|item| match item {
        CollectionItem::Folder { id: fid, items, .. } => {
            fid == id || collection_has_node(items, id)
        }
        other => other.id() == id,
    })
}

/// Insert a request node into the collection tree (`parent_id = None` -> root level). Returns whether the insert succeeded.
fn insert_request_node(
    items: &mut Vec<CollectionItem>,
    request_id: &str,
    parent_id: Option<&str>,
) -> bool {
    let node = CollectionItem::Request {
        id: format!("node-{}", uuid::Uuid::new_v4()),
        request_id: request_id.to_string(),
    };
    match parent_id {
        None => {
            items.push(node);
            true
        }
        Some(pid) => {
            for item in items.iter_mut() {
                if let CollectionItem::Folder { id, items, .. } = item {
                    if id == pid {
                        items.push(node);
                        return true;
                    }
                    if insert_request_node(items, request_id, Some(pid)) {
                        return true;
                    }
                }
            }
            false
        }
    }
}

/// Infer the protocol from the URL (consistent with `proxy.rs`).
pub fn detect_protocol(url: &str) -> &'static str {
    if url.starts_with("ws://") || url.starts_with("wss://") {
        "websocket"
    } else if url.starts_with("tcp://") {
        "tcp"
    } else if url.starts_with("udp://") {
        "udp"
    } else if url.starts_with("sse://") {
        "sse"
    } else {
        "http"
    }
}

/// Summarize a load-test result into a model-readable sentence + structured payload.
pub fn summarize_load_result(value: &Value) -> (String, Value) {
    let summary = value.get("summary").cloned().unwrap_or(Value::Null);
    let get = |k: &str| summary.get(k).cloned().unwrap_or(Value::Null);
    if value.get("status").and_then(|s| s.as_str()) == Some("error") {
        let msg = value
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("load test failed");
        return (format!("Load test failed: {msg}"), value.clone());
    }
    let mut text = format!(
        "Load test complete: {} requests, RPS {}, P95 {}ms, P99 {}ms, error rate {}%",
        get("total_requests"),
        get("rps"),
        get("p95_ms"),
        get("p99_ms"),
        get("error_rate"),
    );
    // Threshold gates: report clearly whether they passed, naming any failed condition with its actual value.
    if let Some(thresholds) = value.get("thresholds").and_then(|t| t.as_array()) {
        if !thresholds.is_empty() {
            let failed: Vec<String> = thresholds
                .iter()
                .filter(|t| t.get("passed").and_then(|p| p.as_bool()) == Some(false))
                .map(|t| {
                    format!(
                        "{} (actual {})",
                        t.get("label").and_then(|v| v.as_str()).unwrap_or("?"),
                        t.get("actual")
                            .and_then(|v| v.as_f64())
                            .map(|n| format!("{n:.2}"))
                            .unwrap_or_else(|| "?".into())
                    )
                })
                .collect();
            if failed.is_empty() {
                text.push_str(&format!("; all {} thresholds passed", thresholds.len()));
            } else {
                text.push_str(&format!("; thresholds FAILED: {}", failed.join("; ")));
            }
        }
    }
    // Report clamping honestly: the user asked for X, the product cap applied Y.
    if let Some(applied) = value.get("applied") {
        if applied.get("clamped").and_then(|v| v.as_bool()) == Some(true) {
            let num = |k: &str| {
                applied
                    .get(k)
                    .and_then(|v| v.as_u64())
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "?".into())
            };
            let mut parts = vec![
                format!("vus {}->{}", num("requestedVus"), num("vus")),
                format!(
                    "durationSec {}->{}",
                    num("requestedDurationSec"),
                    num("durationSec")
                ),
                format!(
                    "rampUpSec {}->{}",
                    num("requestedRampUpSec"),
                    num("rampUpSec")
                ),
            ];
            // Open-model plans also clamp the arrival rate; only mention it when it actually moved
            if let (Some(req_rate), Some(rate)) = (
                applied.get("requestedRate").and_then(|v| v.as_u64()),
                applied.get("rate").and_then(|v| v.as_u64()),
            ) {
                if req_rate != rate {
                    parts.push(format!("rate {req_rate}->{rate} req/s"));
                }
            }
            text.push_str(&format!(
                " (requested values were clamped to the product caps: {})",
                parts.join(", ")
            ));
        }
    }
    (text, value.clone())
}

/// Summarize a scenario run result into a model-readable sentence + structured payload.
///
/// Two shapes exist: a plain/first-pass execution (aggregate counts or per-step cases) and a **data-driven** run
/// (`dataDriven: true`) whose rows were executed one by one — the latter reports passed/failed rows and which row
/// numbers failed, and keeps `passed`/`total` so callers (e.g. `run_suite`) can decide pass/fail uniformly.
pub fn summarize_scenario_result(value: &Value) -> (String, Value) {
    if value.get("status").and_then(|s| s.as_str()) == Some("error") {
        let msg = value
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("run failed");
        return (format!("Scenario run failed: {msg}"), value.clone());
    }
    let cases = value
        .get("cases")
        .and_then(|c| c.as_array())
        .cloned()
        .unwrap_or_default();
    let (text, payload) = if value.get("dataDriven").and_then(|v| v.as_bool()) == Some(true) {
        let total = value.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
        let passed_rows = value.get("passed").and_then(|v| v.as_u64()).unwrap_or(0);
        let failed_rows: Vec<String> = value
            .get("failedRows")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|r| r.as_u64().map(|n| n.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let data_set_name = value
            .get("dataSet")
            .and_then(|d| d.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or("data set");
        let text = if failed_rows.is_empty() {
            format!("Scenario run complete: all {total} data rows from `{data_set_name}` passed")
        } else {
            let shown: Vec<String> = failed_rows.iter().take(10).cloned().collect();
            let more = if failed_rows.len() > shown.len() {
                format!(", +{} more", failed_rows.len() - shown.len())
            } else {
                String::new()
            };
            format!(
                "Scenario run complete: {} of {total} data rows failed (rows {}{more}, data set `{data_set_name}`)",
                failed_rows.len(),
                shown.join(", ")
            )
        };
        let row_detail: Vec<Value> = cases
            .iter()
            .take(50)
            .map(|c| {
                json!({
                    "row": c.get("row"),
                    "status": c.get("status"),
                    "runs": c.get("runs"),
                    "durationMs": c.get("durationMs"),
                    "error": c.get("error"),
                })
            })
            .collect();
        (
            text,
            json!({
                "passed": passed_rows,
                "failed": failed_rows.len(),
                "total": total,
                "rows": total,
                "iterations": value.get("iterations"),
                "dataSet": value.get("dataSet"),
                "failedRows": value.get("failedRows"),
                "cases": row_detail,
            }),
        )
    } else {
        summarize_scenario_plan_result(value, &cases)
    };
    // Warnings produced by the host (e.g. a data set that could not be parsed) travel to both the model and the UI
    // payload, so the model can relay them instead of claiming every row ran.
    let warnings: Vec<String> = value
        .get("warnings")
        .and_then(|w| w.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if warnings.is_empty() {
        return (text, payload);
    }
    let mut payload = payload;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("warnings".into(), json!(warnings));
    }
    (format!("{text} · note: {}", warnings.join("; ")), payload)
}

/// Summarize one non-data-driven scenario execution (aggregate `summary` counts, or per-step `cases`).
fn summarize_scenario_plan_result(value: &Value, cases: &[Value]) -> (String, Value) {
    let passed = cases
        .iter()
        .filter(|c| c.get("status").and_then(|s| s.as_str()) == Some("passed"))
        .count();
    let detail: Vec<Value> = cases
        .iter()
        .take(50)
        .map(|c| {
            json!({
                "name": c.get("name"),
                "status": c.get("status"),
                "durationMs": c.get("durationMs"),
                "error": c.get("error"),
            })
        })
        .collect();
    if cases.is_empty() {
        // The engine returns aggregate counts (total_requests / total_failures), with no per-step detail
        let summary = value.get("summary").cloned().unwrap_or(Value::Null);
        let total = summary
            .get("total_requests")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let failures = summary
            .get("total_failures")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let thresholds = value.get("thresholds").cloned().unwrap_or(Value::Null);
        let all_passed = value
            .get("all_thresholds_passed")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        (
            if failures == 0 {
                format!("Scenario run complete: all {total} steps passed")
            } else {
                format!("Scenario run complete: {failures} of {total} steps failed")
            },
            json!({
                "passed": total.saturating_sub(failures),
                "failed": failures,
                "total": total,
                "summary": summary,
                "thresholds": thresholds,
                "allThresholdsPassed": all_passed,
            }),
        )
    } else {
        (
            format!(
                "Scenario run complete: {}/{} steps passed",
                passed,
                cases.len()
            ),
            json!({ "passed": passed, "total": cases.len(), "cases": detail }),
        )
    }
}

/// Positions of the action entries a request patch **adds or rewrites** in the given canonical fields.
///
/// Entries that already existed (same value anywhere in the stored list) are skipped: they are not the model's
/// output, and validating them would re-block the write on a legacy bad reference (see `ActionRefScope`).
/// `None` when either side cannot be canonicalized — the caller then falls back to checking the whole field.
fn changed_action_positions(
    before: &Value,
    after: &Value,
    fields: &[&'static str],
) -> Option<Vec<(&'static str, usize)>> {
    let mut before = before.clone();
    let mut after = after.clone();
    vd::canonicalize_actions(before.as_object_mut()?).ok()?;
    vd::canonicalize_actions(after.as_object_mut()?).ok()?;
    let mut out = Vec::new();
    for field in fields {
        let Some(items) = after.get(*field).and_then(|v| v.as_array()) else {
            continue;
        };
        let stored = before.get(*field).and_then(|v| v.as_array());
        for (i, item) in items.iter().enumerate() {
            let existed = stored.is_some_and(|rows| rows.iter().any(|row| row == item));
            if !existed {
                out.push((*field, i));
            }
        }
    }
    Some(out)
}

/// Compact acknowledgement for a successful write, fed back to the model in place of the full `after` snapshot.
///
/// The complete state still travels in the proposal (the UI needs it for the before/after diff). The model only needs
/// confirmation plus the handles its next call addresses: the id, the name, and - for requests - the resulting action
/// skeleton with indices, so a following `edit_action` can pick its index without re-reading the request. Returning
/// the whole snapshot instead meant every edit pushed a full request/scenario JSON (several KB) into the history, which
/// is then re-sent on every following round of the turn.
fn write_ack(prepared: &Prepared) -> Value {
    let mut ack = json!({ "applied": true });
    let Some(obj) = prepared.after.as_object() else {
        return ack;
    };
    if let Some(v) = obj.get("id").filter(|v| !v.is_null()) {
        ack["id"] = v.clone();
    }
    if let Some(v) = obj.get("name").filter(|v| !v.is_null()) {
        ack["name"] = v.clone();
    }
    for key in ["preActions", "postActions"] {
        if let Some(items) = obj.get(key).and_then(|v| v.as_array()) {
            if !items.is_empty() {
                let lines: Vec<String> = items
                    .iter()
                    .enumerate()
                    .map(|(i, a)| format!("#{i} {}", vd::action_summary(a)))
                    .collect();
                ack[key] = json!(lines);
            }
        }
    }
    ack
}

/// Default rows returned by list-style read tools (and the hard cap on the `limit` argument).
///
/// Everything returned here travels into the model's context on every following round, so a big workspace must not
/// dump every row: lists are capped (default 20, templates 10) and the payload carries `total` / `truncated` / `hint`
/// so the model knows it did not see everything and how to narrow the query.
const LIST_DEFAULT: usize = 20;
const LIST_TEMPLATES_DEFAULT: usize = 10;
const LIST_MAX: usize = 200;

fn clamp_list_limit(raw: Option<u64>, default: usize) -> usize {
    raw.map(|v| v as usize)
        .unwrap_or(default)
        .clamp(1, LIST_MAX)
}

fn cap_ts(rows: Vec<Value>, limit: usize) -> Vec<Value> {
    rows.into_iter().take(limit).collect()
}

/// Wrap a list into a capped payload: `total` / `returned` / `truncated` + the rows under `key` (+ `hint` when cut).
fn cap_rows(rows: Vec<Value>, limit: usize, key: &str, hint: &str) -> Value {
    let total = rows.len();
    let returned = total.min(limit);
    let truncated = total > limit;
    let mut out = json!({
        "total": total,
        "returned": returned,
        "truncated": truncated,
        key: rows.into_iter().take(limit).collect::<Vec<_>>(),
    });
    if truncated {
        out["hint"] = json!(hint);
    }
    out
}

/// Headline for a capped list: "N items in total", or "N items in total (showing first M ...)" when cut.
fn count_summary(noun: &str, total: u64, shown: u64) -> String {
    if shown < total {
        format!("{total} {noun} in total (showing first {shown}; pass a larger limit or a filter to see more)")
    } else {
        format!("{total} {noun} in total")
    }
}

/// Summarize a suite run into a model-readable sentence + structured payload.
pub fn summarize_suite_result(value: &Value) -> (String, Value) {
    let total = value.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
    let passed = value.get("passed").and_then(|v| v.as_u64()).unwrap_or(0);
    let failed = value.get("failed").and_then(|v| v.as_u64()).unwrap_or(0);
    let text = if failed == 0 {
        format!("Suite run complete: all {total} scenarios passed")
    } else {
        format!("Suite run complete: {passed}/{total} scenarios passed, {failed} not passed")
    };
    let payload = json!({
        "suiteId": value.get("suiteId"),
        "name": value.get("name"),
        "total": total,
        "passed": passed,
        "failed": failed,
        "cases": value.get("cases"),
    });
    (text, payload)
}

#[async_trait]
impl ToolHost for TauriToolHost {
    async fn call(&self, name: &str, args: &Value) -> AiResult<ToolOutcome> {
        match name {
            // ── Read-only ──
            "list_collections" => Ok(ToolOutcome::read(
                format!(
                    "{} collections in total",
                    self.data.collections_in(&self.ws()).len()
                ),
                self.collections_tree(),
            )),
            "list_requests" => {
                let limit = clamp_list_limit(vd::opt_u64(args, "limit"), LIST_DEFAULT);
                let data = self.list_requests(vd::opt_str(args, "collectionId").as_deref(), limit);
                let total = data.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
                let shown = data.get("returned").and_then(|v| v.as_u64()).unwrap_or(0);
                Ok(ToolOutcome::read(
                    count_summary("requests", total, shown),
                    data,
                ))
            }
            "get_request" => {
                let id = vd::require_str(args, "requestId")?;
                let req = self
                    .data
                    .request(&id)
                    .ok_or_else(|| Self::tool_err(name, format!("request {id} does not exist")))?;
                // Return an **execution-order** view: the action list is already normalized (the built-in interpolation node is in place, legacy single-script fields merged in),
                // so the indices the model computes from it line up exactly with edit_action.
                let mut value = serde_json::to_value(&req)?;
                if let Some(obj) = value.as_object_mut() {
                    vd::canonicalize_actions(obj)
                        .map_err(|e| Self::tool_err(name, e.user_message()))?;
                }
                let runnable = matches!(req, ApiRequest::Http(_));
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("runnable".into(), json!(runnable));
                    if !runnable {
                        obj.insert(
                            "runnableNote".into(),
                            json!("read-only: the assistant only supports HTTP requests; debug this protocol in the interface module"),
                        );
                    }
                }
                let summary = if runnable {
                    format!("request {} ({})", req.name(), req.protocol())
                } else {
                    format!(
                        "request {} ({}; read-only for the assistant - only HTTP can be run)",
                        req.name(),
                        req.protocol()
                    )
                };
                Ok(ToolOutcome::read(summary, value))
            }
            "list_environments" => {
                let data = self.environments_json();
                Ok(ToolOutcome::read(
                    "Environment and variable-name list",
                    data,
                ))
            }
            "list_models" => Ok(ToolOutcome::read("Data model list", self.models_json())),
            "list_scenarios" => {
                let limit = clamp_list_limit(vd::opt_u64(args, "limit"), LIST_DEFAULT);
                let data = self.scenarios_json(limit);
                let total = &data["total"];
                let summary = format!(
                    "Automation list: {} scenarios, {} suites, {} folders, {} data sets{}",
                    total["scenarios"],
                    total["suites"],
                    total["folders"],
                    total["dataSets"],
                    if data["truncated"] == json!(true) {
                        format!(" (each capped at {limit})")
                    } else {
                        String::new()
                    }
                );
                Ok(ToolOutcome::read(summary, data))
            }
            "recent_history" => {
                let limit = vd::opt_u64(args, "limit").unwrap_or(20) as usize;
                Ok(ToolOutcome::read(
                    "Recent request history",
                    self.history_json(limit),
                ))
            }
            "list_reports" => {
                let limit = vd::opt_u64(args, "limit").unwrap_or(10) as usize;
                Ok(ToolOutcome::read(
                    "Recent run reports",
                    self.reports_json(limit),
                ))
            }
            "get_report" => {
                let report_id = vd::opt_str(args, "reportId");
                let target_name = vd::opt_str(args, "targetName");
                let reports = self.raw_reports();
                let (text, payload) =
                    compile_report_detail(&reports, report_id.as_deref(), target_name.as_deref())
                        .map_err(|m| Self::tool_err(name, m))?;
                Ok(ToolOutcome::read(text, payload))
            }
            "list_action_templates" => {
                let limit = clamp_list_limit(vd::opt_u64(args, "limit"), LIST_TEMPLATES_DEFAULT);
                let data = self.action_templates_json(limit);
                let total = data.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
                let shown = data.get("returned").and_then(|v| v.as_u64()).unwrap_or(0);
                Ok(ToolOutcome::read(
                    count_summary("library entries", total, shown),
                    data,
                ))
            }
            "list_data_sources" => {
                let data = self.data_sources_json();
                let count = data
                    .get("dataSources")
                    .and_then(|t| t.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                Ok(ToolOutcome::read(
                    format!("{count} data sources in total"),
                    data,
                ))
            }
            // ── Planning (Plan mode only) ──
            "present_plan" => {
                let plan = PlanArtifact::from_args(args)?;
                let stamped = self.persist_plan(plan)?;
                let digest = stamped.digest();
                Ok(ToolOutcome::planned(digest, stamped))
            }
            // ── Writes (Agent mode persists directly) ──
            _ if orbit_ai::tools::catalog::WRITE_TOOLS.contains(&name) => {
                let prepared = self
                    .prepare(name, args)?
                    .ok_or_else(|| Self::tool_err(name, "unable to prepare write operation"))?;
                // Build the inverse first: a missing/unreadable snapshot fails here, before anything is written.
                // Environment updates need the live entity because the proposal's before snapshot has secret values masked;
                // data-source updates / deletions need it for the same reason (connection strings and passwords).
                let live_env = match &prepared.op {
                    WriteOp::UpdateEnvironment(e) => self
                        .data
                        .environments_in(&self.ws())
                        .into_iter()
                        .find(|x| x.id == e.id),
                    _ => None,
                };
                let live_data_source = match &prepared.op {
                    WriteOp::UpdateDataSource(c) => self
                        .data
                        .data_sources()
                        .into_iter()
                        .find(|x| x.id == c.id),
                    WriteOp::DeleteDataSource(id) => self
                        .data
                        .data_sources()
                        .into_iter()
                        .find(|x| &x.id == id),
                    _ => None,
                };
                let undo = Self::undo_for(&prepared, live_env, live_data_source)?;
                self.apply(&prepared.op).await?;
                self.notify_changed(prepared.scope);
                // Include the id in the summary: this is the **only** place the model can get the new object's id. Previously it only returned "Applied: Create request: Login",
                // so when the model wanted to edit that request next it had to fabricate an id from memory, causing cascading "request req-xxx does not exist" failures.
                let mut summary = match prepared.after.get("id").and_then(|v| v.as_str()) {
                    Some(id) if !id.is_empty() => {
                        format!("Applied: {} (id={id})", prepared.title)
                    }
                    _ => format!("Applied: {}", prepared.title),
                };
                // Legacy bad references left on the request (not touched by this write) do not block it, but they are
                // reported so the model tells the user to repair / delete them instead of pretending all is well.
                if let Some(after) = prepared.after.as_object() {
                    let issues = vd::action_ref_warnings(after, &self.action_env());
                    if !issues.is_empty() {
                        summary.push_str(&format!(
                            "\nNote: this request still has {} action reference(s) that do not resolve, untouched by this edit: {}. \
                             Tell the user to fix or delete them in the interface module.",
                            issues.len(),
                            issues.join(" | ")
                        ));
                    }
                }
                // Library entries are workspace-wide: updating one changes the expanded action in every
                // referencing request at once, deleting one leaves dangling refs. Name the affected requests
                // so the model reports the blast radius instead of a clean-looking "Applied".
                let library_id = match &prepared.action {
                    ProposalAction::SaveActionTemplate {
                        template_id: Some(id),
                    } => Some(id.as_str()),
                    ProposalAction::DeleteActionTemplate { template_id } => Some(template_id.as_str()),
                    _ => None,
                };
                if let Some(id) = library_id {
                    let (count, hint) = self.template_usage_hint(id);
                    if count > 0 {
                        if matches!(
                            &prepared.action,
                            ProposalAction::DeleteActionTemplate { .. }
                        ) {
                            summary.push_str(&format!(
                                "\nNote: {count} request(s) still reference this deleted library item ({hint}), leaving dangling refs that log an error at execution. \
                                 Repair them with edit_action (op=update/delete), or create a replacement item and re-point the refs."
                            ));
                        } else {
                            summary.push_str(&format!(
                                "\nNote: this update immediately affects {count} referencing request(s) ({hint}); verify those requests and tell the user about the blast radius."
                            ));
                        }
                    }
                }
                let proposal = Proposal::new(
                    name,
                    prepared.title.clone(),
                    prepared.target.clone(),
                    prepared.action.clone(),
                    prepared.before.clone(),
                    prepared.after.clone(),
                );
                // Remember how to undo this write so the proposal card can offer "revert" (single change or whole turn).
                self.applied
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(AppliedWrite {
                        proposal_id: proposal.id.clone(),
                        turn_id: self.turn_id.clone(),
                        scope: prepared.scope,
                        title: prepared.title.clone(),
                        workspace_id: self.ws(),
                        undo,
                    });
                Ok(ToolOutcome {
                    ok: true,
                    summary,
                    payload: write_ack(&prepared),
                    proposal: Some(proposal),
                    plan: None,
                })
            }
            // ── Execution ──
            "run_request" => {
                let id = vd::require_str(args, "requestId")?;
                let env_id = vd::opt_str(args, "environmentId");
                let req = self
                    .data
                    .request(&id)
                    .ok_or_else(|| Self::tool_err(name, format!("request {id} does not exist")))?;
                let protocol = req.protocol().to_string();
                let ApiRequest::Http(http) = req else {
                    return Err(Self::tool_err(
                        name,
                        format!(
                            "request {id} uses protocol `{protocol}`: the assistant can run HTTP requests only. \
                             Tell the user to debug it manually in the interface module instead."
                        ),
                    ));
                };
                let payload = self
                    .run_http_request(&http, env_id.as_deref(), &self.cancel)
                    .await
                    .map_err(|err| {
                        // A user stop while the request is in flight is a cancellation, not "the request failed".
                        if err.is_cancelled() {
                            AiError::Cancelled
                        } else {
                            err
                        }
                    })?;
                let status = payload.get("status").and_then(|s| s.as_u64());
                let duration = payload.get("durationMs").and_then(|s| s.as_u64());
                let failed = payload
                    .get("failedAssertions")
                    .and_then(|f| f.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let summary = match (status, duration) {
                    (Some(s), Some(d)) => {
                        if failed > 0 {
                            format!("HTTP {s} · {d}ms · {failed} assertions failed")
                        } else {
                            format!("HTTP {s} · {d}ms · all assertions passed")
                        }
                    }
                    _ => payload
                        .get("error")
                        .and_then(|e| e.as_str())
                        .map(|e| format!("Request failed: {e}"))
                        .unwrap_or_else(|| "request executed".into()),
                };
                Ok(ToolOutcome {
                    ok: payload.get("error").is_none(),
                    summary,
                    payload,
                    proposal: None,
                    plan: None,
                })
            }
            "run_scenario" => {
                let id = vd::require_str(args, "scenarioId")?;
                let env = vd::opt_str(args, "environmentId");
                let raw = self.run_scenario_with_env(&id, env.as_deref()).await?;
                let (summary, payload) = summarize_scenario_result(&raw);
                Ok(ToolOutcome {
                    ok: payload.get("error").is_none(),
                    summary,
                    payload,
                    proposal: None,
                    plan: None,
                })
            }
            "run_suite" => {
                let id = vd::require_str(args, "suiteId")?;
                let env = vd::opt_str(args, "environmentId");
                let raw = self.run_suite(&id, env.as_deref()).await?;
                let (summary, payload) = summarize_suite_result(&raw);
                Ok(ToolOutcome {
                    ok: payload.get("error").is_none(),
                    summary,
                    payload,
                    proposal: None,
                    plan: None,
                })
            }
            "run_load_test" => {
                let id = vd::require_str(args, "requestId")?;
                let env_id = vd::opt_str(args, "environmentId");
                let (model, applied) =
                    ai_plan::normalize_load_model(args).map_err(|m| Self::tool_err(name, m))?;
                let thresholds = ai_plan::normalize_thresholds(args.get("thresholds"))
                    .map_err(|m| Self::tool_err(name, m))?;
                let raw = self
                    .run_load_test(&id, &model, &applied, &thresholds, env_id.as_deref())
                    .await?;
                let (summary, payload) = summarize_load_result(&raw);
                Ok(ToolOutcome {
                    ok: payload.get("error").is_none(),
                    summary,
                    payload,
                    proposal: None,
                    plan: None,
                })
            }
            "test_data_source" => {
                let id = vd::require_str(args, "dataSourceId")?;
                let exists = self.data.data_sources().iter().any(|c| c.id == id);
                if !exists {
                    return Err(Self::tool_err(
                        name,
                        format!("data source {id} does not exist; call list_data_sources first"),
                    ));
                }
                let report = self.data_sources.test(&id).await;
                let summary = if report.ok {
                    format!(
                        "Connection OK: {} ({} ms){}",
                        report.name,
                        report.latency_ms,
                        report
                            .detail
                            .as_deref()
                            .map(|d| format!(" · {d}"))
                            .unwrap_or_default()
                    )
                } else {
                    format!(
                        "Connection failed: {}",
                        report.error.as_deref().unwrap_or("unknown error")
                    )
                };
                Ok(ToolOutcome {
                    ok: report.ok,
                    summary,
                    payload: serde_json::to_value(&report)?,
                    proposal: None,
                    plan: None,
                })
            }
            other => Err(AiError::UnknownTool(other.to_string())),
        }
    }
}

impl TauriToolHost {
    /// Write the plan into the session file (the only persist action in Plan mode).
    ///
    /// The plan must travel with the session: later model turns see tool-result summaries, while the UI sees `session.plan`;
    /// both share one source - after refreshing the drawer or reopening the app the plan is still there, and the user can click "Start implementing" at any time.
    /// Revision semantics: calling `present_plan` repeatedly within one session increments `revision` while `created_at` is preserved.
    fn persist_plan(&self, plan: PlanArtifact) -> AiResult<PlanArtifact> {
        let mut session = self.sessions.load(&self.session_id)?;
        let (revision, created_at) = match &session.plan {
            Some(prev) => (prev.revision.saturating_add(1), prev.created_at),
            None => (1, 0),
        };
        let stamped = plan.stamped(
            revision,
            created_at,
            jiff::Timestamp::now().as_millisecond(),
        );
        session.plan = Some(stamped.clone());
        session.updated_at = jiff::Timestamp::now().as_millisecond();
        self.sessions.save(&session)?;
        Ok(stamped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_credentials_are_masked_but_the_host_is_kept() {
        assert_eq!(
            mask_url_password("mysql://user:topsecret@db:3306/app"),
            "mysql://user:***@db:3306/app"
        );
        assert_eq!(
            mask_url_password("redis://:pwd@cache:6379/0"),
            "redis://:***@cache:6379/0"
        );
        assert_eq!(
            mask_url_password("sqlite:/tmp/orbit.db"),
            "sqlite:/tmp/orbit.db",
            "a URL without userinfo is untouched"
        );
    }

    /// Connection info pasted into the assistant is registered in both the snapshot and the runtime registry, never
    /// echoed back to the model / change card, and every write is revertible with the real (unmasked) config.
    #[tokio::test]
    async fn data_source_crud_never_leaks_credentials_and_reverts() {
        let dir = std::env::temp_dir().join(format!("orbit-ai-ds-{}", uuid::Uuid::new_v4()));
        let data = Arc::new(
            DataService::open(FileStorage::new(dir.join("data.json")), 1)
                .await
                .unwrap(),
        );
        let ws = data
            .active_workspace_id()
            .unwrap_or_else(|| "default".to_string());
        let registry = Arc::new(orbit_datasource::DataSourceRegistry::new());
        let host = TauriToolHost {
            data: data.clone(),
            data_sources: registry.clone(),
            cookie_jar: Arc::new(tokio::sync::Mutex::new(
                orbit_engine::cookie_jar::CookieJar::new(),
            )),
            workspace_id: ws.clone(),
            app_data_dir: dir.clone(),
            bus: EventBus::new(),
            sessions: SessionStore::new(dir.join("sessions")),
            session_id: "sess-1".into(),
            cancel: CancellationToken::new(),
            turn_id: "turn-1".into(),
            applied: Arc::new(std::sync::Mutex::new(Vec::new())),
        };

        // 1. Create from connection info.
        let out = host
            .call(
                "create_data_source",
                &json!({
                    "name": "staging",
                    "kind": "pg",
                    "url": "postgresql://user:topsecret@db:5432/app",
                    "password": "topsecret",
                }),
            )
            .await
            .unwrap();
        let id = out.payload["id"].as_str().unwrap().to_string();
        assert!(out.summary.contains("Create data source: staging"));
        let proposal = serde_json::to_value(out.proposal.as_ref().unwrap())
            .unwrap()
            .to_string();
        assert!(
            !proposal.contains("topsecret"),
            "credentials must never reach the change card: {proposal}"
        );
        assert!(!out.payload.to_string().contains("topsecret"));
        assert!(proposal.contains("user:***@db:5432/app"), "{proposal}");
        let stored = data
            .data_sources()
            .into_iter()
            .find(|c| c.id == id)
            .unwrap();
        assert_eq!(stored.password.as_deref(), Some("topsecret"));
        assert_eq!(stored.kind, orbit_config::DataSourceKind::Postgres);
        assert!(
            registry.config(&id).await.is_some(),
            "the runtime registry must be updated as well"
        );

        // 2. Patch only the fields given; an omitted password keeps its value.
        let out = host
            .call(
                "update_data_source",
                &json!({
                    "dataSourceId": id,
                    "patch": { "enabled": false, "password": "{{env:DB_PASS}}" },
                }),
            )
            .await
            .unwrap();
        let updated = data
            .data_sources()
            .into_iter()
            .find(|c| c.id == id)
            .unwrap();
        assert!(!updated.enabled);
        assert_eq!(updated.password.as_deref(), Some("{{env:DB_PASS}}"));
        assert_eq!(updated.url, stored.url);
        assert!(
            !serde_json::to_value(&out.proposal)
                .unwrap()
                .to_string()
                .contains("{{env:DB_PASS}}")
        );

        // 3. A db action referencing it blocks deletion (remove_data_source would strip those actions).
        let req = vd::normalize_request(&json!({
            "name": "uses ds",
            "method": "GET",
            "url": "https://x",
            "preActions": [{ "type": "db", "datasource": id, "sql": "SELECT 1" }],
        }))
        .unwrap();
        let req_id = req.id().to_string();
        data.upsert_request(req).await.unwrap();
        let err = host
            .call("delete_data_source", &json!({ "dataSourceId": id }))
            .await
            .expect_err("a referenced data source must not be deleted")
            .to_string();
        assert!(err.contains("still referenced"), "{err}");
        data.remove_request(&req_id).await.unwrap();

        // 4. Delete, then revert with the real stored config (not the masked proposal snapshot).
        host.call("delete_data_source", &json!({ "dataSourceId": id }))
            .await
            .unwrap();
        assert!(data.data_sources().iter().all(|c| c.id != id));
        assert!(registry.config(&id).await.is_none());
        let entry = host.applied.lock().unwrap().last().unwrap().clone();
        revert_applied(&data, &registry, &ws, &entry.undo)
            .await
            .unwrap();
        let restored = data
            .data_sources()
            .into_iter()
            .find(|c| c.id == id)
            .unwrap();
        assert_eq!(restored.password.as_deref(), Some("{{env:DB_PASS}}"));
        assert!(!restored.enabled);
        assert!(registry.config(&id).await.is_some());

        // 5. Reverting a creation removes it from both places again.
        let create_entry = host.applied.lock().unwrap().first().unwrap().clone();
        revert_applied(&data, &registry, &ws, &create_entry.undo)
            .await
            .unwrap();
        assert!(data.data_sources().iter().all(|c| c.id != id));
        assert!(registry.config(&id).await.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_summary_names_failed_thresholds_and_clamped_values() {
        let value = json!({
            "status": "completed",
            "summary": { "total_requests": 120, "rps": 12.0, "p95_ms": 820.0, "p99_ms": 990.0, "error_rate": 2.5 },
            "thresholds": [
                { "label": "http_req_duration p(95) < 500", "actual": 820.0, "passed": false },
                { "label": "http_reqs count > 100", "actual": 120.0, "passed": true }
            ],
            "applied": {
                "vus": 100, "durationSec": 120, "rampUpSec": 5,
                "requestedVus": 500, "requestedDurationSec": 30, "requestedRampUpSec": 5,
                "clamped": true
            }
        });
        let (text, _payload) = summarize_load_result(&value);
        // A failed gate must be visible to the model with its actual value, not hidden behind a generic "complete"
        assert!(text.contains("thresholds FAILED"), "{text}");
        assert!(text.contains("p(95) < 500 (actual 820.00)"), "{text}");
        // Only failed conditions are listed by name
        assert!(!text.contains("count > 100 (actual"), "{text}");
        // Clamping must be reported honestly: requested 500 -> applied 100
        assert!(text.contains("vus 500->100"), "{text}");
        assert!(text.contains("durationSec 30->120"), "{text}");
    }

    #[test]
    fn load_summary_reports_all_passed_thresholds_without_clamp_note() {
        let value = json!({
            "status": "completed",
            "summary": { "total_requests": 10, "rps": 1.0, "p95_ms": 20.0, "p99_ms": 30.0, "error_rate": 0.0 },
            "thresholds": [{ "label": "http_req_duration p(95) < 500", "actual": 20.0, "passed": true }],
            "applied": { "vus": 5, "durationSec": 10, "rampUpSec": 0, "requestedVus": 5, "requestedDurationSec": 10, "requestedRampUpSec": 0, "clamped": false }
        });
        let (text, _) = summarize_load_result(&value);
        assert!(text.contains("all 1 thresholds passed"), "{text}");
        assert!(!text.contains("clamped"), "{text}");
    }

    #[test]
    fn scenario_summary_carries_data_driven_warning() {
        let value = json!({
            "status": "completed",
            "cases": [{ "name": "login", "status": "passed" }],
            "warnings": ["steps ran once; CSV rows were not expanded"]
        });
        let (text, payload) = summarize_scenario_result(&value);
        assert!(text.contains("note:"), "{text}");
        assert!(text.contains("CSV rows"), "{text}");
        assert_eq!(
            payload["warnings"][0],
            "steps ran once; CSV rows were not expanded"
        );
        assert_eq!(payload["passed"], 1);
    }

    #[test]
    fn suite_summary_counts_failed_scenarios() {
        let value = json!({
            "suiteId": "s1", "name": "Smoke", "total": 3, "passed": 2, "failed": 1,
            "cases": [{ "name": "a", "ok": true }, { "name": "b", "ok": false }]
        });
        let (text, payload) = summarize_suite_result(&value);
        assert_eq!(
            text,
            "Suite run complete: 2/3 scenarios passed, 1 not passed"
        );
        assert_eq!(payload["failed"], 1);
    }

    #[test]
    fn undo_of_create_removes_and_update_restores_the_before_snapshot() {
        let workspace = "ws-test";
        let collection = vd::normalize_collection(&json!({"name": "Demo"}), workspace).unwrap();
        let create = Prepared {
            scope: "collection",
            title: "Create collection: Demo".into(),
            target: "Workspace".into(),
            action: ProposalAction::CreateCollection,
            before: None,
            after: json!({}),
            op: WriteOp::CreateCollection(collection.clone()),
        };
        match TauriToolHost::undo_for(&create, None, None).unwrap() {
            UndoOp::RemoveCollection { id } => assert_eq!(id, collection.id),
            _ => panic!("creating a collection must undo by removing it"),
        }

        let existing = vd::normalize_request(&json!({
            "name": "login", "method": "GET", "url": "https://api.x.com/login"
        }))
        .unwrap();
        let request_id = existing.id().to_string();
        let mut updated = serde_json::to_value(&existing).unwrap();
        updated["url"] = json!("https://api.x.com/v2/login");
        let updated = serde_json::from_value::<ApiRequest>(updated).unwrap();
        let edit = Prepared {
            scope: "request",
            title: "Update request: login".into(),
            target: "Request login".into(),
            action: ProposalAction::UpdateRequest {
                request_id: request_id.clone(),
            },
            before: Some(serde_json::to_value(&existing).unwrap()),
            after: serde_json::to_value(&updated).unwrap(),
            op: WriteOp::UpdateRequest(updated),
        };
        match TauriToolHost::undo_for(&edit, None, None).unwrap() {
            UndoOp::RestoreRequest(before) => {
                assert_eq!(before.id(), request_id);
                assert_eq!(before.protocol(), "http");
            }
            _ => panic!("updating a request must undo by restoring its previous snapshot"),
        }
    }

    #[test]
    fn environment_secret_values_never_leave_the_host() {
        let before = vd::normalize_environment(
            &json!({"name":"staging","secrets":{"token":"old-secret","apiKey":"same-secret"}}),
            "ws",
        )
        .unwrap();
        let after = vd::normalize_environment(
            &json!({
                "name":"staging",
                "secrets":{"token":"new-secret","apiKey":"same-secret"}
            }),
            "ws",
        )
        .unwrap();
        let masked_before = redact_environment(&before, None);
        let masked_after = redact_environment(&after, Some(&before));
        for secret in ["old-secret", "new-secret", "same-secret"] {
            assert!(!masked_before.to_string().contains(secret));
            assert!(!masked_after.to_string().contains(secret));
        }
        // A changed secret must still be visible as a change (masked before vs "updated" after)
        assert_eq!(masked_after["secrets"]["token"], json!("(hidden) updated"));
        assert_eq!(masked_after["secrets"]["apiKey"], json!("(hidden)"));
    }

    #[test]
    fn remove_request_node_removes_nested_tree_nodes() {
        let mut items = vec![
            CollectionItem::Folder {
                id: "f1".into(),
                name: "folder".into(),
                items: vec![CollectionItem::Request {
                    id: "n1".into(),
                    request_id: "r1".into(),
                }],
            },
            CollectionItem::Request {
                id: "n2".into(),
                request_id: "r2".into(),
            },
        ];
        assert!(remove_request_node(&mut items, "r1"));
        assert!(
            !remove_request_node(&mut items, "r1"),
            "second removal is a no-op"
        );
        // The folder shell stays; only the request node inside it is detached
        assert_eq!(items.len(), 2);
        match &items[0] {
            CollectionItem::Folder { items, .. } => assert!(items.is_empty()),
            _ => panic!("folder must remain in the tree"),
        }
        assert!(remove_request_node(&mut items, "r2"));
        assert_eq!(items.len(), 1);
    }

    /// One tool, four operations: the merged `edit_action` must keep every behaviour of the four tools it replaced
    /// (insert position, patch, move, delete) and reject an unknown op with an actionable message.
    #[tokio::test]
    async fn edit_action_handles_all_four_ops_with_one_tool() {
        let dir =
            std::env::temp_dir().join(format!("orbit-ai-editaction-{}", uuid::Uuid::new_v4()));
        let data = Arc::new(
            DataService::open(FileStorage::new(dir.join("data.json")), 1)
                .await
                .unwrap(),
        );
        let ws = data
            .active_workspace_id()
            .unwrap_or_else(|| "default".to_string());
        let req = vd::normalize_request(&json!({
            "name": "login", "method": "POST", "url": "https://x/login",
            "preActions": [{ "type": "script", "code": "pm.environment.set('b', '2')" }]
        }))
        .unwrap();
        let id = req.id().to_string();
        data.upsert_request(req).await.unwrap();
        let host = TauriToolHost {
            data: data.clone(),
            data_sources: Arc::new(orbit_datasource::DataSourceRegistry::new()),
            cookie_jar: Arc::new(tokio::sync::Mutex::new(
                orbit_engine::cookie_jar::CookieJar::new(),
            )),
            workspace_id: ws.clone(),
            app_data_dir: dir.clone(),
            bus: EventBus::new(),
            sessions: SessionStore::new(dir.join("sessions")),
            session_id: "sess-1".into(),
            cancel: CancellationToken::new(),
            turn_id: "turn-1".into(),
            applied: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let codes = || -> Vec<String> {
            data.request(&id)
                .unwrap()
                .pre_actions()
                .iter()
                .map(|a| {
                    serde_json::to_value(a)
                        .unwrap()
                        .get("code")
                        .and_then(|c| c.as_str())
                        .unwrap_or("<anchor>")
                        .to_string()
                })
                .collect()
        };
        // Normalized request: [interpolate, script(b)]
        assert_eq!(codes().len(), 2);

        // op=insert at index 0 places the new action *before* the interpolation node (pre-interpolation).
        host.call(
            "edit_action",
            &json!({
                "requestId": id, "list": "pre", "op": "insert", "index": 0,
                "action": { "type": "script", "code": "pm.environment.set('a', '1')" }
            }),
        )
        .await
        .expect("insert before the anchor");
        assert!(codes()[0].contains("'a'"), "{:?}", codes());

        // op=update patches only the given field.
        let out = host
            .call(
                "edit_action",
                &json!({ "requestId": id, "list": "pre", "op": "update", "index": 0, "patch": { "code": "pm.environment.set('a', '9')" } }),
            )
            .await
            .expect("update");
        assert!(
            out.summary.starts_with("Applied: Update pre-actions"),
            "{}",
            out.summary
        );
        assert!(codes()[0].contains("'9'"), "{:?}", codes());
        // C1: the model gets a compact acknowledgement (id + action skeleton), not the whole request snapshot;
        // the full after-state still rides in the proposal for the UI diff.
        assert_eq!(out.payload["applied"], true);
        assert_eq!(out.payload["id"], id);
        let skeleton = out.payload["preActions"]
            .as_array()
            .expect("action skeleton");
        assert!(
            skeleton[0].as_str().unwrap().starts_with("#0 script"),
            "{skeleton:?}"
        );
        assert!(
            out.payload.get("headers").is_none(),
            "no full snapshot: {}",
            out.payload
        );
        let proposal = out.proposal.as_ref().expect("proposal for the UI diff");
        assert_eq!(
            proposal.after["name"], "login",
            "proposal must still carry the full after-state"
        );
        assert!(
            out.payload.to_string().chars().count() < 300,
            "ack must stay tiny: {}",
            out.payload
        );

        // op=move takes `index` as source and `to` as destination (the `from` alias works too).
        host.call(
            "edit_action",
            &json!({ "requestId": id, "list": "pre", "op": "move", "index": 0, "to": 2 }),
        )
        .await
        .expect("move");
        assert!(codes()[2].contains("'9'"), "{:?}", codes());

        // op=delete removes the action.
        host.call(
            "edit_action",
            &json!({ "requestId": id, "list": "pre", "op": "delete", "index": 2 }),
        )
        .await
        .expect("delete");
        assert_eq!(codes().len(), 2);

        // Actionable errors: unknown op lists the valid ones, missing patch names the parameter.
        let err = host
            .call(
                "edit_action",
                &json!({ "requestId": id, "list": "pre", "op": "upsert", "index": 0 }),
            )
            .await
            .expect_err("unknown op")
            .to_string();
        assert!(err.contains("unknown op `upsert`"), "{err}");
        assert!(err.contains("\"insert\""), "{err}");
        let err = host
            .call(
                "edit_action",
                &json!({ "requestId": id, "list": "pre", "op": "update", "index": 0 }),
            )
            .await
            .expect_err("missing patch")
            .to_string();
        assert!(err.contains("patch"), "{err}");

        // The old per-operation tool names are gone.
        assert!(host.call("update_action", &json!({})).await.is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// List-style reads are capped and self-describing: a large workspace must not dump every row into the model's
    /// context, but the payload has to say that it was cut (total / returned / truncated / hint) so the model asks for
    /// the rest instead of assuming the list is complete.
    #[tokio::test]
    async fn list_reads_are_capped_and_report_totals() {
        let dir = std::env::temp_dir().join(format!("orbit-ai-listcap-{}", uuid::Uuid::new_v4()));
        let data = Arc::new(
            DataService::open(FileStorage::new(dir.join("data.json")), 1)
                .await
                .unwrap(),
        );
        let ws = data
            .active_workspace_id()
            .unwrap_or_else(|| "default".to_string());
        for i in 0..25 {
            let req = vd::normalize_request(&json!({
                "name": format!("r{i}"), "method": "GET", "url": format!("https://x/{i}")
            }))
            .unwrap();
            data.upsert_request(req).await.unwrap();
        }
        let host = TauriToolHost {
            data: data.clone(),
            data_sources: Arc::new(orbit_datasource::DataSourceRegistry::new()),
            cookie_jar: Arc::new(tokio::sync::Mutex::new(
                orbit_engine::cookie_jar::CookieJar::new(),
            )),
            workspace_id: ws.clone(),
            app_data_dir: dir.clone(),
            bus: EventBus::new(),
            sessions: SessionStore::new(dir.join("sessions")),
            session_id: "sess-1".into(),
            cancel: CancellationToken::new(),
            turn_id: "turn-1".into(),
            applied: Arc::new(std::sync::Mutex::new(Vec::new())),
        };

        // Default limit: 20 of 25, and the headline + payload both say so.
        let out = host.call("list_requests", &json!({})).await.unwrap();
        assert_eq!(out.payload["total"], 25);
        assert_eq!(out.payload["returned"], 20);
        assert_eq!(out.payload["truncated"], true);
        assert_eq!(out.payload["requests"].as_array().unwrap().len(), 20);
        assert!(out.payload["hint"]
            .as_str()
            .unwrap()
            .contains("collectionId"));
        assert!(
            out.summary.contains("25 requests in total"),
            "{}",
            out.summary
        );
        assert!(out.summary.contains("showing first 20"), "{}", out.summary);

        // Explicit limit wins; a limit above the cap is clamped to 200 (so 25 rows all come back, untruncated).
        let out = host
            .call("list_requests", &json!({ "limit": 5 }))
            .await
            .unwrap();
        assert_eq!(out.payload["returned"], 5);
        assert_eq!(out.payload["truncated"], true);
        let out = host
            .call("list_requests", &json!({ "limit": 9999 }))
            .await
            .unwrap();
        assert_eq!(out.payload["returned"], 25);
        assert_eq!(out.payload["truncated"], false);
        assert!(out.payload.get("hint").is_none());
        assert_eq!(out.summary, "25 requests in total");

        // Scenarios/suites/data sets share the same cap and carry totals for each list.
        let out = host.call("list_scenarios", &json!({})).await.unwrap();
        assert_eq!(out.payload["total"]["scenarios"], 0);
        assert_eq!(out.payload["truncated"], false);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression for a request that already carries a broken db action (datasource deleted, so `datasource` is "").
    ///
    /// Before: every write on that request (update_request, insert_action, delete_action ...) failed validation on the
    /// **stored** bad action, the request was unwritable, and the model could not even delete the broken action
    /// because deleting also ran the same full check. Now: edits that do not touch it go through, the leftover is
    /// reported in the summary, the broken action can be deleted, and only editing it reports `preActions[1]`
    /// (zero-based, the same index get_request / delete_action use).
    #[tokio::test]
    async fn legacy_bad_action_does_not_block_unrelated_writes_on_the_same_request() {
        let dir = std::env::temp_dir().join(format!("orbit-ai-legacy-{}", uuid::Uuid::new_v4()));
        let data = Arc::new(
            DataService::open(FileStorage::new(dir.join("data.json")), 1)
                .await
                .unwrap(),
        );
        let ws = data
            .active_workspace_id()
            .unwrap_or_else(|| "default".to_string());
        let raw = json!({
            "id": "req-legacy", "name": "登录c", "protocol": "http", "method": "POST", "url": "https://x/login",
            "preActions": [
                { "type": "interpolate" },
                { "type": "db", "datasource": "", "sql": "SELECT 1" }
            ]
        });
        // Stored directly (bypassing validation): this is the state older data is in.
        let request: ApiRequest = serde_json::from_value(raw).unwrap();
        data.upsert_request(request).await.unwrap();

        let host = TauriToolHost {
            data: data.clone(),
            data_sources: Arc::new(orbit_datasource::DataSourceRegistry::new()),
            cookie_jar: Arc::new(tokio::sync::Mutex::new(
                orbit_engine::cookie_jar::CookieJar::new(),
            )),
            workspace_id: ws.clone(),
            app_data_dir: dir.clone(),
            bus: EventBus::new(),
            sessions: SessionStore::new(dir.join("sessions")),
            session_id: "sess-1".into(),
            cancel: CancellationToken::new(),
            turn_id: "turn-1".into(),
            applied: Arc::new(std::sync::Mutex::new(Vec::new())),
        };

        // 1. A patch that only sets assertions is applied, and the leftover is reported.
        let out = host
            .call(
                "update_request",
                &json!({
                    "requestId": "req-legacy",
                    "patch": { "assertions": [{ "type": "status", "value": 200 }, { "type": "duration_lt", "value": "2s" }] }
                }),
            )
            .await
            .expect("an assertion-only patch must not be blocked by a legacy db action");
        assert!(out.summary.starts_with("Applied:"), "{}", out.summary);
        assert!(
            out.summary.contains("still has 1 action reference"),
            "{}",
            out.summary
        );
        assert!(out.summary.contains("preActions[1]"), "{}", out.summary);

        // 2. Inserting into the post list works as well.
        let out = host
            .call(
                "edit_action",
                &json!({
                    "requestId": "req-legacy", "list": "post", "op": "insert",
                    "action": { "type": "script", "code": "pm.environment.set('token', 'x')" }
                }),
            )
            .await
            .expect("inserting a post action must not be blocked by the legacy pre action");
        assert!(out.summary.starts_with("Applied:"), "{}", out.summary);

        // 3. Touching the broken action itself is rejected with the zero-based index of the canonical list.
        let err = host
            .call(
                "edit_action",
                &json!({ "requestId": "req-legacy", "list": "pre", "op": "update", "index": 1, "patch": { "sql": "SELECT 2" } }),
            )
            .await
            .expect_err("editing the broken db action must still be rejected");
        let msg = err.to_string();
        assert!(msg.contains("preActions[1]"), "{msg}");
        assert!(msg.contains("no datasource yet"), "{msg}");

        // 4. Deleting the broken action succeeds; afterwards the request is clean.
        let out = host
            .call(
                "edit_action",
                &json!({ "requestId": "req-legacy", "list": "pre", "op": "delete", "index": 1 }),
            )
            .await
            .expect("deleting the broken action must succeed");
        assert!(out.summary.starts_with("Applied:"), "{}", out.summary);
        assert!(
            !out.summary.contains("still has"),
            "no leftover warning after the bad action is gone: {}",
            out.summary
        );
        let clean = data.request("req-legacy").unwrap();
        assert_eq!(
            clean.pre_actions().len(),
            1,
            "only the interpolation anchor remains"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Resending an action array through `update_request` must only validate the entries the patch adds or rewrites.
    ///
    /// A patch that resends `preActions` (JSON Merge Patch replaces arrays wholesale) repeats the stored entries
    /// verbatim; the legacy bad db action among them is not the model's output and must not re-block the write —
    /// otherwise "append one action by resending the list" fails with the same incident error all over again.
    #[tokio::test]
    async fn library_writes_report_the_referencing_requests() {
        let dir = std::env::temp_dir().join(format!("orbit-ai-lib-{}", uuid::Uuid::new_v4()));
        let data = Arc::new(
            DataService::open(FileStorage::new(dir.join("data.json")), 1)
                .await
                .unwrap(),
        );
        let ws = data
            .active_workspace_id()
            .unwrap_or_else(|| "default".to_string());
        let host = TauriToolHost {
            data: data.clone(),
            data_sources: Arc::new(orbit_datasource::DataSourceRegistry::new()),
            cookie_jar: Arc::new(tokio::sync::Mutex::new(
                orbit_engine::cookie_jar::CookieJar::new(),
            )),
            workspace_id: ws.clone(),
            app_data_dir: dir.clone(),
            bus: EventBus::new(),
            sessions: SessionStore::new(dir.join("sessions")),
            session_id: "sess-1".into(),
            cancel: CancellationToken::new(),
            turn_id: "turn-1".into(),
            applied: Arc::new(std::sync::Mutex::new(Vec::new())),
        };

        let col = host
            .call("create_collection", &json!({ "name": "Demo" }))
            .await
            .unwrap();
        let col_id = col.payload["id"].as_str().unwrap().to_string();
        let tpl = host
            .call(
                "save_action_template",
                &json!({ "name": "signing", "action": { "type": "script", "code": "sign();" } }),
            )
            .await
            .unwrap();
        let tpl_id = tpl.payload["id"].as_str().unwrap().to_string();
        host.call(
            "create_request",
            &json!({
                "collectionId": col_id,
                "request": {
                    "name": "登录", "method": "POST", "url": "https://x/login",
                    "preActions": [{ "type": "interpolate" }, { "type": "ref", "library_id": tpl_id }]
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            host.template_usage_names(&tpl_id),
            vec!["登录".to_string()]
        );

        // Updating an entry changes every referencing request at once: say so on the card and to the model.
        let out = host
            .call(
                "save_action_template",
                &json!({
                    "templateId": tpl_id,
                    "name": "signing v2",
                    "action": { "type": "script", "code": "signV2();" }
                }),
            )
            .await
            .unwrap();
        let proposal = serde_json::to_value(out.proposal.as_ref().unwrap())
            .unwrap()
            .to_string();
        assert!(proposal.contains("affects 1 request(s)"), "{proposal}");
        assert!(proposal.contains("登录"), "{proposal}");
        assert!(
            out.summary.contains("immediately affects 1 referencing request(s)"),
            "{}",
            out.summary
        );
        assert!(out.summary.contains("登录"), "{}", out.summary);

        // Deleting leaves dangling refs: report them with an actionable repair path.
        let out = host
            .call("delete_action_template", &json!({ "templateId": tpl_id }))
            .await
            .unwrap();
        let proposal = serde_json::to_value(out.proposal.as_ref().unwrap())
            .unwrap()
            .to_string();
        assert!(proposal.contains("1 request(s) referencing it"), "{proposal}");
        assert!(out.summary.contains("dangling refs"), "{}", out.summary);
        assert!(out.summary.contains("edit_action"), "{}", out.summary);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn update_request_resending_actions_checks_only_new_entries() {
        let dir = std::env::temp_dir().join(format!("orbit-ai-resend-{}", uuid::Uuid::new_v4()));
        let data = Arc::new(
            DataService::open(FileStorage::new(dir.join("data.json")), 1)
                .await
                .unwrap(),
        );
        let ws = data
            .active_workspace_id()
            .unwrap_or_else(|| "default".to_string());
        let raw = json!({
            "id": "req-legacy", "name": "登录c", "protocol": "http", "method": "POST", "url": "https://x/login",
            "preActions": [
                { "type": "interpolate" },
                { "type": "db", "datasource": "", "sql": "SELECT 1" }
            ]
        });
        // Stored directly (bypassing validation): this is the state older data is in.
        let request: ApiRequest = serde_json::from_value(raw).unwrap();
        data.upsert_request(request).await.unwrap();

        let host = TauriToolHost {
            data: data.clone(),
            data_sources: Arc::new(orbit_datasource::DataSourceRegistry::new()),
            cookie_jar: Arc::new(tokio::sync::Mutex::new(
                orbit_engine::cookie_jar::CookieJar::new(),
            )),
            workspace_id: ws.clone(),
            app_data_dir: dir.clone(),
            bus: EventBus::new(),
            sessions: SessionStore::new(dir.join("sessions")),
            session_id: "sess-1".into(),
            cancel: CancellationToken::new(),
            turn_id: "turn-1".into(),
            applied: Arc::new(std::sync::Mutex::new(Vec::new())),
        };

        // 1. Resending the stored entries untouched plus one new script is applied; the leftover is still reported.
        let out = host
            .call(
                "update_request",
                &json!({
                    "requestId": "req-legacy",
                    "patch": { "preActions": [
                        { "type": "interpolate" },
                        { "type": "db", "datasource": "", "sql": "SELECT 1" },
                        { "type": "script", "code": "pm.variables.set('a', '1')" }
                    ]}
                }),
            )
            .await
            .expect("repeating the stored entries must not re-block the patch");
        assert!(out.summary.starts_with("Applied:"), "{}", out.summary);
        assert!(
            out.summary.contains("still has 1 action reference"),
            "{}",
            out.summary
        );
        assert!(out.summary.contains("preActions[1]"), "{}", out.summary);

        // 2. A new entry with a dangling datasource reference is still rejected, at its zero-based index.
        let err = host
            .call(
                "update_request",
                &json!({
                    "requestId": "req-legacy",
                    "patch": { "preActions": [
                        { "type": "interpolate" },
                        { "type": "db", "datasource": "", "sql": "SELECT 1" },
                        { "type": "script", "code": "pm.variables.set('a', '1')" },
                        { "type": "db", "datasource": "ds-missing", "sql": "SELECT 2" }
                    ]}
                }),
            )
            .await
            .expect_err("a new db action with an unknown datasource must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("preActions[3]"), "{msg}");
        assert!(msg.contains("ds-missing"), "{msg}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reverting_a_created_request_removes_entity_and_tree_node() {
        let path =
            std::env::temp_dir().join(format!("orbit-ai-revert-{}.json", uuid::Uuid::new_v4()));
        let data = DataService::open(FileStorage::new(&path), 1).await.unwrap();
        let ws = data
            .active_workspace_id()
            .unwrap_or_else(|| "default".to_string());
        let collection = vd::normalize_collection(&json!({"name": "Demo"}), &ws).unwrap();
        let collection_id = collection.id.clone();
        data.upsert_collection(collection).await.unwrap();
        let request = vd::normalize_request(&json!({
            "name": "login", "method": "GET", "url": "https://api.x.com/login"
        }))
        .unwrap();
        let request_id = request.id().to_string();
        data.upsert_request(request).await.unwrap();
        let mut tree = data
            .collections_in(&ws)
            .into_iter()
            .find(|c| c.id == collection_id)
            .unwrap();
        assert!(insert_request_node(&mut tree.items, &request_id, None));
        data.upsert_collection(tree).await.unwrap();

        let registry = orbit_datasource::DataSourceRegistry::new();
        revert_applied(
            &data,
            &registry,
            &ws,
            &UndoOp::RemoveRequest {
                id: request_id.clone(),
                collection_id: Some(collection_id.clone()),
            },
        )
        .await
        .unwrap();

        assert!(data.request(&request_id).is_none());
        let tree = data
            .collections_in(&ws)
            .into_iter()
            .find(|c| c.id == collection_id)
            .unwrap();
        assert!(tree.items.is_empty(), "tree node must be removed as well");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn report_detail_names_failed_steps_and_compares_with_the_previous_run() {
        let reports = vec![
            json!({
                "id": "r-old", "targetType": "suite", "targetId": "s1", "targetName": "Smoke",
                "runMode": "serial", "status": "fail", "startedAt": 1000, "durationMs": 1200, "envName": "staging",
                "totalPass": 6, "totalFail": 4, "totalSkip": 0,
                "cases": [
                    { "scenarioId": "c1", "scenarioName": "login", "pass": 4, "fail": 4, "skip": 0, "durationMs": 800, "failedRows": [2], "error": "" }
                ],
                "steps": [
                    { "caseId": "c1", "name": "POST /login", "status": "fail", "message": "expected 200 got 500", "durationMs": 120, "rowIndex": 2 }
                ]
            }),
            json!({
                "id": "r-new", "targetType": "suite", "targetId": "s1", "targetName": "Smoke",
                "runMode": "serial", "status": "fail", "startedAt": 2000, "durationMs": 1500, "envName": "staging",
                "totalPass": 8, "totalFail": 2, "totalSkip": 0,
                "cases": [
                    { "scenarioId": "c1", "scenarioName": "login", "pass": 6, "fail": 2, "skip": 0, "durationMs": 900, "failedRows": [], "error": "token missing" },
                    { "scenarioId": "c2", "scenarioName": "order", "pass": 2, "fail": 0, "skip": 0, "durationMs": 300 }
                ],
                "steps": [
                    { "caseId": "c1", "name": "POST /login", "status": "fail", "message": "status 401", "durationMs": 80 },
                    { "caseId": "c2", "name": "GET /order", "status": "pass", "message": "", "durationMs": 40 }
                ]
            }),
            json!({
                "id": "r-other", "targetType": "case", "targetId": "c9", "targetName": "other",
                "status": "pass", "startedAt": 3000, "durationMs": 100, "totalPass": 1, "totalFail": 0,
                "cases": [], "steps": []
            }),
        ];
        let (text, payload) = compile_report_detail(&reports, None, Some("smoke")).unwrap();
        assert_eq!(
            payload["report"]["id"], "r-new",
            "case-insensitive target lookup picks the newest matching run"
        );
        assert_eq!(payload["previous"]["id"], "r-old");
        assert_eq!(payload["comparison"]["failDelta"], -2);
        assert_eq!(payload["comparison"]["status"], "fail -> fail");
        assert_eq!(payload["report"]["failedStepCount"], 1);
        assert_eq!(payload["report"]["failedSteps"][0]["scenarioName"], "login");
        assert!(
            text.contains("Compared with the previous run r-old"),
            "{text}"
        );
        assert!(text.contains("failed 4 -> 2 (-2)"), "{text}");
        assert!(text.contains("login › POST /login: status 401"), "{text}");
        assert!(text.contains("token missing"), "{text}");

        // explicit id wins over target name; a target with no earlier run has nothing to compare
        let (_, by_id) = compile_report_detail(&reports, Some("r-other"), None).unwrap();
        assert_eq!(by_id["report"]["id"], "r-other");
        assert!(by_id.get("previous").is_none());

        // unknown id / empty registry are clear errors rather than silent nulls
        assert!(compile_report_detail(&reports, Some("missing"), None)
            .unwrap_err()
            .contains("does not exist"));
        assert!(compile_report_detail(&[], None, None)
            .unwrap_err()
            .contains("no run reports"));
    }

    #[test]
    fn data_driven_summary_counts_failed_rows_and_names_them() {
        let value = json!({
            "status": "completed",
            "dataDriven": true,
            "dataSet": { "id": "ds1", "name": "login.csv" },
            "rows": 3,
            "iterations": 1,
            "passed": 2,
            "failed": 1,
            "total": 3,
            "failedRows": [2],
            "cases": [
                { "name": "row 1", "status": "passed", "row": 1, "runs": 1, "durationMs": 12, "error": null },
                { "name": "row 2", "status": "failed", "row": 2, "runs": 1, "durationMs": 30, "error": "1 of 2 steps failed" }
            ]
        });
        let (text, payload) = summarize_scenario_result(&value);
        assert!(
            text.contains("1 of 3 data rows failed (rows 2, data set `login.csv`)"),
            "{text}"
        );
        assert!(text.contains("login.csv"), "{text}");
        assert_eq!(payload["passed"], 2);
        assert_eq!(payload["total"], 3);
        assert_eq!(payload["failed"], 1);
        assert_eq!(payload["failedRows"][0], 2);
        assert_eq!(payload["cases"][1]["row"], 2);

        let ok = json!({
            "status": "completed", "dataDriven": true,
            "dataSet": { "id": "ds1", "name": "login.csv" },
            "rows": 2, "iterations": 1, "passed": 2, "failed": 0, "total": 2,
            "failedRows": [], "cases": []
        });
        let (text, payload) = summarize_scenario_result(&ok);
        assert!(
            text.contains("all 2 data rows from `login.csv` passed"),
            "{text}"
        );
        assert_eq!(payload["passed"], payload["total"]);
    }

    #[test]
    fn scenario_failure_detection_reads_the_runner_shapes() {
        let failed = json!({
            "status": "completed",
            "summary": { "total_requests": 3, "total_failures": 1 }
        });
        assert_eq!(
            scenario_run_failure(&failed).as_deref(),
            Some("1 of 3 steps failed")
        );
        let ok = json!({
            "status": "completed",
            "summary": { "total_requests": 3, "total_failures": 0 },
            "all_thresholds_passed": true
        });
        assert!(scenario_run_failure(&ok).is_none());
        let error = json!({ "status": "error", "error": "connect refused" });
        assert_eq!(
            scenario_run_failure(&error).as_deref(),
            Some("connect refused")
        );
        let gate = json!({
            "status": "completed",
            "summary": { "total_requests": 1, "total_failures": 0 },
            "all_thresholds_passed": false
        });
        assert!(scenario_run_failure(&gate).is_some());
    }

    #[test]
    fn request_nodes_can_be_located_in_nested_tree() {
        let items = vec![
            CollectionItem::Request {
                id: "n1".into(),
                request_id: "r-root".into(),
            },
            CollectionItem::Folder {
                id: "f1".into(),
                name: "Auth".into(),
                items: vec![CollectionItem::Folder {
                    id: "f2".into(),
                    name: "Login".into(),
                    items: vec![CollectionItem::Request {
                        id: "n2".into(),
                        request_id: "r-deep".into(),
                    }],
                }],
            },
        ];
        assert_eq!(locate_request_node(&items, "r-root"), Some(None));
        assert_eq!(
            locate_request_node(&items, "r-deep"),
            Some(Some("f2".to_string()))
        );
        assert_eq!(locate_request_node(&items, "missing"), None);
    }

    #[test]
    fn nested_steps_are_scanned_for_request_references() {
        let step = |id: &str| {
            ScenarioStep::Request(orbit_data::model::StepRequest {
                base: orbit_data::model::StepBase {
                    id: id.into(),
                    name: id.into(),
                    disabled: None,
                },
                request_id: Some(id.into()),
                extract_path: None,
                extract_var: None,
                extract_type: None,
            })
        };
        let steps = vec![ScenarioStep::Loop(orbit_data::model::StepLoop {
            base: orbit_data::model::StepBase {
                id: "loop".into(),
                name: "loop".into(),
                disabled: None,
            },
            count: 2,
            children: vec![step("r-inner")],
        })];
        assert!(steps_reference_request(&steps, "r-inner"));
        assert!(!steps_reference_request(&steps, "r-other"));
    }

    #[test]
    fn deleting_a_request_undoes_by_restoring_entity_and_placement() {
        let existing = vd::normalize_request(&json!({
            "name": "login", "method": "GET", "url": "https://api.x.com/login"
        }))
        .unwrap();
        let delete = Prepared {
            scope: "request",
            title: "Delete request: login".into(),
            target: "Request login".into(),
            action: ProposalAction::DeleteRequest {
                request_id: existing.id().to_string(),
            },
            before: Some(serde_json::to_value(&existing).unwrap()),
            after: Value::Null,
            op: WriteOp::DeleteRequest {
                id: existing.id().to_string(),
                collection_id: Some("c1".into()),
                parent_id: Some("f1".into()),
            },
        };
        match TauriToolHost::undo_for(&delete, None, None).unwrap() {
            UndoOp::RestoreDeletedRequest {
                request,
                collection_id,
                parent_id,
            } => {
                assert_eq!(request.id(), existing.id());
                assert_eq!(collection_id.as_deref(), Some("c1"));
                assert_eq!(parent_id.as_deref(), Some("f1"));
            }
            _ => panic!("deleting a request must undo by restoring it with its tree placement"),
        }
        let scenario = Scenario {
            id: "sc1".into(),
            name: "login flow".into(),
            workspace_id: "ws-test".into(),
            description: None,
            steps: Vec::new(),
            folder_id: None,
            priority: None,
            env_id: None,
            data_set_id: None,
            use_data_set: None,
            iterations: None,
            on_error: None,
            record_request_details: None,
        };
        let delete_scenario = Prepared {
            scope: "scenario",
            title: "Delete scenario: login flow".into(),
            target: "Scenario login flow".into(),
            action: ProposalAction::DeleteScenario {
                scenario_id: "sc1".into(),
            },
            before: Some(serde_json::to_value(&scenario).unwrap()),
            after: Value::Null,
            op: WriteOp::DeleteScenario("sc1".into()),
        };
        match TauriToolHost::undo_for(&delete_scenario, None, None).unwrap() {
            UndoOp::RestoreScenario(restored) => assert_eq!(restored.id, "sc1"),
            _ => panic!("deleting a scenario must undo by restoring it"),
        }
    }
}
