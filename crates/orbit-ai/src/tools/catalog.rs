//! v1 tool catalog: names, authorization tiers, model-facing descriptions and parameter schemas.
//!
//! For **strongly typed entities** (request definitions / scenarios / suites / data sets) the parameter schema
//! deliberately only gives `type: object` + key field notes; the model fills the rest from the project model,
//! and [`super::validate`] is the real gate before persistence (validation errors are fed back to the model to retry).
//! This avoids hand-writing and maintaining a huge JSON Schema in Rust.

use serde_json::{json, Value};

use super::{ToolKind, ToolSpec};

/// Read tools (execute directly, no confirmation).
pub const READ_TOOLS: &[&str] = &[
    "list_collections",
    "list_requests",
    "get_request",
    "list_environments",
    "list_models",
    "list_scenarios",
    "list_action_templates",
    "list_data_sources",
    "recent_history",
    "list_reports",
    "get_report",
];

/// Write tools (propose and await confirmation by default; persisted directly once the session enables "auto-apply").
pub const WRITE_TOOLS: &[&str] = &[
    "create_collection",
    "create_request",
    "update_request",
    "edit_action",
    "save_action_template",
    "delete_action_template",
    "create_scenario_folder",
    "create_scenario",
    "update_scenario",
    "create_suite",
    "update_suite",
    "create_data_set",
    "update_data_set",
    "create_environment",
    "update_environment",
    "create_data_source",
    "update_data_source",
    "delete_data_source",
    "delete_request",
    "delete_scenario",
    "delete_suite",
    "delete_data_set",
];

/// Execute tools (always require confirmation; load tests also confirm the parameter caps).
pub const EXECUTE_TOOLS: &[&str] = &[
    "run_request",
    "run_scenario",
    "run_suite",
    "run_load_test",
    "test_data_source",
];

/// Plan tools (visible only in Plan mode; produce no side effects).
pub const PLAN_TOOLS: &[&str] = &["present_plan"];

/// The **complete** shape description of an action (an element of the pre/post action lists).
///
/// Database action fields must be written in full: earlier prompts mentioned only `{type,datasource,sql}`,
/// so when editing an action the model dropped the whole `command/args/target/extract_var/columns/retry` block
/// (especially fatal when the action list has whole-array replacement semantics).
const ACTION_SHAPE: &str = "Action shapes (only these four): \
script {type:\"script\",code:\"…\",name?:\"display name\",enabled?:true};\
database query {type:\"db\",datasource:\"datasource id\",sql?:\"SQL\",command?:\"REDIS command\",args?:[\"…\"],\
target?:{type:\"scalar\"|\"row\"|\"column\"|\"row_count\"|\"path\",row?:0,column?:\"column name\",path?:\"a.b\"},\
extract_var?:\"variable name to write\",columns?:[{column:\"column name\",var:\"variable name\"}],row?:0,\
retry?:{interval_ms?:200,max_attempts?:3,timeout_ms?:5000},name?,enabled?};\
script library ref {type:\"ref\",library_id:\"library item id\",name?:\"optional alias\",enabled?} (edit the item -> all references take effect immediately);\
built-in interpolation node {type:\"interpolate\"} (always present and unique; cannot be added / edited / deleted / moved).";

/// Indexing and timing notes for action lists (shared by the action-level tool `edit_action`).
const ACTION_LIST_SHAPE: &str = "list=\"pre\" = pre-request action list (one ordered list, order = execution order, containing the built-in interpolation node: \
actions before it = **pre-interpolation**, after it = **post-interpolation**), list=\"post\" = post-response action list (runs after the response arrives).\
index **starts at 0** and must be an index into the **current** list - read first with get_request (it returns the exact execution order,\
including the built-in interpolation node); indices shift as actions are added/removed, so call get_request again before editing the next one.";

/// Shape description of a script library item.
const ACTION_TEMPLATE_SHAPE: &str =
    "Library item object: name (display name; used as the action display name after expansion), \
description? (notes), action (**must** be {type:\"script\",…} or {type:\"db\",…}:\
it cannot be the built-in interpolation node, nor reference another library item).";

/// HTTP fields outside the common request shape.
///
/// The assistant only creates, edits and runs HTTP requests. WebSocket/gRPC/TCP/UDP/SSE/GraphQL exist in the desktop app
/// but are not open to the AI: validation rejects them and the host cannot execute them. Their field shapes are deliberately
/// **not** described to the model any more — advertising them only produced requests the assistant could never verify.
const HTTP_EXTRA_SHAPE: &str = "\
HTTP additionally supports: responses[{id,name,status,contentType,body,description?,schema?}] (response examples/models),\
cookies[{name,value,domain,path,enabled}], bodyByMode{\"json\":\"…\"} (request body stored per mode).";

/// Key field notes for a request definition object (a "shape hint" for the model).
///
/// The "minimal valid shape" at the end is deliberate: the model follows a **concrete example** far better than a field list,
/// and without it the most common failure is omitting `method` (then it reports "an HTTP request needs at least method and url").
fn request_shape() -> String {
    format!(
        "Request definition object. Common fields: \
name (request name), protocol (always http: the assistant only supports HTTP requests - never emit websocket/grpc/tcp/udp/sse/graphql),\
method, url, headers[{{key,value,enabled}}], queryParams[], pathParams[],\
body (string), bodyMode (none/json/xml/form-data/x-www-form-urlencoded/raw/binary),\
contentType, formParams[], auth{{type:none|bearer|basic|api-key,token/username/password/key/value,addTo}},\
preActions[...] (**one ordered list**, order = execution order), postActions[...] (runs after the response arrives),\
assertions[{{...}}] (assertions). Script and database actions share the same pm.* API.\
{HTTP_EXTRA_SHAPE}\
{ACTION_SHAPE}\
**{{type:\"interpolate\"}}** is the built-in 'interpolation' node (turns the request template into the final payload; cannot be deleted/edited):\
actions **before it** = **pre-interpolation** (scripts/DB queries write variables first, then variable interpolation runs; variables set here are usable in this very request),\
actions **after it** = **post-interpolation** (they see the final payload; good for signing/encryption; edits to pm.request.* are exactly what gets sent).\
prereqScript / postreqScript are **legacy single-script fields** (folded into the action list: prereqScript means post-interpolation);\
new configurations must use preActions / postActions, and **a single action is edited with edit_action** (op=update/insert/delete/move)\
(addressed by index; do not resend the whole array - that loses fields easily).\
URL and script text may use project variable syntax {{{{var}}}} or dynamic values {{{{$category.method}}}}.\
Minimal valid shape of an HTTP request (always provide the required fields exactly like this):\
{{\"name\":\"login\",\"method\":\"POST\",\"url\":\"https://api.example.com/login\",\"headers\":[{{\"key\":\"Content-Type\",\"value\":\"application/json\",\"enabled\":true}}],\"body\":\"{{\\\"user\\\":\\\"{{{{username}}}}\\\"}}\",\"bodyMode\":\"json\",\"preActions\":[{{\"type\":\"script\",\"code\":\"pm.environment.set('t', '1')\"}},{{\"type\":\"interpolate\"}}],\"assertions\":[{{\"type\":\"status\",\"value\":200}}]}}"
    )
}

/// Key field notes for a scenario object.
const SCENARIO_SHAPE: &str = "Automation scenario object. Fields: name, description, priority (p0-p3), \
envId, folderId (owning folder, default = root), iterations, onError (stop/continue/next-loop),\
dataSetId, useDataSet, steps[]: each step {type, name, disabled?, ...}, executed in order. Step types:\
request{requestId, extractPath?, extractVar?, extractType?},\
loop{count, children[]}, condition{expr, children[], elseChildren[]},\
wait{ms}, group{children[]}, setvar{varKey, varValue}.\
(id is auto-generated when omitted; requestId must be an existing **HTTP** request id - get it with list_requests first; \
a step referencing a non-HTTP request is rejected because the assistant cannot run those protocols;\
extractType is one of jsonpath (default) / jmespath / header / regex / cookie, and extractPath's meaning follows accordingly.)";

/// Key field notes for a suite object.
const SUITE_SHAPE: &str = "Test suite object. Fields: name, description, envId, \
runMode (serial/parallel), concurrency (1-10, effective with parallel), memberIds (array of scenario ids, required).";

/// Key field notes for a data set object.
const DATASET_SHAPE: &str = "CSV data set object. Fields: name, csv (CSV text whose first row is the header), \
mode (sequential/random/shuffle, default sequential). columns and rowCount are derived automatically.";

fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn string_prop(desc: &str) -> Value {
    json!({ "type": "string", "description": desc })
}

fn number_prop(desc: &str) -> Value {
    json!({ "type": "number", "description": desc })
}

fn entity_prop(desc: &str) -> Value {
    json!({ "type": "object", "description": desc, "additionalProperties": true })
}

/// Return all tools (the order is the display order in the prompt).
pub fn all_tools() -> Vec<ToolSpec> {
    vec![
        // ─── read ───
        ToolSpec {
            name: "list_collections".into(),
            kind: ToolKind::Read,
            description: "List the collection tree of the current workspace (collection -> folder -> request id/name/method/URL summary).\
Use it to determine collectionId and parentId before creating or editing a request.".into(),
            parameters: object_schema(json!({}), &[]),
        },
        ToolSpec {
            name: "list_requests".into(),
            kind: ToolKind::Read,
            description: "List request summaries (id, name, protocol, method, URL, runnable). Can be filtered by collectionId.\
Entries with `runnable: false` (non-HTTP protocols) are read-only for the assistant: it cannot edit or run them.".into(),
            parameters: object_schema(
                json!({
                    "collectionId": string_prop("collection id; default = all collections"),
                    "limit": number_prop("max rows to return, default 20, max 200; the payload reports total/truncated")
                }),
                &[],
            ),
        },
        ToolSpec {
            name: "get_request".into(),
            kind: ToolKind::Read,
            description: "Read the full definition of a request (including action lists and assertions): preActions / postActions are returned in\
**execution order** (the built-in interpolation node is in place and legacy single-script fields are folded in), and index in the action-level tools refers to this list.\
Call it before editing a request or an action. Non-HTTP requests come back with `runnable: false`: read them only, do not try to edit or run them.".into(),
            parameters: object_schema(json!({ "requestId": string_prop("request id") }), &["requestId"]),
        },
        ToolSpec {
            name: "list_environments".into(),
            kind: ToolKind::Read,
            description: "List environments with their id, name, variable names, secret names and whether they are the active one \
(**no secret values, and variable values are not listed either - read them with the user**). \
Use it to get real environment ids for update_environment and run_* calls.".into(),
            parameters: object_schema(json!({}), &[]),
        },
        ToolSpec {
            name: "list_models".into(),
            kind: ToolKind::Read,
            description: "List data models (names and field summaries) to align request/response structures when generating requests.".into(),
            parameters: object_schema(json!({}), &[]),
        },
        ToolSpec {
            name: "list_scenarios".into(),
            kind: ToolKind::Read,
            description: "List automation scenarios (id, name, priority, folder, step count), suites and CSV data sets \
(id, name, columns, rowCount). Use it to get real ids for create/update_scenario (dataSetId), create_suite / update_suite \
(memberIds) and run_suite. Each list is capped; total.* holds the real counts.".into(),
            parameters: object_schema(
                json!({ "limit": number_prop("max rows per list, default 20, max 200") }),
                &[],
            ),
        },
        ToolSpec {
            name: "list_action_templates".into(),
            kind: ToolKind::Read,
            description: format!(
                "List the script library items of the current workspace (id, name, notes and full action).\
Call it to get real ids before reusing an item via `{{type:\"ref\",library_id:\"…\"}}` (editing the item -> all references take effect immediately).\
{ACTION_TEMPLATE_SHAPE}"
            ),
            parameters: object_schema(
                json!({ "limit": number_prop("max rows to return, default 10, max 200") }),
                &[],
            ),
        },
        ToolSpec {
            name: "list_data_sources".into(),
            kind: ToolKind::Read,
            description: "List available data sources (id, name, type; **no credentials**).\
The datasource of a database action must be one of these ids - a made-up id only fails at runtime.\
In Agent mode the connection registry can be edited with create_data_source / update_data_source / delete_data_source, and test_data_source checks connectivity.".into(),
            parameters: object_schema(json!({}), &[]),
        },
        ToolSpec {
            name: "recent_history".into(),
            kind: ToolKind::Read,
            description: "Read recently sent request records (method, URL, status code, duration) to explain failures or generate regression scenarios.".into(),
            parameters: object_schema(
                json!({ "limit": number_prop("number of entries to return, default 20, max 100") }),
                &[],
            ),
        },
        ToolSpec {
            name: "list_reports".into(),
            kind: ToolKind::Read,
            description: "List recent scenario/suite run report summaries (id, target, status, pass/fail counts, duration). \
Call get_report with a report id (or targetName) to see which cases and steps failed and how the run compares with the previous one.".into(),
            parameters: object_schema(
                json!({ "limit": number_prop("number of entries to return, default 10, max 50") }),
                &[],
            ),
        },
        ToolSpec {
            name: "get_report".into(),
            kind: ToolKind::Read,
            description: "Read one run report in detail: failed scenarios (fail counts, failed data rows, error text), the failing steps with \
their messages, and a comparison with the previous run of the same target (status / pass / fail / duration deltas). \
Pick the report with `reportId` (from list_reports) or `targetName` (newest run of that scenario/suite); with neither it returns the latest report.".into(),
            parameters: object_schema(
                json!({
                    "reportId": string_prop("report id from list_reports (optional)"),
                    "targetName": string_prop("scenario or suite name to look up the newest report for (optional)"),
                }),
                &[],
            ),
        },
        // ─── write (proposal) ───
        ToolSpec {
            name: "create_collection".into(),
            kind: ToolKind::Write,
            description: "Create a collection (a request group).".into(),
            parameters: object_schema(
                json!({
                    "name": string_prop("collection name"),
                    "description": string_prop("collection notes (optional)"),
                }),
                &["name"],
            ),
        },
        ToolSpec {
            name: "create_request".into(),
            kind: ToolKind::Write,
            description: format!(
                "Create a request in the given collection (pre/post actions and assertions can be generated at the same time). {}",
                request_shape()
            ),
            parameters: object_schema(
                json!({
                    "collectionId": string_prop("target collection id (get it with list_collections first)"),
                    "parentId": string_prop("target folder id; default = collection root"),
                    // The full shape is already in the tool description above: repeating it here doubled the schema
                    // size of the most expensive tool for no extra information the model could use.
                    "request": entity_prop("the request definition object (fields and minimal valid shape are described in this tool's description)"),
                }),
                &["collectionId", "request"],
            ),
        },
        ToolSpec {
            name: "update_request".into(),
            kind: ToolKind::Write,
            description: "Edit the **fields** of an existing request. patch is a partial field set (JSON Merge Patch: null deletes the field);\
it is merged with the current definition before validation, so only the fields to change are needed.\
To edit a **single action** (e.g. the SQL of a database action or the code of a script) use edit_action - doing it here means resending the whole array\
preActions/postActions, which loses fields easily.".into(),
            parameters: object_schema(
                json!({
                    "requestId": string_prop("request id"),
                    "patch": entity_prop("fields to override, e.g. {\"url\":\"https://new\",\"method\":\"POST\"}"),
                }),
                &["requestId", "patch"],
            ),
        },
        ToolSpec {
            name: "edit_action".into(),
            kind: ToolKind::Write,
            description: format!(
                "Edit **one** action of a request's action list; `op` selects the operation.\
op=\"update\": patch the fields of the action at `index` (only the given fields change), e.g. patch {{\"sql\":\"SELECT …\"}} for a DB action or {{\"code\":\"…\"}} for a script; an action type cannot be switched via patch (use op=\"delete\" then op=\"insert\").\
op=\"insert\": add `action` (a full action object) at `index`; omit index = append to the end (in the pre list that is post-interpolation; to place it pre-interpolation insert before the built-in interpolation node).\
op=\"delete\": remove the action at `index`.\
op=\"move\": move the action at `index` to `to` (crossing the built-in interpolation node changes timing: before = pre-interpolation, after = post-interpolation).\
{ACTION_LIST_SHAPE} {ACTION_SHAPE}"
            ),
            parameters: object_schema(
                json!({
                    "requestId": string_prop("request id"),
                    "list": string_prop("action list: \"pre\" (pre-request, includes the built-in interpolation node) or \"post\" (post-response)"),
                    "op": string_prop("operation: \"update\" | \"insert\" | \"delete\" | \"move\""),
                    "index": number_prop("0-based action index (from get_request): the target for update/delete/move, the insertion position for insert (omit = append)"),
                    "patch": entity_prop("op=update: fields to override, e.g. {\"sql\":\"SELECT id FROM users\"} or {\"code\":\"sign()\"}"),
                    "action": entity_prop("op=insert: the full action to insert, e.g. {\"type\":\"db\",\"datasource\":\"ds-1\",\"sql\":\"SELECT 1\"}"),
                    "to": number_prop("op=move: destination index (0-based)"),
                }),
                &["requestId", "list", "op"],
            ),
        },
        ToolSpec {
            name: "save_action_template".into(),
            kind: ToolKind::Write,
            description: format!(
                "Create or update a **script library item** (a workspace-level reusable action). Omit templateId = create (returns the new id);\
passing it = update that item. An update **immediately affects every request referencing it**: confirm the blast radius with list_action_templates / get_request first.\
{ACTION_TEMPLATE_SHAPE}"
            ),
            parameters: object_schema(
                json!({
                    "templateId": string_prop("library item id to update (omit = create)"),
                    "name": string_prop("library item name (e.g. \"compute signature\")"),
                    "description": string_prop("notes (optional)"),
                    "action": entity_prop("library item action: {\"type\":\"script\",\"code\":\"…\"} or {\"type\":\"db\",\"datasource\":\"…\",\"sql\":\"…\"}"),
                }),
                &["name", "action"],
            ),
        },
        ToolSpec {
            name: "delete_action_template".into(),
            kind: ToolKind::Write,
            description: "Delete a script library item. **Requests referencing it are not cleaned up automatically**, leaving dangling refs\
(an error is logged at execution time but the request is not interrupted) - confirm the blast radius before deleting, and update it with save_action_template instead when appropriate.".into(),
            parameters: object_schema(
                json!({ "templateId": string_prop("library item id") }),
                &["templateId"],
            ),
        },
        ToolSpec {
            name: "create_scenario_folder".into(),
            kind: ToolKind::Write,
            description: "Create a scenario folder (to organize automation scenarios).".into(),
            parameters: object_schema(
                json!({
                    "name": string_prop("folder name"),
                    "parentId": string_prop("parent folder id; default = root"),
                }),
                &["name"],
            ),
        },
        ToolSpec {
            name: "create_scenario".into(),
            kind: ToolKind::Write,
            description: format!("Create an automation scenario. {SCENARIO_SHAPE}"),
            parameters: object_schema(
                json!({
                    "scenario": entity_prop(SCENARIO_SHAPE),
                    "folderId": string_prop("owning folder id (optional)"),
                }),
                &["scenario"],
            ),
        },
        ToolSpec {
            name: "update_scenario".into(),
            kind: ToolKind::Write,
            description: "Edit an existing scenario (patch has JSON Merge Patch semantics).".into(),
            parameters: object_schema(
                json!({
                    "scenarioId": string_prop("scenario id"),
                    "patch": entity_prop("fields to override, e.g. {\"steps\":[...]}"),
                }),
                &["scenarioId", "patch"],
            ),
        },
        ToolSpec {
            name: "create_suite".into(),
            kind: ToolKind::Write,
            description: format!("Create a test suite (runs several scenarios together). {SUITE_SHAPE}"),
            parameters: object_schema(
                json!({ "suite": entity_prop(SUITE_SHAPE) }),
                &["suite"],
            ),
        },
        ToolSpec {
            name: "update_suite".into(),
            kind: ToolKind::Write,
            description: format!(
                "Edit an existing test suite (patch has JSON Merge Patch semantics; arrays such as memberIds are replaced wholesale). \
{SUITE_SHAPE}"
            ),
            parameters: object_schema(
                json!({
                    "suiteId": string_prop("suite id (from list_scenarios)"),
                    "patch": entity_prop("fields to override, e.g. {\"memberIds\":[\"sc-1\",\"sc-2\"],\"runMode\":\"parallel\"}"),
                }),
                &["suiteId", "patch"],
            ),
        },
        ToolSpec {
            name: "create_data_set".into(),
            kind: ToolKind::Write,
            description: format!("Create a CSV data-driven data set. {DATASET_SHAPE}"),
            parameters: object_schema(
                json!({ "dataSet": entity_prop(DATASET_SHAPE) }),
                &["dataSet"],
            ),
        },
        ToolSpec {
            name: "update_data_set".into(),
            kind: ToolKind::Write,
            description: "Edit an existing CSV data set (patch has JSON Merge Patch semantics; changing `csv` re-derives columns / rowCount automatically)."
                .into(),
            parameters: object_schema(
                json!({
                    "dataSetId": string_prop("data set id (from list_scenarios)"),
                    "patch": entity_prop("fields to override, e.g. {\"name\":\"users\",\"csv\":\"user,pass\\na,1\\nb,2\"}"),
                }),
                &["dataSetId", "patch"],
            ),
        },
        ToolSpec {
            name: "create_environment".into(),
            kind: ToolKind::Write,
            description: "Create an environment: `{{name}}` placeholders in URLs/headers/bodies/scripts resolve to its variables at run time. \
`variables` and `secrets` are objects of name -> string (quote numbers/booleans, e.g. \"8080\"); secret values are masked in the UI and never echoed back. \
This does not switch the active environment - tell the user to pick it in the environment selector if the run should default to it.".into(),
            parameters: object_schema(
                json!({
                    "name": string_prop("environment name, e.g. staging"),
                    "variables": {
                        "type": "object",
                        "description": "variable name -> string value, e.g. {\"baseUrl\":\"https://staging.example.com\"}",
                        "additionalProperties": { "type": "string" }
                    },
                    "secrets": {
                        "type": "object",
                        "description": "secret name -> string value (masked in the UI, never shown again)",
                        "additionalProperties": { "type": "string" }
                    }
                }),
                &["name"],
            ),
        },
        ToolSpec {
            name: "update_environment".into(),
            kind: ToolKind::Write,
            description: "Edit an existing environment (name, variables, secrets). `patch` has JSON Merge Patch semantics: only the entries given are touched, \
a `null` value deletes that variable/secret, unmentioned entries keep their current values. \
Example: {\"variables\":{\"baseUrl\":\"https://staging2.example.com\"}} or {\"secrets\":{\"legacyToken\":null}}. Values must be strings.".into(),
            parameters: object_schema(
                json!({
                    "environmentId": string_prop("environment id (from list_environments)"),
                    "patch": entity_prop("fields to override: name?, variables?, secrets?"),
                }),
                &["environmentId", "patch"],
            ),
        },
        ToolSpec {
            name: "delete_request".into(),
            kind: ToolKind::Write,
            description: "Delete an **HTTP** request and remove its node from the collection tree. \
Refused while any scenario step still references the request (update those scenarios first). Non-HTTP requests are read-only for the assistant. \
The change card can revert this deletion (restores the request and its tree node). Always confirm the exact target with the user first.".into(),
            parameters: object_schema(
                json!({ "requestId": string_prop("request id (from list_requests / get_request)") }),
                &["requestId"],
            ),
        },
        ToolSpec {
            name: "delete_scenario".into(),
            kind: ToolKind::Write,
            description: "Delete an automation scenario. Refused while a test suite still lists it as a member (update the suite first). \
Run reports stay untouched. The change card can revert this deletion.".into(),
            parameters: object_schema(
                json!({ "scenarioId": string_prop("scenario id (from list_scenarios)") }),
                &["scenarioId"],
            ),
        },
        ToolSpec {
            name: "delete_suite".into(),
            kind: ToolKind::Write,
            description: "Delete a test suite (its member scenarios are untouched). The change card can revert this deletion.".into(),
            parameters: object_schema(
                json!({ "suiteId": string_prop("suite id (from list_scenarios)") }),
                &["suiteId"],
            ),
        },
        ToolSpec {
            name: "delete_data_set".into(),
            kind: ToolKind::Write,
            description: "Delete a CSV data set. Refused while scenarios still enable data-driven mode with it (unbind them first). \
The change card can revert this deletion.".into(),
            parameters: object_schema(
                json!({ "dataSetId": string_prop("data set id (from list_scenarios)") }),
                &["dataSetId"],
            ),
        },
        // ─── data source connection registry (Agent mode writes) ───
        ToolSpec {
            name: "create_data_source".into(),
            kind: ToolKind::Write,
            description: "Create a data source from connection info (used by `db` actions and db/redis assertions). \
`kind` is mysql / postgres / sqlite / redis and `url` must start with the matching scheme (mysql://, postgres:// or postgresql://, sqlite:, redis://); \
`username` / `password` are optional (they may also be inside the url). Prefer `{{env:VAR}}` or `${VAR}` references over plain-text secrets. \
Read-only protection and enabled both default to true; advanced pool / timeout settings are managed in the interface module. \
Credentials are never echoed back in the result or the change card. Use test_data_source afterwards to verify the connection.".into(),
            parameters: object_schema(
                json!({
                    "name": string_prop("display name, e.g. staging-mysql"),
                    "kind": string_prop("mysql | postgres | sqlite | redis (default mysql)"),
                    "url": string_prop("connection string, e.g. mysql://user:pass@host:3306/db"),
                    "username": string_prop("optional username (merged into the url when it has no userinfo)"),
                    "password": string_prop("optional password; prefer {{env:VAR}} or ${VAR} references"),
                    "readonly": { "type": "boolean", "description": "read-only guard, default true (only read-only SQL / Redis commands)" },
                    "enabled": { "type": "boolean", "description": "default true (a disabled source takes part in no query)" },
                }),
                &["name", "url"],
            ),
        },
        ToolSpec {
            name: "update_data_source".into(),
            kind: ToolKind::Write,
            description: "Edit an existing data source (name, kind, url, username, password, readonly, enabled). \
`patch` has JSON Merge Patch semantics: only the given fields change, `null` clears an optional credential; an omitted `password` keeps the stored one. \
The id must come from list_data_sources. Credentials are never echoed back.".into(),
            parameters: object_schema(
                json!({
                    "dataSourceId": string_prop("data source id (from list_data_sources)"),
                    "patch": entity_prop("fields to override, e.g. {\"password\":\"{{env:DB_PASS}}\"} or {\"enabled\":false}"),
                }),
                &["dataSourceId", "patch"],
            ),
        },
        ToolSpec {
            name: "delete_data_source".into(),
            kind: ToolKind::Write,
            description: "Delete a data source and release its connections. Refused while a request's `db` action still references its id (update those actions first). \
The change card can revert this deletion (restores the full stored config). Always confirm the exact target with the user first.".into(),
            parameters: object_schema(
                json!({ "dataSourceId": string_prop("data source id (from list_data_sources)") }),
                &["dataSourceId"],
            ),
        },
        // ─── execute (confirm each time) ───
        ToolSpec {
            name: "run_request".into(),
            kind: ToolKind::Execute,
            description: "Actually send an existing **HTTP** request (goes through the engine for variable interpolation, pre/post actions and assertions)\
and returns status code, duration, response body summary and assertion results. Only http requests can be run: other protocols are not open to the assistant yet.".into(),
            parameters: object_schema(
                json!({
                    "requestId": string_prop("request id"),
                    "environmentId": string_prop("environment id (optional; defaults to the active environment)"),
                }),
                &["requestId"],
            ),
        },
        ToolSpec {
            name: "run_scenario".into(),
            kind: ToolKind::Execute,
            description: "Run one automation scenario and return step results and the pass rate. \
`environmentId` overrides the scenario's own environment for this run. \
When the scenario is data-driven (`useDataSet` + `dataSetId`) every CSV row is executed like the Automation module does \
(row variables override the environment, `iterations` repeats per row, `onError` decides stop / continue / next-loop); \
the result then reports passed/failed rows and which row numbers failed. At most 50 row runs are allowed per call \
(rows x iterations); a larger run is rejected - ask the user to lower `iterations` or run it in the Automation module.".into(),
            parameters: object_schema(
                json!({
                    "scenarioId": string_prop("scenario id"),
                    "environmentId": string_prop("environment id to override the scenario environment (optional)"),
                }),
                &["scenarioId"],
            ),
        },
        ToolSpec {
            name: "run_suite".into(),
            kind: ToolKind::Execute,
            description: "Run a test suite: its member scenarios are executed in `memberIds` order and the per-scenario results are \
aggregated into one pass/fail summary. `environmentId` overrides the suite environment; otherwise the suite's own envId applies \
(falling back to each scenario's environment when the suite has none).".into(),
            parameters: object_schema(
                json!({
                    "suiteId": string_prop("suite id (from list_scenarios)"),
                    "environmentId": string_prop("environment id to override the suite environment (optional)"),
                }),
                &["suiteId"],
            ),
        },
        ToolSpec {
            name: "run_load_test".into(),
            kind: ToolKind::Execute,
            description: "Start a load test against an HTTP request (it generates real load and requires user confirmation first). \
Returns average/P95/P99 latency, RPS, error rate and the threshold results. \
Three executors (`executor`, default `constant-vus`): \
- `constant-vus`: `vus` + `durationSec` (+ optional `rampUpSec`); \
- `ramping-vus`: `startVus`, optional `maxVus`, `stages: [{target, durationSec, ramp? gradual|instant|jmeter, rampUpSec?}]` \
  (each stage ramps to its target then holds; total stage duration must stay within the cap); \
- `constant-arrival-rate`: `rate` (requests per second) + `durationSec` (+ `rampUpSec`, `vus` = pre-allocated VU pool). \
Caps enforced by the product: every VU count / stage target is clamped to 0-100, `rate` to 1-500, `durationSec` to 1-120 \
(a schedule whose total exceeds 120s is rejected). The result reports `applied` and `clamped` when values were reduced - say so when reporting back.".into(),
            // Compact schema: the executor list and the caps are already spelled out in the description, so the
            // per-property descriptions only carry what is executor-specific. The verbose oneOf/items blocks for
            // `stages` and `thresholds` were ~1k characters of JSON the model never needed: validation normalizes both.
            parameters: object_schema(
                json!({
                    "requestId": string_prop("request id under load test"),
                    "environmentId": string_prop("environment id (optional; defaults to the active environment)"),
                    "executor": {
                        "type": "string",
                        "description": "constant-vus (default) / ramping-vus / constant-arrival-rate",
                        "enum": ["constant-vus", "ramping-vus", "constant-arrival-rate"],
                    },
                    "vus": number_prop("constant-vus: virtual users; constant-arrival-rate: pre-allocated VU pool (0-100)"),
                    "durationSec": number_prop("duration in seconds (1-120)"),
                    "rampUpSec": number_prop("optional ramp-up seconds"),
                    "rate": number_prop("constant-arrival-rate: requests per second (1-500)"),
                    "startVus": number_prop("ramping-vus: starting VUs (default 0)"),
                    "maxVus": number_prop("ramping-vus: VU cap; omit or 0 = none (max 100)"),
                    "stages": {
                        "type": "array",
                        "description": "ramping-vus: [{target, durationSec, ramp?: gradual|instant|jmeter, rampUpSec?}] - each stage ramps to target then holds; total <= 120s",
                    },
                    "thresholds": {
                        "type": "array",
                        "description": "optional pass/fail gates: expression strings (e.g. \"http_req_duration: p(95) < 500\", \"http_req_failed: rate < 0.01\") or objects {metric,op,value}; metric: p50/p90/p95/p99/avg/min/max/med (ms), errorRate (0-1), requests; op: lt/lte/gt/gte",
                    },
                }),
                &["requestId"],
            ),
        },
        ToolSpec {
            name: "test_data_source".into(),
            kind: ToolKind::Execute,
            description: "Test connectivity of an existing data source (opens a real connection, needs user confirmation each time). \
Returns ok, latency, server version/detail or the failure reason. No credentials are echoed back.".into(),
            parameters: object_schema(
                json!({ "dataSourceId": string_prop("data source id (from list_data_sources)") }),
                &["dataSourceId"],
            ),
        },
        // ─── plan (Plan mode only) ───
        ToolSpec {
            name: "present_plan".into(),
            kind: ToolKind::Plan,
            description: "Submit an implementation plan for user confirmation (the only Plan mode output).\
Investigate first, then call it; the plan can be revised repeatedly, each call overwrites the previous version.\
Titles and steps must be concrete (which requests/scenarios, what changes, how to verify); no fluff.\
After submitting, wait for the user to click 'start implementation' and do not start changing data on your own.".into(),
            parameters: object_schema(
                json!({
                    "title": string_prop("plan title, e.g. \"add automation scenarios for the login request\""),
                    "summary": string_prop("overall description (optional, 1-2 sentences)"),
                    "steps": {
                        "type": "array",
                        "description": "implementation steps (in execution order, 1-30 steps)",
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": string_prop("what this step does"),
                                "detail": string_prop("additional notes (optional): affected objects and key parameters"),
                            },
                            "required": ["title"],
                            "additionalProperties": false,
                        },
                    },
                    "notes": {
                        "type": "array",
                        "description": "risks and caveats (optional)",
                        "items": { "type": "string" },
                    },
                }),
                &["title", "steps"],
            ),
        },
    ]
}

/// Look up a tool's tier by name.
pub fn kind_of(name: &str) -> Option<ToolKind> {
    all_tools()
        .into_iter()
        .find(|t| t.name == name)
        .map(|t| t.kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The single pre-request action list field names and the "built-in interpolation node" semantics must appear in the shape hint -
    /// the AI can only write from the prompt, and one omission prevents it from expressing "create data pre-interpolation" or "sign post-interpolation".
    #[test]
    fn request_shape_documents_single_list_with_interpolate_node() {
        let shape = request_shape();
        for token in [
            "preActions",
            "postActions",
            "prereqScript",
            "\"interpolate\"",
            "pre-interpolation",
            "post-interpolation",
        ] {
            assert!(
                shape.contains(token),
                "request shape hint is missing `{token}`: the AI will not be able to write that field"
            );
        }
    }

    /// Database action fields must be **written in full**: when only `{type,datasource,sql}` is mentioned, the model drops
    /// the whole command/args/target/extract_var/columns/retry block (one of the measured root causes of field loss).
    #[test]
    fn action_shape_documents_full_db_action_and_library_ref() {
        for token in [
            "datasource",
            "sql",
            "command",
            "args",
            "target",
            "extract_var",
            "columns",
            "row",
            "retry",
            "ref",
            "library_id",
            "script",
        ] {
            assert!(
                ACTION_SHAPE.contains(token),
                "action shape hint is missing `{token}`: the AI will drop that field when editing a database action"
            );
        }
        // the request shape hint must also expose the action shape (both must come from one source, no duplicate copies)
        assert!(request_shape().contains(ACTION_SHAPE));
        // the library item shape and the action list index notes must be readable as well
        assert!(ACTION_TEMPLATE_SHAPE.contains("cannot be the built-in interpolation node"));
        assert!(ACTION_LIST_SHAPE.contains("starts at 0"));
    }

    /// Non-HTTP protocol fields must be documented in the shape hint: with only "protocol and url are needed",
    /// the model can only guess field names when editing gRPC / WS / SSE / TCP / UDP / GraphQL requests.
    /// The assistant only supports HTTP: the request shape must say so and must not advertise the other protocols'
    /// field shapes any more (doing so produced requests the assistant could neither validate nor execute).
    #[test]
    fn request_shape_is_http_only() {
        let shape = request_shape();
        assert!(shape.contains("always http"), "{shape}");
        assert!(shape.contains("only supports HTTP requests"), "{shape}");
        for token in [
            "one of http/",
            "closeAfter",
            "server_streaming",
            "maxEvents",
            "operationName",
            "grpc: service",
            "websocket: headers",
        ] {
            assert!(
                !shape.to_ascii_lowercase().contains(token),
                "request shape must not advertise the `{token}` protocol fields: {shape}"
            );
        }
        assert!(shape.contains("never emit"), "{shape}");
        // HTTP-only extras stay documented
        for token in ["responses", "cookies", "bodyByMode"] {
            assert!(shape.contains(token), "{shape}");
        }
    }

    /// Every tool description that touches protocols must tell the model that non-HTTP requests are read-only / not runnable.
    #[test]
    fn tool_descriptions_state_the_http_only_limit() {
        let all = all_tools();
        let desc = |name: &str| {
            all.iter()
                .find(|t| t.name == name)
                .map(|t| t.description.clone())
                .unwrap_or_default()
        };
        assert!(desc("list_requests").contains("runnable: false"));
        assert!(desc("get_request").contains("runnable: false"));
        assert!(desc("run_request").contains("Only http requests can be run"));
        assert!(SCENARIO_SHAPE.contains("**HTTP** request"));
    }

    /// The scenario shape must cover step-level details (otherwise the model cannot write "skip a step" or "extract by header").
    #[test]
    fn scenario_shape_documents_step_details() {
        for token in [
            "disabled",
            "folderId",
            "extractType",
            "jmespath",
            "elseChildren",
            "varKey",
            "onError",
        ] {
            assert!(
                SCENARIO_SHAPE.contains(token),
                "scenario shape is missing `{token}`"
            );
        }
    }

    /// The action-level tools must exist and be visible: this is the only reliable way to "change the SQL of one database action".
    #[test]
    fn action_level_tools_are_registered() {
        for name in [
            "edit_action",
            "list_action_templates",
            "save_action_template",
            "delete_action_template",
            "list_data_sources",
        ] {
            assert!(kind_of(name).is_some(), "missing tool {name}");
        }
        // The four action operations share one tool: a quarter of the schema text for the same capability.
        for gone in [
            "update_action",
            "insert_action",
            "delete_action",
            "move_action",
        ] {
            assert!(
                kind_of(gone).is_none(),
                "{gone} should be folded into edit_action"
            );
        }
        let edit = all_tools()
            .into_iter()
            .find(|t| t.name == "edit_action")
            .expect("edit_action must exist");
        let required: Vec<&str> = edit.parameters["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(required, vec!["requestId", "list", "op"]);
        // Every operation must be discoverable from the description, otherwise the model guesses parameter names.
        for token in [
            "\"update\"",
            "\"insert\"",
            "\"delete\"",
            "\"move\"",
            "patch",
            "action",
            "to",
        ] {
            assert!(
                edit.description.contains(token),
                "edit_action description is missing {token}"
            );
        }
    }

    #[test]
    fn every_tool_has_unique_name_and_object_schema() {
        let tools = all_tools();
        let mut names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        let total = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), total, "tool names must be unique");
        for t in &tools {
            assert_eq!(
                t.parameters["type"], "object",
                "{} parameters should be object",
                t.name
            );
        }
    }

    #[test]
    fn catalog_matches_kind_constants() {
        for name in READ_TOOLS {
            assert_eq!(kind_of(name), Some(ToolKind::Read), "{name}");
        }
        for name in WRITE_TOOLS {
            assert_eq!(kind_of(name), Some(ToolKind::Write), "{name}");
        }
        for name in EXECUTE_TOOLS {
            assert_eq!(kind_of(name), Some(ToolKind::Execute), "{name}");
        }
        for name in PLAN_TOOLS {
            assert_eq!(kind_of(name), Some(ToolKind::Plan), "{name}");
        }
        assert_eq!(
            READ_TOOLS.len() + WRITE_TOOLS.len() + EXECUTE_TOOLS.len() + PLAN_TOOLS.len(),
            all_tools().len(),
            "every tool must belong to exactly one tier"
        );
    }

    /// The connection registry is writable from Agent mode: the user can paste connection info and have it registered.
    #[test]
    fn data_source_tools_are_registered_and_self_describing() {
        for name in [
            "create_data_source",
            "update_data_source",
            "delete_data_source",
        ] {
            assert_eq!(kind_of(name), Some(ToolKind::Write), "{name}");
        }
        // A real connection is opened, so it belongs to the confirmation-required tier.
        assert_eq!(kind_of("test_data_source"), Some(ToolKind::Execute));
        let create = all_tools()
            .into_iter()
            .find(|t| t.name == "create_data_source")
            .expect("create_data_source must exist");
        let required = create.parameters["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(required, vec!["name", "url"]);
        for token in [
            "mysql://",
            "postgres://",
            "sqlite:",
            "redis://",
            "{{env:VAR}}",
            "test_data_source",
        ] {
            assert!(
                create.description.contains(token),
                "create description is missing {token}"
            );
        }
    }

    #[test]
    fn plan_tool_is_only_visible_in_plan_mode() {
        use crate::mode::AiMode;
        let plan_tool = all_tools()
            .into_iter()
            .find(|t| t.name == "present_plan")
            .expect("present_plan must exist");
        assert!(AiMode::Plan.allows(plan_tool.kind));
        assert!(
            !AiMode::Agent.allows(plan_tool.kind),
            "Agent mode should no longer plan"
        );
        assert!(!AiMode::Ask.allows(plan_tool.kind));
    }

    #[test]
    fn required_params_are_declared() {
        let tools = all_tools();
        let get = tools.iter().find(|t| t.name == "get_request").unwrap();
        assert_eq!(get.parameters["required"][0], "requestId");
        let run = tools.iter().find(|t| t.name == "run_load_test").unwrap();
        let required = run.parameters["required"].as_array().unwrap();
        assert_eq!(
            required
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["requestId"],
            "executor-specific parameters are optional; only the request is always required"
        );
    }

    /// The follow-up tools for suites / data sets and the load-test contract must stay discoverable and honest:
    /// the schema must describe the caps and threshold shapes the host actually honors.
    #[test]
    fn suite_and_dataset_follow_up_tools_and_load_contract() {
        for name in ["update_suite", "update_data_set", "run_suite"] {
            assert!(kind_of(name).is_some(), "missing tool {name}");
        }
        assert_eq!(kind_of("run_suite"), Some(ToolKind::Execute));

        let tools = all_tools();
        let load = tools.iter().find(|t| t.name == "run_load_test").unwrap();
        let desc = &load.description;
        assert!(
            desc.contains("clamped"),
            "must state the vus/duration caps: {desc}"
        );
        // Thresholds are documented in prose (the compact schema has no oneOf block any more): both shapes the host
        // accepts must still be spelled out, or the model only ever sends one of them.
        let threshold_desc = load.parameters["properties"]["thresholds"]["description"]
            .as_str()
            .expect("thresholds description");
        assert!(
            threshold_desc.contains("expression strings"),
            "{threshold_desc}"
        );
        assert!(
            threshold_desc.contains("{metric,op,value}"),
            "{threshold_desc}"
        );
        assert!(threshold_desc.contains("p95"), "{threshold_desc}");

        let list = tools.iter().find(|t| t.name == "list_scenarios").unwrap();
        assert!(
            list.description.contains("data sets"),
            "list_scenarios must expose data sets so ids can be discovered"
        );
        let run_scenario = tools.iter().find(|t| t.name == "run_scenario").unwrap();
        assert!(
            run_scenario.description.contains("every CSV row"),
            "run_scenario must state that data-driven rows are executed: {}",
            run_scenario.description
        );
    }

    #[test]
    fn delete_tools_and_load_executors_are_exposed() {
        for name in [
            "delete_request",
            "delete_scenario",
            "delete_suite",
            "delete_data_set",
        ] {
            assert_eq!(kind_of(name), Some(ToolKind::Write), "missing {name}");
        }
        let tools = all_tools();
        let load = tools.iter().find(|t| t.name == "run_load_test").unwrap();
        let executors = load.parameters["properties"]["executor"]["enum"]
            .as_array()
            .expect("executor enum");
        for name in ["constant-vus", "ramping-vus", "constant-arrival-rate"] {
            assert!(
                executors.iter().any(|v| v.as_str() == Some(name)),
                "runner must advertise {name}"
            );
        }
        assert!(load.parameters["properties"]["stages"].is_object());
        assert!(load.description.contains("120s"));
    }

    #[test]
    fn unknown_tool_has_no_kind() {
        assert_eq!(kind_of("teleport"), None);
    }
}
