//! Tool contract layer: tool catalog (model-facing JSON Schema) + authorization tiers + host execution interface.
//!
//! Layering:
//! - **This module**: only describes "which tools exist, what their params look like, which tier they belong to, how results are fed back";
//! - **Host implementations** (e.g. Tauri `commands/ai.rs`): actually read/write data and call the execution engine.
//!
//! This keeps `orbit-ai` free of I/O dependencies, so a future native desktop app can reuse the same tool contract.

pub mod catalog;
pub mod validate;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::AiResult;
use crate::plan::PlanArtifact;
use crate::proposal::Proposal;

/// Tool authorization tier (basis for mode visibility and confirmation policy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolKind {
    /// Read-only: directly executable in Ask / Plan / Agent modes.
    Read,
    /// Write: Agent mode only, persisted immediately (changes are replayed to the UI as a [`Proposal`]).
    Write,
    /// Execute: Agent mode only, and requires user confirmation **every time** (sends real traffic).
    Execute,
    /// Plan: Plan mode only, no side effects (produces a [`crate::plan::PlanArtifact`]).
    Plan,
}

impl ToolKind {
    /// Whether this tier always requires user confirmation (regardless of mode).
    pub fn always_confirms(self) -> bool {
        matches!(self, ToolKind::Execute)
    }
}

/// Tool declaration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSpec {
    /// Tool name (used by the model when calling, snake_case).
    pub name: String,
    /// Authorization tier.
    pub kind: ToolKind,
    /// Model-facing description (English only, per the project convention for AI tooling).
    pub description: String,
    /// Parameter JSON Schema.
    pub parameters: Value,
}

impl ToolSpec {
    /// Convert to one entry of the OpenAI `tools` array.
    pub fn to_openai(&self) -> Value {
        serde_json::json!({
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.parameters,
            }
        })
    }

    /// Convert to one entry of the Anthropic `tools` array.
    pub fn to_anthropic(&self) -> Value {
        serde_json::json!({
            "name": self.name,
            "description": self.description,
            "input_schema": self.parameters,
        })
    }
}

/// Tool execution result.
#[derive(Debug, Clone)]
pub struct ToolOutcome {
    /// Whether it succeeded.
    pub ok: bool,
    /// Short conclusion (one-line headline; shown on the UI card).
    pub summary: String,
    /// Structured result: the actual data of the call (ids, indices, field values). Fed to the model **and** to the UI.
    pub payload: Value,
    /// Changes already persisted by a write op (`None` = pure read or no data change).
    pub proposal: Option<Proposal>,
    /// Plan produced in Plan mode (`None` = not a planning tool).
    pub plan: Option<PlanArtifact>,
}

impl ToolOutcome {
    /// Successful read-only result.
    pub fn read(summary: impl Into<String>, payload: Value) -> Self {
        Self {
            ok: true,
            summary: summary.into(),
            payload,
            proposal: None,
            plan: None,
        }
    }

    /// Text fed back to the model: the headline plus the structured payload.
    ///
    /// Previously only `summary` went into the tool message while the payload was reserved for the UI card, so every
    /// read tool reached the model as a bare headline ("4 requests in total", "request X (http)") with no ids, indices
    /// or values - the model had to guess (or blind-retry) whenever it needed to act on real data.
    pub fn model_content(&self, max_chars: usize) -> String {
        let json = if self.payload.is_null() {
            None
        } else {
            serde_json::to_string(&self.payload)
                .ok()
                .filter(|j| !j.is_empty() && j != "null")
        };
        let text = match &json {
            Some(j) => format!("{}\n{j}", self.summary),
            None => self.summary.clone(),
        };
        if text.chars().count() <= max_chars {
            return text;
        }
        // Over budget: never hand the model half a JSON document (it cannot parse it and burns a round guessing).
        // Replace the payload with a valid envelope that keeps as much raw text as fits and says what happened.
        let Some(json) = json else {
            return crate::tools::validate::clip_text(&self.summary, max_chars);
        };
        let total = json.chars().count();
        let head = self.summary.chars().count() + 1;
        let mut room = max_chars.saturating_sub(head + 230);
        loop {
            if room < 120 {
                return crate::tools::validate::clip_text(
                    &format!(
                        "{}\n{{\"omitted\":\"{total} chars of structured result exceeded the size budget; re-read with a narrower query\"}}",
                        self.summary
                    ),
                    max_chars,
                );
            }
            let preview: String = json.chars().take(room).collect();
            let envelope = serde_json::json!({
                "_truncated": true,
                "originalChars": total,
                "preview": preview,
                "hint": "The structured result was too large and was cut to fit the size budget; `preview` is raw text, not parseable JSON. Re-read with a narrower query (e.g. filter by collectionId, or pass a smaller limit) instead of guessing the missing items.",
            });
            let out = format!("{}\n{envelope}", self.summary);
            if out.chars().count() <= max_chars {
                return out;
            }
            // JSON escaping expanded the preview: shrink and retry.
            room = room * 4 / 5;
        }
    }

    /// Failure result (fed back to the model as `ok: false` so it can correct itself).
    pub fn failure(summary: impl Into<String>) -> Self {
        Self {
            ok: false,
            summary: summary.into(),
            payload: Value::Null,
            proposal: None,
            plan: None,
        }
    }

    /// Write result: changes are **persisted**; `proposal` is used by the UI to show before/after diffs.
    pub fn proposed(summary: impl Into<String>, proposal: Proposal) -> Self {
        Self {
            ok: true,
            summary: summary.into(),
            payload: Value::Null,
            proposal: Some(proposal),
            plan: None,
        }
    }

    /// Planning result: the plan has been persisted with the session.
    pub fn planned(summary: impl Into<String>, plan: PlanArtifact) -> Self {
        Self {
            ok: true,
            summary: summary.into(),
            payload: serde_json::to_value(&plan).unwrap_or(Value::Null),
            proposal: None,
            plan: Some(plan),
        }
    }
}

/// Tool execution host (implemented per UI form: Tauri / CLI / future native app).
///
/// Mode (Ask / Agent / Plan) admission is enforced centrally by [`crate::agent::Agent`];
/// the host may assume the invoked tool is allowed in the current mode and just do the job right.
#[async_trait]
pub trait ToolHost: Send + Sync {
    /// Execute one tool call.
    ///
    /// Implementors must:
    /// - return [`crate::error::AiError::UnknownTool`] for unknown tools;
    /// - persist writes directly and include a [`Proposal`] in the result (for UI before/after diffs);
    /// - return [`crate::error::AiError::Invalid`] for bad params, with a message that guides the model to fix it;
    /// - emit [`crate::event::AiEvent::DataChanged`] on the event channel when workspace data is modified.
    async fn call(&self, name: &str, args: &Value) -> AiResult<ToolOutcome>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ToolSpec {
        ToolSpec {
            name: "run_request".into(),
            kind: ToolKind::Execute,
            description: "Run a request".into(),
            parameters: serde_json::json!({"type":"object","properties":{}}),
        }
    }

    /// A result over budget must still be parseable JSON: the payload is wrapped in an envelope instead of being cut
    /// mid-document (which used to hand the model a broken JSON string it could only guess about).
    #[test]
    fn oversized_result_is_truncated_into_valid_json() {
        let payload = serde_json::json!({
            "requests": (0..200)
                .map(|i| serde_json::json!({ "id": format!("id-{i}"), "name": format!("request {i}"), "url": "https://x/" }))
                .collect::<Vec<_>>(),
        });
        let outcome = ToolOutcome::read("200 requests in total", payload);
        let content = outcome.model_content(800);
        assert!(
            content.chars().count() <= 800,
            "{}",
            content.chars().count()
        );
        let (summary, rest) = content.split_once('\n').expect("summary line + JSON");
        assert_eq!(summary, "200 requests in total");
        let doc: serde_json::Value =
            serde_json::from_str(rest).expect("truncated result must stay valid JSON");
        assert_eq!(doc["_truncated"], true);
        assert!(doc["originalChars"].as_u64().unwrap() > 800);
        assert!(doc["preview"].as_str().unwrap().contains("id-0"));
        assert!(doc["hint"].as_str().unwrap().contains("limit"));
    }

    #[test]
    fn small_result_has_no_envelope() {
        let outcome = ToolOutcome::read("ok", serde_json::json!({ "a": 1 }));
        let content = outcome.model_content(800);
        assert_eq!(content, "ok\n{\"a\":1}");
        assert!(!content.contains("_truncated"));
    }

    #[test]
    fn serializes_openai_tool_shape() {
        let v = spec().to_openai();
        assert_eq!(v["type"], "function");
        assert_eq!(v["function"]["name"], "run_request");
        assert_eq!(v["function"]["parameters"]["type"], "object");
    }

    #[test]
    fn serializes_anthropic_tool_shape() {
        let v = spec().to_anthropic();
        assert_eq!(v["name"], "run_request");
        assert!(v.get("input_schema").is_some());
    }

    #[test]
    fn execute_kind_always_confirms() {
        assert!(ToolKind::Execute.always_confirms());
        assert!(!ToolKind::Read.always_confirms());
        assert!(!ToolKind::Write.always_confirms());
        assert!(
            !ToolKind::Plan.always_confirms(),
            "planning has no side effects, no confirmation needed"
        );
    }

    #[test]
    fn planned_outcome_carries_plan_and_payload() {
        let plan = crate::plan::PlanArtifact::from_args(&serde_json::json!({
            "title": "t",
            "steps": ["a"]
        }))
        .unwrap()
        .stamped(1, 0, 7);
        let outcome = ToolOutcome::planned("submitted", plan.clone());
        assert!(outcome.ok);
        assert_eq!(outcome.plan, Some(plan.clone()));
        assert_eq!(outcome.payload["title"], "t");
        assert!(outcome.proposal.is_none());
    }

    #[test]
    fn read_outcome_has_no_side_effect_payloads() {
        let outcome = ToolOutcome::read("ok", serde_json::json!({}));
        assert!(outcome.plan.is_none());
        assert!(outcome.proposal.is_none());
    }
}
