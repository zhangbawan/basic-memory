use serde_json::{Map, Value};

use crate::manual::lookup_manual;
use crate::schema::{diff_schema, infer_schema, validate_notes};
use crate::sync::resolve_project;
use crate::tools::{ToolContext, ToolError, ToolResult, arg_str};

pub async fn bm_schema_validate(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let proj = resolve_project(ctx.pool, arg_str(args, &["project"]))
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;
    let note_type = arg_str(args, &["note_type", "type"]);
    let identifier = arg_str(args, &["identifier", "file_path"]);
    Ok(validate_notes(ctx.pool, proj.id, note_type, identifier).await?)
}

pub async fn bm_schema_infer(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let proj = resolve_project(ctx.pool, arg_str(args, &["project"]))
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;
    let note_type = arg_str(args, &["note_type", "type"])
        .ok_or_else(|| ToolError::invalid("`note_type` is required"))?;
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.25)
        .clamp(0.0, 1.0);
    Ok(infer_schema(ctx.pool, proj.id, note_type, threshold).await?)
}

pub async fn bm_schema_diff(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let proj = resolve_project(ctx.pool, arg_str(args, &["project"]))
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;
    let note_type = arg_str(args, &["note_type", "type"])
        .ok_or_else(|| ToolError::invalid("`note_type` is required"))?;
    Ok(diff_schema(ctx.pool, proj.id, note_type).await?)
}

pub async fn bm_man(_ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let page = arg_str(args, &["page", "topic", "name", "command", "tool"]);
    let query = arg_str(args, &["query", "search"]);
    Ok(lookup_manual(page, query))
}
