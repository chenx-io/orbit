//! Bridge from AI tools -> execution engine (pure functions, no I/O).
//!
//! Responsibility: translate the domain model (`orbit_data::model`) into engine-executable forms --
//! the `PipelineSpec` arguments for a single request, and automation/load-test plan YAML.
//!
//! Two hard rules kept consistent with the frontend (aligned with `web/src/lib/resolve.ts` / `requestBody.ts`):
//! 1. **Pass variable placeholders through verbatim**: `{{var}}` / `{{$cat.method}}` are not substituted here,
//!    the engine interpolates them per request (`interpolate: true` or the top-level `variables` of the plan);
//! 2. Path/query parameters are **not URL-encoded when they contain a placeholder**; otherwise they are encoded per encodeURIComponent rules.

use std::collections::HashMap;

use orbit_data::model::{ApiRequest, BodyMode, HttpRequest, Scenario, ScenarioStep};
use serde_json::{json, Value};

// ─── URL / headers / body ───────────────────────────────

/// Whether it contains a variable placeholder (if so, do not encode; leave it to the engine to interpolate).
fn is_placeholder(s: &str) -> bool {
    s.contains("{{")
}

/// Equivalent to JS `encodeURIComponent` (keeps `A-Za-z0-9-_.!~*'()`).
pub fn encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn enc_if_needed(s: &str) -> String {
    if is_placeholder(s) {
        s.to_string()
    } else {
        encode_component(s)
    }
}

/// Assemble the final URL: `{pathParam}` substitution + appending of enabled query parameters (aligned with `buildRequestUrlRaw`).
pub fn resolve_request_url(req: &HttpRequest) -> String {
    let mut url = req.url.clone();
    for p in req
        .path_params
        .iter()
        .filter(|p| p.enabled && !p.key.is_empty())
    {
        if p.value.is_empty() {
            continue;
        }
        url = url.replace(&format!("{{{}}}", p.key), &enc_if_needed(&p.value));
    }
    let enabled: Vec<_> = req
        .query_params
        .iter()
        .filter(|p| p.enabled && !p.key.is_empty())
        .collect();
    if enabled.is_empty() {
        return url;
    }
    let qs = enabled
        .iter()
        .map(|p| format!("{}={}", enc_if_needed(&p.key), enc_if_needed(&p.value)))
        .collect::<Vec<_>>()
        .join("&");
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}{qs}")
}

/// Effective headers for an HTTP request, aligned with the frontend one-off send
/// (`lib/request.ts` `buildDefaultHeaders` + `buildAuthHeaders` and `lib/requestTemplate.ts` header merge):
/// defaults -> auth -> user headers (a later group overrides an earlier one on the same name), and
/// Content-Type derived from the body mode unless the user configured one explicitly.
pub fn resolve_request_headers(req: &HttpRequest) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    // Default headers (same values the frontend adds)
    out.insert("Accept".into(), "*/*".into());
    out.insert("User-Agent".into(), "Orbit/1.0".into());
    out.insert("Connection".into(), "keep-alive".into());
    out.insert("Cache-Control".into(), "no-cache".into());
    // Enabled cookies assemble into a Cookie header
    let cookie = req
        .cookies
        .iter()
        .filter(|c| c.enabled && !c.name.is_empty())
        .map(|c| format!("{}={}", c.name, c.value))
        .collect::<Vec<_>>()
        .join("; ");
    if !cookie.is_empty() {
        out.insert("Cookie".into(), cookie);
    }
    // Content-Type implied by the body mode (mirrors the engine's `finalize_body` / frontend `implicitContentType`)
    match req.body_mode {
        BodyMode::Json => {
            out.insert("Content-Type".into(), "application/json".into());
        }
        BodyMode::Xml => {
            out.insert("Content-Type".into(), "application/xml".into());
        }
        BodyMode::XWwwFormUrlencoded => {
            out.insert(
                "Content-Type".into(),
                "application/x-www-form-urlencoded".into(),
            );
        }
        BodyMode::Raw => {
            let ct = if req.content_type.trim().is_empty() {
                "text/plain".to_string()
            } else {
                req.content_type.clone()
            };
            out.insert("Content-Type".into(), ct);
        }
        // none / form-data (multipart boundary is assembled at send time) / binary: no static Content-Type
        _ => {}
    }
    // Auth headers from the Auth tab config (same rules as the frontend `buildAuthHeaders`)
    let auth = &req.auth;
    match auth.r#type.as_str() {
        "bearer" | "oauth2" => {
            if let Some(token) = auth.token.as_deref().filter(|t| !t.is_empty()) {
                out.insert("Authorization".into(), format!("Bearer {token}"));
            }
        }
        "basic" => {
            let user = auth.username.clone().unwrap_or_default();
            let pass = auth.password.clone().unwrap_or_default();
            if !user.is_empty() || !pass.is_empty() {
                out.insert(
                    "Authorization".into(),
                    format!("Basic {}", base64_encode(&format!("{user}:{pass}"))),
                );
            }
        }
        // The data model uses `apikey`; `api-key` is accepted as a legacy alias
        "apikey" | "api-key" => {
            let key = auth.key.clone().unwrap_or_default();
            let value = auth.value.clone().unwrap_or_default();
            if !key.is_empty() && auth.add_to.as_deref() != Some("query") {
                out.insert(key, value);
            }
        }
        _ => {}
    }
    // User-configured headers last: they win over defaults and auth headers, exactly like the one-off send
    for h in req.headers.iter().filter(|h| h.enabled && !h.key.is_empty()) {
        out.insert(h.key.clone(), h.value.clone());
    }
    out
}

/// Get the text actually sent according to the body mode (aligned with `getActiveBody`).
pub fn active_body(req: &HttpRequest) -> String {
    let mode_key = body_mode_key(req.body_mode);
    if let Some(by_mode) = &req.body_by_mode {
        if let Some(slot) = by_mode.get(mode_key) {
            return slot.clone();
        }
    }
    if req.body_mode == BodyMode::Json {
        return req.body.clone();
    }
    String::new()
}

/// Body mode -> key of `bodyByMode` (consistent with the frontend bodyMode values, kebab-case).
pub fn body_mode_key(mode: BodyMode) -> &'static str {
    match mode {
        BodyMode::None => "none",
        BodyMode::Json => "json",
        BodyMode::Xml => "xml",
        BodyMode::FormData => "form-data",
        BodyMode::XWwwFormUrlencoded => "x-www-form-urlencoded",
        BodyMode::Raw => "raw",
        BodyMode::Binary => "binary",
    }
}

/// Body bytes + an extra Content-Type to add (the boundary for form-data).
pub fn resolve_request_body(req: &HttpRequest) -> Result<(Vec<u8>, Option<String>), String> {
    match req.body_mode {
        BodyMode::None => Ok((Vec::new(), None)),
        BodyMode::Json | BodyMode::Xml | BodyMode::Raw => {
            Ok((active_body(req).into_bytes(), None))
        }
        BodyMode::XWwwFormUrlencoded => {
            let body = req
                .form_params
                .iter()
                .filter(|p| p.enabled && !p.key.is_empty())
                .map(|p| format!("{}={}", enc_if_needed(&p.key), enc_if_needed(&p.value)))
                .collect::<Vec<_>>()
                .join("&");
            Ok((body.into_bytes(), None))
        }
        BodyMode::FormData => {
            let params: Vec<crate::commands::proxy::FormParamEntry> = req
                .form_params
                .iter()
                .filter(|p| p.enabled && !p.key.is_empty())
                .map(|p| crate::commands::proxy::FormParamEntry {
                    key: p.key.clone(),
                    value: Some(p.value.clone()),
                    file_path: None,
                    file_type: None,
                    filename: None,
                })
                .collect();
            if params.is_empty() {
                return Err("form-data body has no enabled fields".into());
            }
            let (bytes, ct) = crate::commands::proxy::build_multipart_from_paths(&params)?;
            Ok((bytes, Some(ct)))
        }
        BodyMode::Binary => Err(
            "AI run does not yet support a binary (file upload) body; please send manually in the interface module".to_string(),
        ),
    }
}

fn base64_encode(s: &str) -> String {
    use base64::prelude::*;
    BASE64_STANDARD.encode(s.as_bytes())
}

// ─── Plan YAML construction ─────────────────────────────────────

/// Convert an HTTP request into the `request:` node of a plan YAML.
pub fn request_node(req: &HttpRequest) -> Value {
    let mut node = json!({
        "method": if req.method.trim().is_empty() { "GET" } else { &req.method },
        "url": resolve_request_url(req),
    });
    let headers = resolve_request_headers(req);
    if !headers.is_empty() {
        node["headers"] = serde_json::to_value(headers).unwrap_or(Value::Null);
    }
    let body = active_body(req);
    if !body.is_empty() {
        node["body"] = json!(body);
    }
    if let Some(f) = &req.request_format {
        node["request_format"] = json!(f);
    }
    if let Some(f) = &req.response_format {
        node["response_format"] = json!(f);
    }
    node
}

/// Scenario step -> YAML node; unsupported steps return `Err` (to avoid false negatives from silent skips).
pub fn step_node(
    step: &ScenarioStep,
    requests: &HashMap<String, ApiRequest>,
    library: &[orbit_config::ActionTemplate],
) -> Result<Option<Value>, String> {
    let (base_id, base_name, disabled) = match step {
        ScenarioStep::Request(s) => (&s.base.id, &s.base.name, s.base.disabled),
        ScenarioStep::Loop(s) => (&s.base.id, &s.base.name, s.base.disabled),
        ScenarioStep::Condition(s) => (&s.base.id, &s.base.name, s.base.disabled),
        ScenarioStep::Wait(s) => (&s.base.id, &s.base.name, s.base.disabled),
        ScenarioStep::Group(s) => (&s.base.id, &s.base.name, s.base.disabled),
        ScenarioStep::Setvar(s) => (&s.base.id, &s.base.name, s.base.disabled),
    };
    let _ = base_id; // id is only used for UI references; the plan YAML does not need it
    if disabled.unwrap_or(false) {
        return Ok(None);
    }
    let mut node = json!({ "name": base_name });

    match step {
        ScenarioStep::Request(s) => {
            let Some(request_id) = s.request_id.as_deref().filter(|r| !r.is_empty()) else {
                return Err(format!(
                    "Step \"{}\" is not bound to an endpoint",
                    base_name
                ));
            };
            let Some(req) = requests.get(request_id) else {
                return Err(format!(
                    "The endpoint {request_id} referenced by step \"{base_name}\" does not exist (deleted?)"
                ));
            };
            let ApiRequest::Http(http) = req else {
                return Err(format!(
                    "Step \"{base_name}\" uses a non-HTTP protocol ({}); the AI direct run only supports HTTP for now, please run this case in the Automation module.",
                    req.protocol()
                ));
            };
            node["type"] = json!("request");
            node["request"] = request_node(http);
            if let Some(script) = http
                .prereq_script
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                node["pre_script"] = json!(script);
            }
            if let Some(script) = http
                .postreq_script
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                node["post_script"] = json!(script);
            }
            // Pre/post action lists: isomorphic to the output of the frontend `yaml.ts`.
            // Pre is a **single ordered list** (including the built-in interpolation node `{type: interpolate}`):
            // The previous "pre-interpolation actions" field is merged before the anchor; when the action list is non-empty the engine prefers it
            // and ignores the same-named legacy single-script field (`normalize_actions`).
            // Script-library references are expanded here (self-contained plan), same as the frontend YAML builders
            let pre_actions = orbit_config::resolve_action_refs(
                &orbit_config::merge_pre_actions(
                    &http.pre_actions,
                    None,
                    &http.pre_resolve_actions,
                    None,
                ),
                library,
            );
            let post_actions = orbit_config::resolve_action_refs(&http.post_actions, library);
            for (field, actions) in [
                ("pre_actions", &pre_actions),
                ("post_actions", &post_actions),
            ] {
                let enabled: Vec<&orbit_config::RequestAction> =
                    actions.iter().filter(|a| a.is_enabled()).collect();
                if !enabled.is_empty() {
                    node[field] = serde_json::to_value(enabled).unwrap_or(Value::Null);
                }
            }
            if let (Some(var), Some(path)) = (
                s.extract_var.as_deref().filter(|v| !v.is_empty()),
                s.extract_path.as_deref().filter(|p| !p.is_empty()),
            ) {
                node["extract"] = json!([extract_node(var, s.extract_type.as_deref(), path)?]);
            }
        }
        ScenarioStep::Loop(s) => {
            let children = collect_children(&s.children, requests, library)?;
            node["type"] = json!("loop");
            node["count"] = json!(s.count.max(1));
            node["steps"] = Value::Array(children);
        }
        ScenarioStep::Condition(s) => {
            node["type"] = json!("condition");
            node["expression"] = json!(if s.expr.trim().is_empty() {
                "true"
            } else {
                &s.expr
            });
            node["then"] = Value::Array(collect_children(&s.children, requests, library)?);
            let else_children = collect_children(&s.else_children, requests, library)?;
            if !else_children.is_empty() {
                node["else"] = Value::Array(else_children);
            }
        }
        ScenarioStep::Wait(s) => {
            node["type"] = json!("wait");
            node["duration"] = json!(format_duration_ms(s.ms));
        }
        ScenarioStep::Group(s) => {
            node["type"] = json!("group");
            node["steps"] = Value::Array(collect_children(&s.children, requests, library)?);
        }
        ScenarioStep::Setvar(s) => {
            node["type"] = json!("setvar");
            node["key"] = json!(s.var_key.clone().unwrap_or_else(|| "var".into()));
            node["value"] = json!(s.var_value.clone().unwrap_or_default());
        }
    }
    Ok(Some(node))
}

fn collect_children(
    steps: &[ScenarioStep],
    requests: &HashMap<String, ApiRequest>,
    library: &[orbit_config::ActionTemplate],
) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    for s in steps {
        if let Some(node) = step_node(s, requests, library)? {
            out.push(node);
        }
    }
    Ok(out)
}

/// Build the engine's extraction node.
///
/// Note: the engine's `Extraction` is `{ name: <variable name>, #[flatten] source }`, while
/// the `header` / `cookie` sources also use the `name` field to hold the header name, which conflicts --
/// this source cannot be expressed under the current model, so we fail explicitly instead of producing a broken plan.
fn extract_node(var: &str, kind: Option<&str>, path: &str) -> Result<Value, String> {
    match kind.unwrap_or("jsonpath") {
        "jmespath" => Ok(json!({ "name": var, "from": "jmespath", "expression": path })),
        "regex" => Ok(json!({ "name": var, "from": "regex", "pattern": path, "group": 1 })),
        "header" | "cookie" => Err(format!(
            "The variable extraction source of the step is {kind:?}, which the plan model does not yet support (extraction name and variable name share a field); \
             please extract via pm.response.headers in the endpoint's post-response script."
        )),
        _ => Ok(json!({ "name": var, "from": "jsonpath", "path": path })),
    }
}

/// Milliseconds -> engine duration text (`1s` / `500ms`).
pub fn format_duration_ms(ms: u64) -> String {
    if ms >= 1000 && ms % 1000 == 0 {
        format!("{}s", ms / 1000)
    } else if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

/// Parse CSV text (RFC4180 subset: BOM, CRLF/CR, quoted fields, `""` escapes, commas / newlines inside quotes).
///
/// The first non-empty record is the header, blank trailing lines and all-blank data rows are dropped, empty header
/// cells fall back to `col{n}` — the same rules as `web/src/lib/csv.ts`, so a row run by the assistant covers exactly
/// the values the Automation module would inject.
pub fn parse_csv_rows(csv: &str) -> Result<(Vec<String>, Vec<Vec<String>>), String> {
    let src = csv.strip_prefix('\u{feff}').unwrap_or(csv);
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut saw_content = false;
    let mut chars = src.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        match ch {
            '"' if field.is_empty() => {
                in_quotes = true;
                saw_content = true;
            }
            ',' => {
                row.push(std::mem::take(&mut field));
                saw_content = true;
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                saw_content = true;
            }
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                saw_content = true;
            }
            other => {
                field.push(other);
                saw_content = true;
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    while rows
        .last()
        .is_some_and(|r| r.iter().all(|v| v.trim().is_empty()))
    {
        rows.pop();
    }
    if !saw_content || rows.is_empty() {
        return Err("the CSV is empty".into());
    }
    let columns: Vec<String> = rows[0]
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let t = c.trim();
            if t.is_empty() {
                format!("col{}", i + 1)
            } else {
                t.to_string()
            }
        })
        .collect();
    let data_rows: Vec<Vec<String>> = rows
        .iter()
        .skip(1)
        .filter(|r| r.iter().any(|v| !v.trim().is_empty()))
        .map(|r| {
            (0..columns.len())
                .map(|i| r.get(i).cloned().unwrap_or_default())
                .collect()
        })
        .collect();
    if data_rows.is_empty() {
        return Err("the CSV has a header row but no data rows".into());
    }
    Ok((columns, data_rows))
}

/// Map one CSV row onto the header columns (the variable dictionary injected for that row).
pub fn csv_row_vars(columns: &[String], row: &[String]) -> HashMap<String, String> {
    columns
        .iter()
        .enumerate()
        .map(|(i, c)| (c.clone(), row.get(i).cloned().unwrap_or_default()))
        .collect()
}

/// Build a sequential-execution plan YAML from a case (isomorphic to the frontend `buildScenarioYaml`).
pub fn build_scenario_plan_yaml(
    scenario: &Scenario,
    requests: &HashMap<String, ApiRequest>,
    extra_vars: &HashMap<String, String>,
    library: &[orbit_config::ActionTemplate],
) -> Result<String, String> {
    build_scenario_plan_yaml_with_iterations(
        scenario,
        requests,
        extra_vars,
        scenario.iterations.unwrap_or(1).max(1),
        library,
    )
}

/// Same as [`build_scenario_plan_yaml`], with the loop count supplied by the caller (data-driven runs execute one
/// row per plan and loop the row outside the engine, matching the Automation module).
pub fn build_scenario_plan_yaml_with_iterations(
    scenario: &Scenario,
    requests: &HashMap<String, ApiRequest>,
    extra_vars: &HashMap<String, String>,
    iterations: u32,
    library: &[orbit_config::ActionTemplate],
) -> Result<String, String> {
    let mut steps = Vec::new();
    for s in &scenario.steps {
        if let Some(node) = step_node(s, requests, library)? {
            steps.push(node);
        }
    }
    if steps.is_empty() {
        return Err("this case has no executable steps".into());
    }
    let mut plan = json!({
        "name": scenario.name,
        "scenarios": [{
            "name": scenario.name,
            "executor": { "type": "sequential", "iterations": iterations.max(1) },
            "on_error": match scenario.on_error.as_deref() { Some("continue") => "continue", _ => "stop" },
            "steps": steps,
        }]
    });
    if !extra_vars.is_empty() {
        plan["variables"] = serde_json::to_value(extra_vars).unwrap_or(Value::Null);
    }
    serde_yaml::to_string(&plan).map_err(|e| format!("Failed to generate case plan: {e}"))
}

/// Normalize the `thresholds` argument of `run_load_test` into engine expressions.
///
/// Accepted item shapes:
/// - a raw expression string in the engine syntax (`"http_req_duration: p(95) < 500"`), validated by the real parser;
/// - an object `{metric, op, value}` documented in the tool schema:
///   - `p50` / `p90` / `p95` / `p99` / `avg` / `min` / `max` / `med` → `http_req_duration: <agg> <op> <value>` (ms);
///   - `errorRate` → `http_req_failed: rate <op> <value>` (ratio 0-1);
///   - `requests` → `http_reqs: count <op> <value>`.
///
/// Every produced expression is parsed by [`orbit_engine::thresholds::ThresholdSet`], so a typo fails here with a readable
/// message instead of silently producing a gate that is never evaluated.
pub fn normalize_thresholds(value: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| "thresholds must be an array".to_string())?;
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let expr = match item {
            Value::String(s) => s.trim().to_string(),
            Value::Object(obj) => {
                let metric = obj
                    .get("metric")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "threshold object needs a `metric` string".to_string())?;
                let op_raw = obj
                    .get("op")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "threshold object needs an `op` string".to_string())?;
                let value = obj
                    .get("value")
                    .and_then(|v| v.as_f64())
                    .ok_or_else(|| "threshold object needs a numeric `value`".to_string())?;
                let op = match op_raw.trim() {
                    "lt" | "<" => "<",
                    "lte" | "<=" => "<=",
                    "gt" | ">" => ">",
                    "gte" | ">=" => ">=",
                    other => {
                        return Err(format!(
                            "unsupported threshold op `{other}` (use lt / lte / gt / gte)"
                        ))
                    }
                };
                let num = if (value - value.round()).abs() < f64::EPSILON {
                    format!("{}", value.round() as i64)
                } else {
                    format!("{value}")
                };
                let metric_expr = match metric.trim() {
                    "p50" => format!("http_req_duration: p(50) {op} {num}"),
                    "p90" => format!("http_req_duration: p(90) {op} {num}"),
                    "p95" => format!("http_req_duration: p(95) {op} {num}"),
                    "p99" => format!("http_req_duration: p(99) {op} {num}"),
                    other @ ("avg" | "min" | "max" | "med") => {
                        format!("http_req_duration: {other} {op} {num}")
                    }
                    "errorRate" | "error_rate" => format!("http_req_failed: rate {op} {num}"),
                    "requests" | "count" => format!("http_reqs: count {op} {num}"),
                    other => {
                        return Err(format!(
                            "unsupported threshold metric `{other}` (use p50/p90/p95/p99/avg/min/max/med/errorRate/requests, \
                             or pass a raw expression string)"
                        ))
                    }
                };
                metric_expr
            }
            _ => return Err("each threshold must be an expression string or an object".into()),
        };
        if expr.is_empty() {
            return Err("threshold expression must not be empty".into());
        }
        let mut set = orbit_engine::thresholds::ThresholdSet::new();
        set.parse_and_add(&expr)
            .map_err(|e| format!("invalid threshold `{expr}`: {e}"))?;
        out.push(expr);
    }
    Ok(out)
}

/// Executor model of an AI-run load test (already clamped to the product caps by [`normalize_load_model`]).
#[derive(Debug, Clone, PartialEq)]
pub enum LoadModel {
    ConstantVus {
        vus: u32,
        duration_secs: u64,
        ramp_up_secs: u64,
    },
    RampingVus {
        start_vus: u32,
        max_vus: u32,
        stages: Vec<LoadStage>,
    },
    ConstantArrivalRate {
        rate: u32,
        duration_secs: u64,
        ramp_up_secs: u64,
        pre_allocated_vus: u32,
    },
}

/// One ramping stage (seconds-based; rendered to engine duration text in the plan YAML).
#[derive(Debug, Clone, PartialEq)]
pub struct LoadStage {
    pub target: u32,
    pub duration_secs: u64,
    /// `gradual` (default) / `instant` / `jmeter`
    pub ramp: String,
    pub ramp_up_secs: Option<u64>,
}

fn int_arg(args: &Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            if let Some(n) = v.as_u64() {
                return Ok(Some(n));
            }
            match v.as_f64() {
                Some(f) if f >= 0.0 && f.fract() == 0.0 && f <= u32::MAX as f64 => {
                    Ok(Some(f as u64))
                }
                _ => Err(format!("`{key}` must be a non-negative integer")),
            }
        }
    }
}

/// Read and clamp the load-test model arguments of `run_load_test`.
///
/// Returns the normalized model and the `applied` descriptor (which mirrors what the result reports back to the user).
/// Clamping rules (same caps the product enforces on AI-run load tests):
/// - every VU count (and ramp stage target) is clamped to `0..=MAX_AI_VUS`;
/// - arrival rate is clamped to `1..=MAX_AI_RATE`;
/// - each duration is clamped to `1..=MAX_AI_DURATION_SECS`, but a ramping schedule whose **total** stage duration
///   exceeds the cap is rejected instead of silently reshaped.
pub fn normalize_load_model(args: &Value) -> Result<(LoadModel, Value), String> {
    let max_vus_cap = crate::commands::ai_host::MAX_AI_VUS;
    let duration_cap = crate::commands::ai_host::MAX_AI_DURATION_SECS;
    let rate_cap = crate::commands::ai_host::MAX_AI_RATE;
    let executor = args
        .get("executor")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "constant-vus".into());
    match executor.as_str() {
        "constant-vus" => {
            let req_vus = int_arg(args, "vus")?.unwrap_or(1);
            let req_duration = int_arg(args, "durationSec")?.unwrap_or(10);
            let req_ramp = int_arg(args, "rampUpSec")?.unwrap_or(0);
            let vus = (req_vus.min(u64::from(u32::MAX)) as u32).clamp(1, max_vus_cap);
            let duration = req_duration.clamp(1, duration_cap);
            let ramp = req_ramp.min(duration);
            let clamped = u64::from(vus) != req_vus || duration != req_duration || ramp != req_ramp;
            let model = LoadModel::ConstantVus {
                vus,
                duration_secs: duration,
                ramp_up_secs: ramp,
            };
            let applied = json!({
                "executor": "constant-vus",
                "vus": vus,
                "durationSec": duration,
                "rampUpSec": ramp,
                "requestedVus": req_vus,
                "requestedDurationSec": req_duration,
                "requestedRampUpSec": req_ramp,
                "clamped": clamped,
            });
            Ok((model, applied))
        }
        "ramping-vus" => {
            let req_start = int_arg(args, "startVus")?.unwrap_or(0);
            let start_vus = (req_start.min(u64::from(u32::MAX)) as u32).clamp(0, max_vus_cap);
            let req_max = int_arg(args, "maxVus")?.unwrap_or(0);
            // 0 = no cap; anything above the product cap is capped down to it
            let max_vus = if req_max > u64::from(max_vus_cap) {
                max_vus_cap
            } else {
                req_max as u32
            };
            let raw_stages = args
                .get("stages")
                .and_then(|v| v.as_array())
                .ok_or_else(|| {
                    "executor `ramping-vus` requires a `stages` array, e.g. \
                     \"stages\": [{\"target\": 10, \"durationSec\": 30}]"
                        .to_string()
                })?;
            if raw_stages.is_empty() {
                return Err("`stages` must contain at least one stage".into());
            }
            if raw_stages.len() > 20 {
                return Err("at most 20 stages are allowed in one AI-run load test".into());
            }
            let mut stages: Vec<LoadStage> = Vec::new();
            let mut applied_stages: Vec<Value> = Vec::new();
            let mut requested_stages: Vec<Value> = Vec::new();
            let mut total_requested: u64 = 0;
            let mut total: u64 = 0;
            let mut clamped = u64::from(start_vus) != req_start || u64::from(max_vus) != req_max;
            let mut req_peak = req_start;
            for (i, s) in raw_stages.iter().enumerate() {
                let n = i + 1;
                let req_target = int_arg(s, "target")?
                    .ok_or_else(|| format!("stage {n} is missing `target` (target VU count)"))?;
                let req_dur = int_arg(s, "durationSec")?
                    .ok_or_else(|| format!("stage {n} is missing `durationSec`"))?;
                let target = (req_target.min(u64::from(u32::MAX)) as u32).clamp(0, max_vus_cap);
                let dur = req_dur.clamp(1, duration_cap);
                let ramp = s
                    .get("ramp")
                    .and_then(|v| v.as_str())
                    .unwrap_or("gradual")
                    .to_string();
                if !matches!(ramp.as_str(), "gradual" | "instant" | "jmeter") {
                    return Err(format!(
                        "stage {n} has unsupported ramp `{ramp}` (use gradual / instant / jmeter)"
                    ));
                }
                let req_ramp = int_arg(s, "rampUpSec")?.unwrap_or(0);
                let ramp_up = if ramp == "jmeter" {
                    let up = req_ramp.min(dur);
                    if up != req_ramp {
                        clamped = true;
                    }
                    Some(up)
                } else {
                    None
                };
                if u64::from(target) != req_target || dur != req_dur {
                    clamped = true;
                }
                total_requested += req_dur;
                total += dur;
                req_peak = req_peak.max(req_target);
                stages.push(LoadStage {
                    target,
                    duration_secs: dur,
                    ramp: ramp.clone(),
                    ramp_up_secs: ramp_up,
                });
                let mut applied_stage = json!({
                    "target": target,
                    "durationSec": dur,
                    "ramp": ramp,
                });
                if let Some(up) = ramp_up {
                    applied_stage["rampUpSec"] = json!(up);
                }
                applied_stages.push(applied_stage);
                requested_stages.push(json!({
                    "target": req_target,
                    "durationSec": req_dur,
                    "ramp": ramp,
                    "rampUpSec": req_ramp,
                }));
            }
            if total_requested > duration_cap || total > duration_cap {
                return Err(format!(
                    "the ramping schedule totals {total_requested}s, above the {duration_cap}s cap for an AI-run load test; \
                     shorten the stages or run this schedule in the Load module"
                ));
            }
            let effective_peak = if max_vus > 0 {
                stages
                    .iter()
                    .map(|s| s.target.min(max_vus))
                    .fold(start_vus.min(max_vus), u32::max)
            } else {
                stages
                    .iter()
                    .map(|s| s.target)
                    .fold(start_vus, u32::max)
            };
            if u64::from(effective_peak) != req_peak {
                clamped = true;
            }
            let applied = json!({
                "executor": "ramping-vus",
                "startVus": start_vus,
                "requestedStartVus": req_start,
                "maxVus": max_vus,
                "requestedMaxVus": req_max,
                "vus": effective_peak,
                "requestedVus": req_peak,
                "durationSec": total,
                "requestedDurationSec": total_requested,
                "rampUpSec": 0,
                "requestedRampUpSec": 0,
                "stages": applied_stages,
                "requestedStages": requested_stages,
                "clamped": clamped,
            });
            Ok((
                LoadModel::RampingVus {
                    start_vus,
                    max_vus,
                    stages,
                },
                applied,
            ))
        }
        "constant-arrival-rate" => {
            let req_rate = int_arg(args, "rate")?.unwrap_or(10);
            let req_duration = int_arg(args, "durationSec")?.unwrap_or(10);
            let req_ramp = int_arg(args, "rampUpSec")?.unwrap_or(0);
            // `vus` doubles as the pre-allocated VU pool for this open model
            let req_vus = int_arg(args, "vus")?.unwrap_or(10);
            let rate = (req_rate.min(u64::from(u32::MAX)) as u32).clamp(1, rate_cap);
            let duration = req_duration.clamp(1, duration_cap);
            let ramp = req_ramp.min(duration);
            let pre_allocated_vus =
                (req_vus.min(u64::from(u32::MAX)) as u32).clamp(1, max_vus_cap);
            let clamped = u64::from(rate) != req_rate
                || duration != req_duration
                || ramp != req_ramp
                || u64::from(pre_allocated_vus) != req_vus;
            let applied = json!({
                "executor": "constant-arrival-rate",
                "vus": pre_allocated_vus,
                "requestedVus": req_vus,
                "rate": rate,
                "requestedRate": req_rate,
                "durationSec": duration,
                "requestedDurationSec": req_duration,
                "rampUpSec": ramp,
                "requestedRampUpSec": req_ramp,
                "clamped": clamped,
            });
            Ok((
                LoadModel::ConstantArrivalRate {
                    rate,
                    duration_secs: duration,
                    ramp_up_secs: ramp,
                    pre_allocated_vus,
                },
                applied,
            ))
        }
        other => Err(format!(
            "unsupported executor `{other}` (use constant-vus / ramping-vus / constant-arrival-rate)"
        )),
    }
}

/// Build a load-test plan YAML from a single HTTP request and an executor model (isomorphic to the frontend
/// `buildLoadYaml`, which offers the same three executors).
///
/// `thresholds` are engine expressions (already normalized by [`normalize_thresholds`]); they become the plan's top-level
/// `thresholds` so the runner evaluates them at the end of the run.
///
/// `extra_vars` become the plan's top-level `variables` (global + active environment variables and secrets):
/// pre-request scripts read them via `pm.environment.get` / `pm.secret.get`, exactly like `run_request`.
/// `library` expands script-library references inside the request's pre/post action lists (mirrors the frontend YAML).
pub fn build_load_plan_yaml(
    request: &HttpRequest,
    model: &LoadModel,
    thresholds: &[String],
    extra_vars: &HashMap<String, String>,
    library: &[orbit_config::ActionTemplate],
) -> Result<String, String> {
    let executor = match model {
        LoadModel::ConstantVus {
            vus,
            duration_secs,
            ramp_up_secs,
        } => json!({
            "type": "constant-vus",
            "vus": vus,
            "duration": format_duration_ms(duration_secs.saturating_mul(1000)),
            "ramp_up": format_duration_ms(ramp_up_secs.saturating_mul(1000)),
        }),
        LoadModel::RampingVus {
            start_vus,
            max_vus,
            stages,
        } => {
            let stages: Vec<Value> = stages
                .iter()
                .map(|s| {
                    let mut node = json!({
                        "target": s.target,
                        "duration": format_duration_ms(s.duration_secs.saturating_mul(1000)),
                        "ramp": s.ramp,
                    });
                    if let Some(up) = s.ramp_up_secs {
                        node["ramp_up"] = json!(format_duration_ms(up.saturating_mul(1000)));
                    }
                    node
                })
                .collect();
            let mut node = json!({
                "type": "ramping-vus",
                "start_vus": start_vus,
                "stages": stages,
            });
            if *max_vus > 0 {
                node["max_vus"] = json!(max_vus);
            }
            node
        }
        LoadModel::ConstantArrivalRate {
            rate,
            duration_secs,
            ramp_up_secs,
            pre_allocated_vus,
        } => json!({
            "type": "constant-arrival-rate",
            "rate": rate,
            "duration": format_duration_ms(duration_secs.saturating_mul(1000)),
            "ramp_up": format_duration_ms(ramp_up_secs.saturating_mul(1000)),
            "pre_allocated_vus": pre_allocated_vus,
        }),
    };
    // Pre/post actions: same conversion as automation scenario steps (pre = one ordered list incl. the built-in
    // interpolation node). Without them an auth/signing pre-script never ran on load-test traffic, while the same
    // request sent once (run_request) ran it and passed.
    let mut step = json!({ "type": "request", "request": request_node(request) });
    // Legacy single-script fields (normalized by the engine when the action list is empty), same as scenario steps
    if let Some(script) = request
        .prereq_script
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        step["pre_script"] = json!(script);
    }
    if let Some(script) = request
        .postreq_script
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        step["post_script"] = json!(script);
    }
    let pre_actions = orbit_config::resolve_action_refs(
        &orbit_config::merge_pre_actions(
            &request.pre_actions,
            None,
            &request.pre_resolve_actions,
            None,
        ),
        library,
    );
    let post_actions = orbit_config::resolve_action_refs(&request.post_actions, library);
    for (field, actions) in [
        ("pre_actions", &pre_actions),
        ("post_actions", &post_actions),
    ] {
        let enabled: Vec<&orbit_config::RequestAction> =
            actions.iter().filter(|a| a.is_enabled()).collect();
        if !enabled.is_empty() {
            step[field] = serde_json::to_value(enabled).unwrap_or(Value::Null);
        }
    }
    let mut plan = json!({
        "name": "AI Load Test",
        "scenarios": [{
            "name": if request.name.is_empty() { "request" } else { &request.name },
            "executor": executor,
            "steps": [step],
        }]
    });
    if !extra_vars.is_empty() {
        plan["variables"] = serde_json::to_value(extra_vars).unwrap_or(Value::Null);
    }
    if !thresholds.is_empty() {
        plan["thresholds"] = json!(thresholds);
    }
    serde_yaml::to_string(&plan).map_err(|e| format!("Failed to generate load-test plan: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_data::model::{AuthConfig, KeyValue, ScenarioStep, StepBase, StepRequest, StepWait};

    fn kv(key: &str, value: &str) -> KeyValue {
        KeyValue {
            id: format!("kv-{key}"),
            key: key.into(),
            value: value.into(),
            enabled: true,
            ..Default::default()
        }
    }

    fn http_req() -> HttpRequest {
        HttpRequest {
            id: "r1".into(),
            name: "Login".into(),
            method: "POST".into(),
            url: "https://api.example.com/users/{id}".into(),
            headers: vec![kv("X-Trace", "abc")],
            query_params: vec![kv("page", "1")],
            path_params: vec![kv("id", "42")],
            body: "{\"u\":\"{{user}}\"}".into(),
            body_mode: BodyMode::Json,
            content_type: "application/json".into(),
            auth: AuthConfig {
                r#type: "bearer".into(),
                token: Some("{{token}}".into()),
                ..Default::default()
            },
            prereq_script: Some("pm.environment.set('a','1')".into()),
            postreq_script: Some("pm.test('ok',()=>{})".into()),
            ..Default::default()
        }
    }

    #[test]
    fn encodes_query_and_path_params_but_keeps_placeholders() {
        let mut req = http_req();
        req.path_params = vec![kv("id", "a b"), kv("keep", "{{x}}")];
        req.url = "https://api.example.com/users/{id}?keep={keep}".into();
        req.query_params = vec![kv("q", "hello world")];
        let url = resolve_request_url(&req);
        assert!(url.contains("/users/a%20b"), "{url}");
        assert!(
            url.contains("keep={{x}}"),
            "placeholder should not be encoded: {url}"
        );
        assert!(url.contains("q=hello%20world"), "{url}");
    }

    #[test]
    fn headers_match_the_one_off_send_rules() {
        // Defaults, Content-Type by body mode, auth, then user headers (user wins), plus Cookie from enabled cookies
        let mut req = http_req();
        req.cookies = vec![orbit_data::model::CookieItem {
            id: "c1".into(),
            name: "sid".into(),
            value: "abc".into(),
            domain: "".into(),
            path: "/".into(),
            enabled: true,
        }];
        let h = resolve_request_headers(&req);
        assert_eq!(h.get("Accept").map(String::as_str), Some("*/*"));
        assert_eq!(h.get("User-Agent").map(String::as_str), Some("Orbit/1.0"));
        assert_eq!(h.get("Cookie").map(String::as_str), Some("sid=abc"));
        assert_eq!(h.get("Content-Type").map(String::as_str), Some("application/json"));
        assert_eq!(
            h.get("Authorization").map(String::as_str),
            Some("Bearer {{token}}")
        );
        // An explicit user Authorization header overrides the Auth tab (same order as the one-off template)
        req.headers.push(kv("Authorization", "Custom x"));
        assert_eq!(
            resolve_request_headers(&req).get("Authorization").map(String::as_str),
            Some("Custom x")
        );
        // The data model spelling `apikey` (with addTo header) is honored
        let mut apikey = http_req();
        apikey.auth = orbit_data::model::AuthConfig {
            r#type: "apikey".into(),
            key: Some("X-Key".into()),
            value: Some("secret".into()),
            add_to: None,
            ..Default::default()
        };
        let h = resolve_request_headers(&apikey);
        assert_eq!(h.get("X-Key").map(String::as_str), Some("secret"));
        // Raw mode derives text/plain when no contentType is set
        let mut raw = http_req();
        raw.body_mode = BodyMode::Raw;
        raw.content_type = String::new();
        assert_eq!(
            resolve_request_headers(&raw).get("Content-Type").map(String::as_str),
            Some("text/plain")
        );
    }

    #[test]
    fn injects_bearer_auth_header_without_resolving_placeholder() {
        let headers = resolve_request_headers(&http_req());
        assert_eq!(headers.get("Authorization").unwrap(), "Bearer {{token}}");
        assert_eq!(headers.get("X-Trace").unwrap(), "abc");
        assert_eq!(headers.get("Content-Type").unwrap(), "application/json");
    }

    #[test]
    fn basic_auth_is_base64_encoded() {
        let mut req = http_req();
        req.auth = AuthConfig {
            r#type: "basic".into(),
            username: Some("u".into()),
            password: Some("p".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_request_headers(&req).get("Authorization").unwrap(),
            "Basic dTpw"
        );
    }

    #[test]
    fn body_uses_mode_slot_then_falls_back_to_body() {
        let mut req = http_req();
        assert_eq!(active_body(&req), "{\"u\":\"{{user}}\"}");
        req.body_by_mode = Some(HashMap::from([("json".to_string(), "edited".to_string())]));
        assert_eq!(active_body(&req), "edited");
        req.body_mode = BodyMode::Raw;
        assert_eq!(
            active_body(&req),
            "",
            "raw mode with no slot should not fall back to body"
        );
    }

    #[test]
    fn form_urlencoded_body_is_built_from_form_params() {
        let mut req = http_req();
        req.body_mode = BodyMode::XWwwFormUrlencoded;
        req.form_params = vec![kv("a", "1"), kv("b", "x y")];
        let (body, ct) = resolve_request_body(&req).unwrap();
        assert_eq!(String::from_utf8_lossy(&body), "a=1&b=x%20y");
        assert!(ct.is_none());
    }

    #[test]
    fn binary_body_reports_unsupported() {
        let mut req = http_req();
        req.body_mode = BodyMode::Binary;
        assert!(resolve_request_body(&req).is_err());
    }

    #[test]
    fn scenario_yaml_parses_with_engine() {
        let reqs = HashMap::from([("r1".to_string(), ApiRequest::Http(http_req()))]);
        let scenario = Scenario {
            id: "s1".into(),
            name: "Login flow".into(),
            workspace_id: "ws-not-used".into(),
            description: None,
            steps: vec![
                ScenarioStep::Request(StepRequest {
                    base: StepBase {
                        id: "st1".into(),
                        name: "Login".into(),
                        disabled: None,
                    },
                    request_id: Some("r1".into()),
                    extract_path: Some("$.data.token".into()),
                    extract_var: Some("token".into()),
                    extract_type: Some("jsonpath".into()),
                }),
                ScenarioStep::Wait(StepWait {
                    base: StepBase {
                        id: "st2".into(),
                        name: "Wait".into(),
                        disabled: None,
                    },
                    ms: 1500,
                }),
            ],
            folder_id: None,
            priority: None,
            env_id: None,
            data_set_id: None,
            use_data_set: None,
            iterations: Some(2),
            on_error: Some("continue".into()),
            record_request_details: None,
        };
        let yaml = build_scenario_plan_yaml(
            &scenario,
            &reqs,
            &HashMap::from([("user".to_string(), "admin".to_string())]),
            &[],
        )
        .unwrap();
        let plan = orbit_config::from_str(&yaml)
            .expect("engine must be able to parse the AI-generated case plan");
        assert_eq!(plan.scenarios.len(), 1);
        assert_eq!(
            plan.variables.get("user").map(String::as_str),
            Some("admin")
        );
    }

    #[test]
    fn scenario_with_non_http_step_is_rejected_with_guidance() {
        let reqs = HashMap::from([(
            "w1".to_string(),
            ApiRequest::Ws(orbit_data::model::WsRequest {
                id: "w1".into(),
                name: "ws".into(),
                protocol: "websocket".into(),
                url: "ws://x".into(),
                headers: vec![],
                messages: vec![],
                close_after: None,
                prereq_script: None,
                postreq_script: None,
                pre_resolve_actions: vec![],
                pre_actions: vec![],
                post_actions: vec![],
            }),
        )]);
        let scenario = Scenario {
            id: "s1".into(),
            name: "ws flow".into(),
            workspace_id: "ws".into(),
            description: None,
            steps: vec![ScenarioStep::Request(StepRequest {
                base: StepBase {
                    id: "st1".into(),
                    name: "Handshake".into(),
                    disabled: None,
                },
                request_id: Some("w1".into()),
                extract_path: None,
                extract_var: None,
                extract_type: None,
            })],
            folder_id: None,
            priority: None,
            env_id: None,
            data_set_id: None,
            use_data_set: None,
            iterations: None,
            on_error: None,
            record_request_details: None,
        };
        let err = build_scenario_plan_yaml(&scenario, &reqs, &HashMap::new(), &[]).unwrap_err();
        assert!(err.contains("Automation module"), "{err}");
    }

    #[test]
    fn disabled_steps_are_skipped() {
        let reqs = HashMap::from([("r1".to_string(), ApiRequest::Http(http_req()))]);
        let scenario = Scenario {
            id: "s1".into(),
            name: "x".into(),
            workspace_id: "ws".into(),
            description: None,
            steps: vec![ScenarioStep::Request(StepRequest {
                base: StepBase {
                    id: "st1".into(),
                    name: "Skip".into(),
                    disabled: Some(true),
                },
                request_id: Some("r1".into()),
                extract_path: None,
                extract_var: None,
                extract_type: None,
            })],
            folder_id: None,
            priority: None,
            env_id: None,
            data_set_id: None,
            use_data_set: None,
            iterations: None,
            on_error: None,
            record_request_details: None,
        };
        assert!(build_scenario_plan_yaml(&scenario, &reqs, &HashMap::new(), &[]).is_err());
    }

    #[test]
    fn load_yaml_parses_with_engine_and_keeps_placeholders() {
        let model = LoadModel::ConstantVus {
            vus: 20,
            duration_secs: 30,
            ramp_up_secs: 5,
        };
        let yaml = build_load_plan_yaml(&http_req(), &model, &[], &HashMap::new(), &[]).unwrap();
        assert!(
            yaml.contains("{{token}}"),
            "placeholder must be preserved verbatim: {yaml}"
        );
        let plan =
            orbit_config::from_str(&yaml).expect("engine must be able to parse the load-test plan");
        assert_eq!(plan.scenarios.len(), 1);
        assert!(plan.thresholds.is_empty());
    }

    #[test]
    fn thresholds_accept_objects_and_raw_expressions() {
        let raw = json!([
            { "metric": "p95", "op": "lt", "value": 500 },
            { "metric": "errorRate", "op": "lte", "value": 0.01 },
            { "metric": "requests", "op": "gt", "value": 100 },
            "http_req_duration: avg < 200"
        ]);
        let out = normalize_thresholds(Some(&raw)).unwrap();
        assert_eq!(
            out,
            vec![
                "http_req_duration: p(95) < 500".to_string(),
                "http_req_failed: rate <= 0.01".to_string(),
                "http_reqs: count > 100".to_string(),
                "http_req_duration: avg < 200".to_string(),
            ]
        );
        assert!(normalize_thresholds(None).unwrap().is_empty());
    }

    #[test]
    fn thresholds_reject_unknown_metric_op_and_bad_expression() {
        let bad_metric = json!([{ "metric": "rps", "op": "lt", "value": 1 }]);
        assert!(normalize_thresholds(Some(&bad_metric))
            .unwrap_err()
            .contains("unsupported threshold metric"));
        let bad_op = json!([{ "metric": "p95", "op": "eq", "value": 1 }]);
        assert!(normalize_thresholds(Some(&bad_op))
            .unwrap_err()
            .contains("unsupported threshold op"));
        let bad_expr = json!(["nonsense expression"]);
        assert!(normalize_thresholds(Some(&bad_expr)).is_err());
    }

    #[test]
    fn load_yaml_carries_thresholds_into_the_plan() {
        let thresholds = vec!["http_req_duration: p(95) < 500".to_string()];
        let model = LoadModel::ConstantVus {
            vus: 10,
            duration_secs: 5,
            ramp_up_secs: 1,
        };
        let yaml = build_load_plan_yaml(&http_req(), &model, &thresholds, &HashMap::new(), &[]).unwrap();
        let plan = orbit_config::from_str(&yaml).expect("plan must parse");
        assert_eq!(plan.thresholds, thresholds);
    }

    #[test]
    fn duration_formatting_matches_engine_expectations() {
        assert_eq!(format_duration_ms(500), "500ms");
        assert_eq!(format_duration_ms(1000), "1s");
        assert_eq!(format_duration_ms(1500), "1.5s");
    }

    #[test]
    fn csv_parser_handles_quotes_crlf_and_bom() {
        let csv =
            "\u{feff}user,note\r\n\"alice\",\"hi, \"\"there\"\"\"\r\nbob,\"line1\nline2\"\r\n\r\n";
        let (cols, rows) = parse_csv_rows(csv).unwrap();
        assert_eq!(cols, vec!["user".to_string(), "note".to_string()]);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            vec!["alice".to_string(), "hi, \"there\"".to_string()]
        );
        assert_eq!(rows[1][1], "line1\nline2");
        let vars = csv_row_vars(&cols, &rows[0]);
        assert_eq!(vars.get("user").map(String::as_str), Some("alice"));
    }

    #[test]
    fn csv_parser_rejects_empty_and_header_only_and_pads_short_rows() {
        assert!(parse_csv_rows("").is_err());
        assert!(parse_csv_rows("a,b\n\n").is_err());
        let (cols, rows) = parse_csv_rows("a,,c\n1\n").unwrap();
        assert_eq!(
            cols,
            vec!["a".to_string(), "col2".to_string(), "c".to_string()]
        );
        assert_eq!(
            rows[0],
            vec!["1".to_string(), "".to_string(), "".to_string()]
        );
    }

    #[test]
    fn ramping_model_clamps_targets_and_builds_a_parseable_plan() {
        let args = json!({
            "executor": "ramping-vus",
            "startVus": 2,
            "maxVus": 500,
            "stages": [
                { "target": 500, "durationSec": 10, "ramp": "gradual" },
                { "target": 20, "durationSec": 5, "ramp": "instant" },
                { "target": 5, "durationSec": 5, "ramp": "jmeter", "rampUpSec": 3 }
            ]
        });
        let (model, applied) = normalize_load_model(&args).unwrap();
        assert_eq!(applied["clamped"], json!(true));
        assert_eq!(applied["vus"], json!(100));
        assert_eq!(applied["requestedVus"], json!(500));
        assert_eq!(applied["durationSec"], json!(20));
        let yaml = build_load_plan_yaml(&http_req(), &model, &[], &HashMap::new(), &[]).unwrap();
        let plan = orbit_config::from_str(&yaml).expect("ramping plan must parse");
        assert_eq!(plan.scenarios.len(), 1);
    }

    #[test]
    fn load_plan_yaml_carries_variables_and_pre_actions() {
        let mut req = http_req();
        req.prereq_script = None;
        req.pre_actions = vec![
            orbit_config::RequestAction::Interpolate,
            orbit_config::RequestAction::from_script(
                "pm.request.headers.upsert({key:'sign', value: pm.secret.get('SECRET')});",
            ),
        ];
        let vars = HashMap::from([("SECRET".to_string(), "s3cr3t".to_string())]);
        let (model, _) = normalize_load_model(&json!({ "vus": 2, "durationSec": 3 })).unwrap();
        let yaml = build_load_plan_yaml(&req, &model, &[], &vars, &[]).unwrap();
        let plan = orbit_config::from_str(&yaml).expect("plan with actions must parse");
        assert_eq!(
            plan.variables.get("SECRET").map(String::as_str),
            Some("s3cr3t")
        );
        let plan_json = serde_json::to_value(&plan).unwrap();
        let step = &plan_json["scenarios"][0]["steps"][0];
        let actions = step["pre_actions"].as_array().expect("pre_actions kept");
        assert!(
            actions.iter().any(|a| a["type"] == "script"),
            "signing script missing from the load plan: {step}"
        );
        // Legacy single-script field is still forwarded when the action list is absent
        let legacy = http_req();
        let yaml = build_load_plan_yaml(&legacy, &model, &[], &vars, &[]).unwrap();
        let plan = orbit_config::from_str(&yaml).expect("legacy pre_script must parse");
        let plan_json = serde_json::to_value(&plan).unwrap();
        assert_eq!(
            plan_json["scenarios"][0]["steps"][0]["pre_script"],
            json!("pm.environment.set('a','1')")
        );
    }

    #[test]
    fn ramping_schedule_over_the_cap_is_rejected_instead_of_reshaped() {
        let args = json!({
            "executor": "ramping-vus",
            "stages": [
                { "target": 10, "durationSec": 80 },
                { "target": 20, "durationSec": 80 }
            ]
        });
        let err = normalize_load_model(&args).unwrap_err();
        assert!(err.contains("cap"), "{err}");
    }

    #[test]
    fn arrival_rate_model_clamps_rate_and_pool_and_reports_them() {
        let args = json!({
            "executor": "constant-arrival-rate",
            "rate": 9999,
            "durationSec": 5,
            "vus": 500
        });
        let (model, applied) = normalize_load_model(&args).unwrap();
        assert_eq!(
            applied["rate"],
            json!(crate::commands::ai_host::MAX_AI_RATE)
        );
        assert_eq!(applied["requestedRate"], json!(9999));
        assert_eq!(applied["vus"], json!(crate::commands::ai_host::MAX_AI_VUS));
        assert_eq!(applied["clamped"], json!(true));
        let yaml = build_load_plan_yaml(&http_req(), &model, &[], &HashMap::new(), &[]).unwrap();
        let plan = orbit_config::from_str(&yaml).expect("arrival plan must parse");
        assert_eq!(plan.scenarios.len(), 1);
    }

    #[test]
    fn unknown_executor_and_missing_stages_are_reported() {
        assert!(normalize_load_model(&json!({ "executor": "chaos" }))
            .unwrap_err()
            .contains("unsupported executor"));
        let err = normalize_load_model(&json!({ "executor": "ramping-vus" })).unwrap_err();
        assert!(err.contains("stages"), "{err}");
    }
}
