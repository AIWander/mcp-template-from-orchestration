//! ${ORCHESTRATION_NAME} — graduated MCP orchestration server
//!
//! Generated from workflow:api_graduate_orchestration. Single tool that runs
//! a sequence of HTTP API calls with output-passing between steps.
//! Credentials read from environment at call time via ${env:NAME} syntax
//! in step headers (never baked into the binary).
//!
//! ── Substitutable template fields ──────────────────────────────────────
//!
//! ${ORCHESTRATION_NAME}        — e.g. "github_issue_triage"
//! ${ORCHESTRATION_NAME_DASH}   — e.g. "github-issue-triage"
//! ${ORCHESTRATION_DESCRIPTION} — what this orchestration does
//! ${STEPS_JSON}                — JSON array, baked into the binary as a const
//! ${INPUT_FIELDS}              — Rust struct fields (derived from INPUT_SCHEMA_JSON)
//! ${INPUT_SCHEMA_JSON}         — JSON schema for the orchestration's input args
//! ${CRED_ENV_VARS}             — array of required env var names (one per upstream API)
//! ${YEAR}                      — for LICENSE
//!
//! ── Interpolation syntax (resolved at call time) ───────────────────────
//!
//! {{input.X}}          — reference to the orchestration's input args
//! {{item.X}}           — current item when iterating via foreach
//! {{<step_id>.output}} — full output of an earlier step
//! {{<step_id>.field}}  — specific field from earlier step's parsed JSON
//! ${env:NAME}          — runtime env var lookup

use std::collections::HashMap;

use anyhow::{Context, Result};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    schemars::{self, JsonSchema},
    serde_json,
    tool, tool_handler, tool_router,
    ErrorData as McpError, ServerHandler, ServiceExt,
};
use serde::{Deserialize, Serialize};

// ──── PATTERN-DERIVED CONSTANTS ──────────────────────────────────────────────
// Filled in by workflow:api_graduate_orchestration at scaffold time.

const ORCH_NAME: &str = "${ORCHESTRATION_NAME}";
const ORCH_DESC: &str = "${ORCHESTRATION_DESCRIPTION}";

/// Baked-in step sequence — substituted at graduation time.
const STEPS_JSON: &str = r##"${STEPS_JSON}"##;

// ──── INPUT SCHEMA (derived from INPUT_SCHEMA_JSON) ──────────────────────────
// schemars generates the JSON schema; rmcp surfaces it via tools/list.

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OrchArgs {
    ${INPUT_FIELDS}
}

// ──── STEP DEFINITION ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Step {
    /// Unique identifier for this step (referenced by subsequent steps).
    id: String,
    /// HTTP method: GET, POST, PUT, PATCH, DELETE.
    method: String,
    /// URL template — may contain {{input.X}}, {{item.X}}, {{step_id.field}}.
    url: String,
    /// Optional headers — values may contain {{...}} and ${env:NAME} refs.
    #[serde(default)]
    headers: Option<HashMap<String, String>>,
    /// Optional JSON body template.
    #[serde(default)]
    body: Option<String>,
    /// If set, iterate over the referenced step's array output.
    /// Format: "step_id.output" or "step_id.field_path".
    #[serde(default)]
    foreach: Option<String>,
    /// Simplified jq-style extraction applied to step output.
    /// Supported: .field.sub, .[], .[] | {f1, f2}, .[] | .field
    #[serde(default)]
    extract: Option<String>,
}

// ──── HANDLER ─────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct OrchTool {
    http: reqwest::Client,
    steps: Vec<Step>,
    tool_router: ToolRouter<Self>,
}

#[tool_router(router = tool_router)]
impl OrchTool {
    pub fn new() -> Self {
        let steps: Vec<Step> =
            serde_json::from_str(STEPS_JSON).expect("STEPS_JSON must be valid JSON");
        Self {
            http: reqwest::Client::builder()
                .user_agent(format!(
                    "{}/{} (Mozilla/5.0)",
                    ORCH_NAME,
                    env!("CARGO_PKG_VERSION")
                ))
                .build()
                .expect("reqwest client"),
            steps,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        name = "run_${ORCHESTRATION_NAME}",
        description = "${ORCHESTRATION_DESCRIPTION}"
    )]
    pub async fn run_orchestration(
        &self,
        params: Parameters<OrchArgs>,
    ) -> Result<CallToolResult, McpError> {
        let input = serde_json::to_value(&params.0).map_err(|e| {
            McpError::invalid_request(format!("Failed to serialize input: {e}"), None)
        })?;

        let mut outputs: HashMap<String, serde_json::Value> = HashMap::new();
        let mut results: Vec<serde_json::Value> = Vec::new();

        for step in &self.steps {
            eprintln!("[orch] running step '{}'", step.id);

            let step_result = if let Some(ref foreach_ref) = step.foreach {
                self.run_foreach_step(step, foreach_ref, &input, &outputs)
                    .await?
            } else {
                self.run_single_step(step, &input, &outputs, None).await?
            };

            let effective_output = if let Some(ref extract_expr) = step.extract {
                apply_extract(&step_result, extract_expr).map_err(|e| {
                    McpError::internal_error(
                        format!("Step '{}' extract failed: {e}", step.id),
                        None,
                    )
                })?
            } else {
                step_result
            };

            outputs.insert(step.id.clone(), effective_output.clone());
            results.push(serde_json::json!({
                "step": step.id,
                "output": effective_output,
            }));
        }

        let summary = serde_json::to_string_pretty(&serde_json::json!({
            "orchestration": ORCH_NAME,
            "steps_completed": results.len(),
            "results": results,
        }))
        .unwrap_or_default();

        Ok(CallToolResult::success(vec![Content::text(summary)]))
    }
}

// ──── STEP EXECUTION ─────────────────────────────────────────────────────────

impl OrchTool {
    async fn run_single_step(
        &self,
        step: &Step,
        input: &serde_json::Value,
        outputs: &HashMap<String, serde_json::Value>,
        item: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, McpError> {
        let url = resolve_env_vars(&interpolate(&step.url, input, outputs, item));

        let method: reqwest::Method = step.method.parse().map_err(|_| {
            McpError::internal_error(
                format!("Step '{}': invalid HTTP method '{}'", step.id, step.method),
                None,
            )
        })?;

        let mut req = self.http.request(method, &url);

        // Apply headers with interpolation + env var resolution.
        if let Some(ref headers) = step.headers {
            for (k, v) in headers {
                let resolved = resolve_env_vars(&interpolate(v, input, outputs, item));
                req = req.header(k, &resolved);
            }
        }

        // Apply body if present.
        if let Some(ref body) = step.body {
            let resolved = resolve_env_vars(&interpolate(body, input, outputs, item));
            req = req.body(resolved);
        }

        let resp = req.send().await.map_err(|e| {
            McpError::internal_error(format!("Step '{}': HTTP failed: {e}", step.id), None)
        })?;

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();

        if !status.is_success() {
            return Err(McpError::internal_error(
                format!("Step '{}': HTTP {} — {}", step.id, status, text),
                None,
            ));
        }

        // Parse as JSON if possible; otherwise wrap as string value.
        Ok(serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)))
    }

    async fn run_foreach_step(
        &self,
        step: &Step,
        foreach_ref: &str,
        input: &serde_json::Value,
        outputs: &HashMap<String, serde_json::Value>,
    ) -> Result<serde_json::Value, McpError> {
        let items = resolve_ref(foreach_ref, outputs).ok_or_else(|| {
            McpError::internal_error(
                format!(
                    "Step '{}': foreach ref '{}' not found in prior outputs",
                    step.id, foreach_ref
                ),
                None,
            )
        })?;

        let arr = items.as_array().ok_or_else(|| {
            McpError::internal_error(
                format!(
                    "Step '{}': foreach ref '{}' is not an array",
                    step.id, foreach_ref
                ),
                None,
            )
        })?;

        let mut collected = Vec::with_capacity(arr.len());
        for item in arr {
            let result = self.run_single_step(step, input, outputs, Some(item)).await?;
            collected.push(result);
        }

        Ok(serde_json::Value::Array(collected))
    }
}

// ──── INTERPOLATION ENGINE ───────────────────────────────────────────────────
// Replaces {{input.X}}, {{item.X}}, {{step_id.field}} in template strings.
// No regex dependency — uses a simple character scanner.

fn interpolate(
    template: &str,
    input: &serde_json::Value,
    outputs: &HashMap<String, serde_json::Value>,
    item: Option<&serde_json::Value>,
) -> String {
    let mut result = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if i + 1 < len && bytes[i] == b'{' && bytes[i + 1] == b'{' {
            // Found opening {{, scan for closing }}
            let start = i + 2;
            let mut end = start;
            while end + 1 < len && !(bytes[end] == b'}' && bytes[end + 1] == b'}') {
                end += 1;
            }
            if end + 1 < len {
                let key = &template[start..end].trim();
                let resolved = resolve_template_ref(key, input, outputs, item);
                result.push_str(&resolved);
                i = end + 2;
            } else {
                // No closing }} found — emit raw
                result.push('{');
                i += 1;
            }
        } else {
            result.push(template[i..].chars().next().unwrap());
            i += template[i..].chars().next().unwrap().len_utf8();
        }
    }

    result
}

fn resolve_template_ref(
    key: &str,
    input: &serde_json::Value,
    outputs: &HashMap<String, serde_json::Value>,
    item: Option<&serde_json::Value>,
) -> String {
    if let Some(path) = key.strip_prefix("input.") {
        navigate(input, path)
            .as_ref()
            .map(value_to_string)
            .unwrap_or_default()
    } else if let Some(path) = key.strip_prefix("item.") {
        item.and_then(|v| navigate(v, path))
            .as_ref()
            .map(value_to_string)
            .unwrap_or_default()
    } else {
        // step_id.field or step_id.output
        resolve_ref(key, outputs)
            .as_ref()
            .map(value_to_string)
            .unwrap_or_default()
    }
}

/// Replace ${env:NAME} patterns with runtime environment variable values.
fn resolve_env_vars(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if i + 1 < len && bytes[i] == b'$' && bytes[i + 1] == b'{' {
            let start = i + 2;
            let mut end = start;
            while end < len && bytes[end] != b'}' {
                end += 1;
            }
            if end < len {
                let inner = &s[start..end];
                if let Some(var_name) = inner.strip_prefix("env:") {
                    result.push_str(&std::env::var(var_name).unwrap_or_default());
                } else {
                    // Not an env ref — keep literal
                    result.push_str(&s[i..=end]);
                }
                i = end + 1;
            } else {
                result.push('$');
                i += 1;
            }
        } else {
            result.push(s[i..].chars().next().unwrap());
            i += s[i..].chars().next().unwrap().len_utf8();
        }
    }

    result
}

/// Navigate into a serde_json::Value by dot-separated path.
fn navigate(value: &serde_json::Value, path: &str) -> Option<serde_json::Value> {
    let mut current = value.clone();
    for segment in path.split('.') {
        if segment.is_empty() {
            continue;
        }
        match current {
            serde_json::Value::Object(ref map) => {
                current = map.get(segment)?.clone();
            }
            _ => return None,
        }
    }
    Some(current)
}

/// Resolve a reference like "step_id.output" or "step_id.field.sub" from
/// the accumulated step outputs.
fn resolve_ref(
    ref_path: &str,
    outputs: &HashMap<String, serde_json::Value>,
) -> Option<serde_json::Value> {
    let (step_id, rest) = ref_path.split_once('.').unwrap_or((ref_path, ""));
    let value = outputs.get(step_id)?;

    if rest.is_empty() || rest == "output" {
        Some(value.clone())
    } else {
        navigate(value, rest)
    }
}

/// Convert a Value to a string suitable for template interpolation.
/// Strings are unquoted; numbers/bools are stringified; objects/arrays are JSON.
fn value_to_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

// ──── EXTRACT ENGINE ─────────────────────────────────────────────────────────
// Simplified jq-style extraction using serde_json::Value field access.
//
// Supported patterns:
//   .                     — identity (return value as-is)
//   .field.subfield       — navigate into object
//   .[]                   — identity for arrays (pass through)
//   .[] | {f1, f2}        — map array elements, keeping only named fields
//   .[] | .field          — map array elements, extracting one field each

fn apply_extract(
    value: &serde_json::Value,
    expr: &str,
) -> std::result::Result<serde_json::Value, String> {
    let expr = expr.trim();

    if expr.is_empty() || expr == "." {
        return Ok(value.clone());
    }

    // .[] with optional pipe
    if let Some(rest) = expr.strip_prefix(".[]") {
        let arr = value
            .as_array()
            .ok_or_else(|| "Expected array for .[] extract".to_string())?;

        let rest = rest.trim();
        if rest.is_empty() {
            return Ok(value.clone());
        }

        let piped = rest
            .strip_prefix('|')
            .map(|s| s.trim())
            .ok_or_else(|| format!("Unexpected syntax after .[]: {rest}"))?;

        // .[] | {field1, field2}
        if let Some(inner) = piped
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
        {
            let fields: Vec<&str> = inner.split(',').map(|f| f.trim()).collect();
            let mapped: Vec<serde_json::Value> = arr
                .iter()
                .map(|item| {
                    let mut obj = serde_json::Map::new();
                    for field in &fields {
                        if let Some(v) = item.get(*field) {
                            obj.insert(field.to_string(), v.clone());
                        }
                    }
                    serde_json::Value::Object(obj)
                })
                .collect();
            return Ok(serde_json::Value::Array(mapped));
        }

        // .[] | .field.sub
        if let Some(field_path) = piped.strip_prefix('.') {
            let mapped: Vec<serde_json::Value> =
                arr.iter().filter_map(|item| navigate(item, field_path)).collect();
            return Ok(serde_json::Value::Array(mapped));
        }

        return Err(format!("Unsupported extract pipe: {piped}"));
    }

    // .field.subfield
    if let Some(path) = expr.strip_prefix('.') {
        return navigate(value, path)
            .ok_or_else(|| format!("Extract path '{expr}' not found in value"));
    }

    // Bare field path (no leading dot)
    navigate(value, expr).ok_or_else(|| format!("Extract path '{expr}' not found in value"))
}

// ──── SERVER HANDLER ─────────────────────────────────────────────────────────

#[tool_handler(router = self.tool_router)]
impl ServerHandler for OrchTool {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            protocol_version: ProtocolVersion::V_2024_11_05,
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            server_info: Implementation {
                name: ORCH_NAME.to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                title: None,
                description: Some(ORCH_DESC.to_string()),
                icons: None,
                website_url: None,
            },
            instructions: Some(format!(
                "Orchestration MCP server for {ORCH_NAME}. Runs a chained sequence \
                 of API calls with output-passing between steps."
            )),
        }
    }
}

// ──── ENTRY POINT ────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    // Stderr-only logging (stdout is reserved for MCP framing).
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let service = OrchTool::new()
        .serve(rmcp::transport::stdio())
        .await
        .context("failed to start MCP service")?;

    service.waiting().await?;
    Ok(())
}
