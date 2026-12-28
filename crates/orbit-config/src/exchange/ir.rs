//! Unified import/export intermediate representation (IR) - protocol-agnostic
//!
//! Every importer only does "source text -> ApiSpec"; exporters and the two use cases are derived by the framework:
//! - [`From<ApiSpec> for TestPlan`]: scenario import (all protocols)
//! - [`From<ApiSpec> for ImportParseResult`]: endpoint import (HTTP display model)
//!
//! Design notes:
//! - the request carrier reuses [`RequestSpec`] directly (Orbit domain model, protocol-agnostic)
//! - `extensions` passes through unmodeled content, so imports lose no data and exports can rebuild it

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;

use super::endpoint::{ImportParseResult, ImportedEndpoint, ImportedResponse, ImportedSchema};
use crate::model::action::{merge_pre_actions, RequestAction};
use crate::model::check::{Check, CheckKind};
use crate::model::plan::{Executor, Scenario, TestPlan};
use crate::model::request::RequestSpec;
use crate::model::step::Step;

/// Extension key used inside `EndpointSpec.extensions` to preserve the complete, lossless
/// source request definition (for Orbit-produced documents and re-imports).
pub const ORBIT_REQUEST_EXTENSION: &str = "orbit_request";
/// Document-level extension key written by Orbit exporters (variables, global variables, ...).
pub const ORBIT_EXPORT_EXTENSION: &str = "x-orbit-export";
/// Operation/item-level extension key written by Orbit exporters (complete request definition).
pub const ORBIT_REQUEST_DOC_EXTENSION: &str = "x-orbit-request";
/// Internal extension key for mock interface definitions attached to an endpoint.
pub const ORBIT_MOCKS_EXTENSION: &str = "orbit_mocks";
/// Operation/item-level extension key written by Orbit exporters (mock interface definitions).
pub const ORBIT_MOCKS_DOC_EXTENSION: &str = "x-orbit-mocks";
/// Version of the Orbit roundtrip extension payload.
pub const ORBIT_EXPORT_VERSION: u32 = 1;

/// A diagnostic issue found while checking an endpoint for export.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportIssue {
    /// `"error"` or `"warning"`.
    pub severity: String,
    /// Machine-readable issue code; the frontend localizes it.
    pub code: String,
    /// Extra context for the message (path, method, protocol, ...).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

impl ExportIssue {
    pub fn error(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            severity: "error".into(),
            code: code.into(),
            detail: detail.into(),
        }
    }

    pub fn warning(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            severity: "warning".into(),
            code: code.into(),
            detail: detail.into(),
        }
    }
}

/// Environment definition carried across export/import (variables + secrets, matched by name).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub variables: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub secrets: HashMap<String, String>,
}

/// Unified import/export intermediate representation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub variables: HashMap<String, String>,
    /// Workspace-level global variables (Orbit export roundtrip).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub global_variables: HashMap<String, String>,
    /// Workspace-level environments (Orbit export roundtrip).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub environments: Vec<EnvironmentSpec>,
    #[serde(default)]
    pub endpoints: Vec<EndpointSpec>,
    /// Data models (openapi schema / proto message, etc.)
    #[serde(default)]
    pub models: Vec<ModelSpec>,
    /// Global auth (HTTP semantics only)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthSpec>,
    /// Executor hint for scenario import (carried by k6/jmeter; defaults to sequential)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<Executor>,
    /// Source document pass-through (L3: unstructured standard fields preserved as-is, roundtrip loses no data)
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub raw: Map<String, Value>,
    /// Unmodeled format-specific content (pass-through fallback)
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub extensions: Map<String, Value>,
}

impl ApiSpec {
    pub fn new(name: impl Into<String>) -> Self {
        ApiSpec {
            name: name.into(),
            description: None,
            variables: HashMap::new(),
            global_variables: HashMap::new(),
            environments: Vec::new(),
            endpoints: Vec::new(),
            models: Vec::new(),
            auth: None,
            executor: None,
            raw: Map::new(),
            extensions: Map::new(),
        }
    }
}

/// Endpoint (protocol-agnostic)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointSpec {
    pub name: String,
    /// Nested directory (Postman folder hierarchy; OpenAPI tags)
    #[serde(default)]
    pub group: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Protocol-agnostic request carrier (reuses the Orbit domain model)
    pub request: RequestSpec,
    /// Auth type hint (HTTP display semantics only; no real credentials injected)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthSpec>,
    /// Request body content-type (for HTTP display; inferred from headers by default)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Name of the data model associated with the request body (for HTTP display)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_ref: Option<String>,
    /// query params (for HTTP display; appended to the url during scenario import)
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub query_params: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_script: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_script: Option<String>,
    /// **Backward-compatible read-only field (deprecated, no longer written)**: the previous version's "pre-interpolation actions" list.
    ///
    /// When converted to [`Step`] it is merged into `pre_actions` **before the built-in interpolation node** (see
    /// [`merge_pre_actions`]), ensuring the import/export roundtrip loses no semantics.
    #[serde(default, skip_serializing)]
    pub pre_resolve_actions: Vec<RequestAction>,
    /// Pre-actions list (JS scripts / database queries / built-in interpolation node; order is execution order)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_actions: Vec<RequestAction>,
    /// Post-actions list (internal roundtrip fidelity)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_actions: Vec<RequestAction>,
    /// Assertions (used during scenario import; a status check is auto-generated by default)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<Check>,
    /// Pre-request wait (milliseconds; JMeter Timer semantics)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    #[serde(default)]
    pub disabled: bool,
    /// Response definition (for HTTP display)
    #[serde(default)]
    pub responses: Vec<ResponseSpec>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub extensions: Map<String, Value>,
}

impl EndpointSpec {
    pub fn new(name: impl Into<String>, request: RequestSpec) -> Self {
        EndpointSpec {
            name: name.into(),
            group: Vec::new(),
            description: None,
            request,
            auth: None,
            content_type: None,
            model_ref: None,
            query_params: HashMap::new(),
            pre_script: None,
            post_script: None,
            pre_resolve_actions: Vec::new(),
            pre_actions: Vec::new(),
            post_actions: Vec::new(),
            checks: Vec::new(),
            wait_ms: None,
            disabled: false,
            responses: Vec::new(),
            extensions: Map::new(),
        }
    }

    /// Request url (HTTP variant; empty for other protocols)
    pub fn url_of(&self) -> String {
        match &self.request {
            RequestSpec::Http(h) => h.url.clone(),
            _ => String::new(),
        }
    }
}

/// Auth type hint (import expresses only the type, no real credentials)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthSpec {
    Bearer,
    Basic,
    ApiKey { name: String, location: String },
    OAuth2,
}

impl From<&AuthSpec> for (String, String, String) {
    /// Flattened to (auth_type, auth_key_name, auth_add_to)
    fn from(a: &AuthSpec) -> Self {
        match a {
            AuthSpec::Bearer => ("bearer".into(), String::new(), String::new()),
            AuthSpec::Basic => ("basic".into(), String::new(), String::new()),
            AuthSpec::ApiKey { name, location } => {
                ("apikey".into(), name.clone(), location.clone())
            }
            AuthSpec::OAuth2 => ("oauth2".into(), String::new(), String::new()),
        }
    }
}

/// Response definition (status code range supported, e.g. "2XX" -> status 0 + name preserved as-is)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseSpec {
    pub status: u16,
    pub name: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
}

/// Data model (named schema)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSpec {
    pub name: String,
    pub schema: Value,
}

// ─── Derivation: scenario import (all protocols) ───────────────────────────────

impl From<ApiSpec> for TestPlan {
    fn from(spec: ApiSpec) -> Self {
        let mut steps = Vec::new();
        for ep in spec.endpoints {
            // pre-request wait (JMeter Timer semantics)
            if let Some(ms) = ep.wait_ms {
                if ms > 0 {
                    steps.push(Step::Wait {
                        name: "wait".to_string(),
                        duration: format!("{}ms", ms),
                        disabled: false,
                    });
                }
            }
            steps.push(endpoint_to_step(ep));
        }
        let executor = spec
            .executor
            .unwrap_or(Executor::Sequential { iterations: 1 });
        TestPlan {
            name: spec.name.clone(),
            environments: Vec::new(),
            variables: {
                let mut vars = spec.global_variables;
                vars.extend(spec.variables);
                vars
            },
            datasources: Vec::new(),
            thresholds: Vec::new(),
            scenarios: vec![Scenario {
                name: format!("{} - Imported", spec.name),
                executor,
                steps,
                on_error: Default::default(),
            }],
        }
    }
}

fn endpoint_to_step(ep: EndpointSpec) -> Step {
    let name = if ep.group.is_empty() {
        ep.name.clone()
    } else {
        format!("{}/{}", ep.group.join("/"), ep.name)
    };
    let status_value = match method_of(&ep.request) {
        Some("POST") | Some("PUT") => 201,
        _ => 200,
    };
    let mut request = ep.request;
    // append query params to url (HTTP; ignored for non-HTTP)
    if let RequestSpec::Http(h) = &mut request {
        if !ep.query_params.is_empty() && !h.url.contains('?') {
            let qs = ep
                .query_params
                .iter()
                .map(|(k, v)| format!("{}={}", k, v))
                .collect::<Vec<_>>()
                .join("&");
            h.url = format!("{}?{}", h.url, qs);
        }
    }
    // assertions: use importer-specified ones (k6 check), otherwise auto-generate a status check
    let checks = if ep.checks.is_empty() {
        vec![Check {
            kind: CheckKind::Status {
                value: status_value,
            },
            meta: None,
        }]
    } else {
        ep.checks
    };
    Step::Request {
        name,
        request,
        protocol: None,
        protocol_id: None,
        checks,
        extract: Vec::new(),
        pre_script: ep.pre_script,
        post_script: ep.post_script,
        // the previous version's "pre-interpolation actions" are merged into the single list (before the anchor); the compat field is no longer passed through
        pre_resolve_actions: Vec::new(),
        pre_resolve_script: None,
        pre_actions: merge_pre_actions(&ep.pre_actions, None, &ep.pre_resolve_actions, None),
        post_actions: ep.post_actions,
        tags: ep.group,
        disabled: ep.disabled,
    }
}

/// Extract the request method (HTTP variant; None for other protocols)
pub(crate) fn method_of(request: &RequestSpec) -> Option<&str> {
    match request {
        RequestSpec::Http(h) => Some(h.method.as_str()),
        _ => None,
    }
}

// ─── Derivation: endpoint import (HTTP display model) ─────────────────────────

impl From<ApiSpec> for ImportParseResult {
    fn from(spec: ApiSpec) -> Self {
        let global_auth = spec.auth.clone();
        let variables = spec.variables.clone();
        let global_variables = spec.global_variables.clone();
        let environments = spec.environments.clone();
        let endpoints = spec
            .endpoints
            .into_iter()
            .filter_map(|ep| endpoint_to_imported(ep, global_auth.as_ref()))
            .collect();
        let schemas = spec
            .models
            .into_iter()
            .map(|m| ImportedSchema {
                name: m.name,
                schema_json: m.schema,
            })
            .collect();
        ImportParseResult {
            endpoints,
            schemas,
            variables,
            global_variables,
            environments,
        }
    }
}

fn endpoint_to_imported(
    ep: EndpointSpec,
    global_auth: Option<&AuthSpec>,
) -> Option<ImportedEndpoint> {
    // the current frontend display model is HTTP-only; non-HTTP endpoints are skipped (multi-protocol import uses scenarios)
    let h = match &ep.request {
        RequestSpec::Http(h) => h.as_ref(),
        _ => return None,
    };
    // auth: endpoint level takes precedence, otherwise global (openapi global security)
    let auth = ep.auth.as_ref().or(global_auth);
    let (auth_type, auth_key_name, auth_add_to) = match auth {
        Some(a) => a.into(),
        None => ("none".into(), String::new(), String::new()),
    };
    let content_type = ep
        .content_type
        .clone()
        .or_else(|| {
            h.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map(|(_, v)| v.clone())
        })
        .unwrap_or_default();
    let responses = ep
        .responses
        .into_iter()
        .map(|r| ImportedResponse {
            status: r.status,
            name: r.name,
            body: r.body,
            schema: r.schema,
        })
        .collect();

    let definition = ep.extensions.get(ORBIT_REQUEST_EXTENSION).cloned();
    let mocks = ep
        .extensions
        .get(ORBIT_MOCKS_EXTENSION)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut imported = ImportedEndpoint {
        name: ep.name,
        method: h.method.clone(),
        url: h.url.clone(),
        headers: h.headers.clone(),
        query_params: ep.query_params,
        body: body_to_display(&h.body),
        content_type,
        group: ep.group.join("/"),
        summary: ep.description.unwrap_or_default(),
        model_ref: ep.model_ref.unwrap_or_default(),
        auth_type,
        auth_key_name,
        auth_add_to,
        responses,
        pre_script: ep.pre_script.unwrap_or_default(),
        post_script: ep.post_script.unwrap_or_default(),
        definition: definition.clone(),
        mocks,
    };
    // When the document carries Orbit's lossless request extension, restore the exact
    // request definition into the flat preview fields as well (scripts/body/headers/...).
    if let Some(def) = &definition {
        apply_definition_to_imported(&mut imported, def);
    }
    Some(imported)
}

/// Overlay the lossless Orbit request JSON onto the flat display model.
fn apply_definition_to_imported(imported: &mut ImportedEndpoint, def: &Value) {
    fn str_field<'a>(def: &'a Value, key: &str) -> Option<&'a str> {
        def.get(key).and_then(|v| v.as_str())
    }
    if let Some(name) = str_field(def, "name").filter(|s| !s.is_empty()) {
        imported.name = name.to_string();
    }
    if let Some(method) = str_field(def, "method") {
        imported.method = method.to_string();
    }
    if let Some(url) = str_field(def, "url") {
        imported.url = url.to_string();
    }
    if let Some(headers) = def.get("headers").and_then(|v| v.as_array()) {
        imported.headers = headers
            .iter()
            .filter(|h| h.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true))
            .filter_map(|h| {
                let key = h.get("key")?.as_str()?;
                if key.is_empty() {
                    return None;
                }
                let value = h.get("value").and_then(|v| v.as_str()).unwrap_or("");
                Some((key.to_string(), value.to_string()))
            })
            .collect();
    }
    if let Some(params) = def.get("queryParams").and_then(|v| v.as_array()) {
        imported.query_params = params
            .iter()
            .filter(|p| p.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true))
            .filter_map(|p| {
                let key = p.get("key")?.as_str()?;
                if key.is_empty() {
                    return None;
                }
                let value = p.get("value").and_then(|v| v.as_str()).unwrap_or("");
                Some((key.to_string(), value.to_string()))
            })
            .collect();
    }
    if let Some(body) = str_field(def, "body") {
        imported.body = body.to_string();
    }
    if let Some(ct) = str_field(def, "contentType") {
        imported.content_type = ct.to_string();
    }
    if let Some(pre) = str_field(def, "prereqScript") {
        imported.pre_script = pre.to_string();
    }
    if let Some(post) = str_field(def, "postreqScript") {
        imported.post_script = post.to_string();
    }
    if let Some(auth) = def.get("auth") {
        if let Some(t) = auth.get("type").and_then(|v| v.as_str()) {
            imported.auth_type = t.to_string();
        }
        imported.auth_key_name = auth
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        imported.auth_add_to = auth
            .get("addTo")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
    }
    if let Some(responses) = def.get("responses").and_then(|v| v.as_array()) {
        let parsed: Vec<ImportedResponse> = responses
            .iter()
            .filter_map(|r| {
                let status = r.get("status").and_then(|v| v.as_u64())? as u16;
                if status == 0 {
                    return None;
                }
                Some(ImportedResponse {
                    status,
                    name: r
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    body: r
                        .get("body")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    schema: r.get("schema").cloned().filter(|v| !v.is_null()),
                })
            })
            .collect();
        if !parsed.is_empty() {
            imported.responses = parsed;
        }
    }
}

/// Request body -> frontend display string (objects to pretty JSON; strings as-is)
pub(crate) fn body_to_display(body: &Option<serde_yaml::Value>) -> String {
    match body {
        None => String::new(),
        Some(serde_yaml::Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}
