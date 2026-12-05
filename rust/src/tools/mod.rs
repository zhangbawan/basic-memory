pub mod browse;
pub mod context;
pub mod notes;
pub mod projects;
pub mod schema_man;
pub mod search;

use std::sync::Arc;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

use crate::config::AppConfig;

#[derive(Debug, Clone)]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
}

impl ToolError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::new("INVALID_INPUT", msg)
    }
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new("NOT_FOUND", msg)
    }
    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::new("REVISION_CONFLICT", msg)
    }
    pub fn exists(msg: impl Into<String>) -> Self {
        Self::new("ALREADY_EXISTS", msg)
    }
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new("FORBIDDEN", msg)
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new("INTERNAL_ERROR", msg)
    }
}

impl From<anyhow::Error> for ToolError {
    fn from(err: anyhow::Error) -> Self {
        Self::internal(err.to_string())
    }
}

impl From<sqlx::Error> for ToolError {
    fn from(err: sqlx::Error) -> Self {
        Self::internal(err.to_string())
    }
}

pub type ToolResult = Result<Value, ToolError>;

pub struct ToolContext<'a> {
    pub pool: &'a PgPool,
    pub config: &'a Arc<AppConfig>,
}

pub fn arg_str<'a>(args: &'a Map<String, Value>, names: &[&str]) -> Option<&'a str> {
    for name in names {
        if let Some(s) = args.get(*name).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

pub fn arg_str_raw<'a>(args: &'a Map<String, Value>, names: &[&str]) -> Option<&'a str> {
    for name in names {
        if let Some(s) = args.get(*name).and_then(|v| v.as_str()) {
            return Some(s);
        }
    }
    None
}

pub fn arg_bool(args: &Map<String, Value>, names: &[&str], default: bool) -> bool {
    for name in names {
        if let Some(v) = args.get(*name) {
            if let Some(b) = v.as_bool() {
                return b;
            }
            if let Some(s) = v.as_str() {
                return matches!(s.to_lowercase().as_str(), "true" | "1" | "yes");
            }
        }
    }
    default
}

pub fn arg_i64(args: &Map<String, Value>, names: &[&str], default: i64) -> i64 {
    for name in names {
        if let Some(v) = args.get(*name) {
            if let Some(n) = v.as_i64() {
                return n;
            }
            if let Some(s) = v.as_str()
                && let Ok(n) = s.parse::<i64>()
            {
                return n;
            }
        }
    }
    default
}

pub fn arg_string_list(args: &Map<String, Value>, names: &[&str]) -> Vec<String> {
    for name in names {
        if let Some(v) = args.get(*name) {
            match v {
                Value::Array(arr) => {
                    return arr
                        .iter()
                        .filter_map(|i| i.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                Value::String(s) => {
                    return s
                        .split(',')
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                        .collect();
                }
                _ => {}
            }
        }
    }
    Vec::new()
}

pub fn parse_since(raw: &str) -> Option<DateTime<Utc>> {
    let s = raw.trim().to_lowercase();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(&s) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(d) = NaiveDate::parse_from_str(&s, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|ndt| ndt.and_utc());
    }
    if s == "today" {
        return Some(Utc::now() - Duration::hours(24));
    }
    if s == "yesterday" {
        return Some(Utc::now() - Duration::hours(48));
    }
    let unit = s.chars().last()?;
    let num: i64 = s[..s.len() - unit.len_utf8()].parse().ok()?;
    let delta = match unit {
        'm' => Duration::minutes(num),
        'h' => Duration::hours(num),
        'd' => Duration::days(num),
        'w' => Duration::weeks(num),
        _ => return None,
    };
    Some(Utc::now() - delta)
}

/// Normalize a note identifier (`memory://...`, leading `/`, etc.).
pub fn clean_identifier(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("memory://") {
        s = rest;
    }
    s.trim_start_matches('/').to_string()
}

#[derive(Debug, Clone)]
pub struct EntityRow {
    pub id: i64,
    #[allow(dead_code)]
    pub project_id: i32,
    pub file_path: String,
    pub title: String,
    pub permalink: String,
    pub note_type: String,
    pub content: String,
    #[allow(dead_code)]
    pub frontmatter: Value,
    pub tags: Vec<String>,
    pub checksum: String,
    pub updated_at: DateTime<Utc>,
}

pub async fn resolve_entity(
    pool: &PgPool,
    project_id: i32,
    raw_identifier: &str,
) -> Result<Option<EntityRow>, ToolError> {
    let id = clean_identifier(raw_identifier);
    let with_md = if id.ends_with(".md") || id.ends_with(".MD") {
        id.clone()
    } else {
        format!("{id}.md")
    };

    let row = sqlx::query(
        r#"
        SELECT id, project_id, file_path, title, permalink, note_type, content, frontmatter, tags, checksum, updated_at
        FROM entities
        WHERE project_id = $1
          AND (
              file_path = $2
              OR file_path = $3
              OR LOWER(permalink) = LOWER($2)
              OR LOWER(title) = LOWER($2)
          )
        ORDER BY
            CASE
                WHEN file_path = $2 THEN 0
                WHEN file_path = $3 THEN 1
                WHEN LOWER(permalink) = LOWER($2) THEN 2
                ELSE 3
            END
        LIMIT 1
        "#,
    )
    .bind(project_id)
    .bind(&id)
    .bind(&with_md)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(|r| EntityRow {
        id: r.get("id"),
        project_id: r.get("project_id"),
        file_path: r.get("file_path"),
        title: r.get("title"),
        permalink: r.get("permalink"),
        note_type: r.get("note_type"),
        content: r.get("content"),
        frontmatter: r.get("frontmatter"),
        tags: r.get("tags"),
        checksum: r.get("checksum"),
        updated_at: r.get("updated_at"),
    }))
}

pub fn frontmatter_matches(fm: &Value, filters: &Map<String, Value>) -> bool {
    for (key, expected) in filters {
        let mut cur = fm;
        for part in key.split('.') {
            cur = match cur.get(part) {
                Some(v) => v,
                None => return false,
            };
        }
        match (cur, expected) {
            (Value::Array(arr), Value::String(want)) => {
                if !arr
                    .iter()
                    .any(|x| x.as_str().map(|s| s.eq_ignore_ascii_case(want)).unwrap_or(false))
                {
                    return false;
                }
            }
            (Value::String(actual), Value::String(want)) => {
                if !actual.eq_ignore_ascii_case(want) {
                    return false;
                }
            }
            (Value::String(actual), Value::Array(wants)) => {
                if !wants
                    .iter()
                    .any(|w| w.as_str().map(|s| s.eq_ignore_ascii_case(actual)).unwrap_or(false))
                {
                    return false;
                }
            }
            (a, b) => {
                if a != b {
                    return false;
                }
            }
        }
    }
    true
}

pub async fn dispatch_tool(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Map<String, Value>,
) -> ToolResult {
    match name {
        // Official latest 17 tools
        "bm_project_list" => projects::bm_project_list(ctx, args).await,
        "bm_project_create" => projects::bm_project_create(ctx, args).await,
        "bm_project_delete" => projects::bm_project_delete(ctx, args).await,
        "bm_recent" => projects::bm_recent(ctx, args).await,
        "bm_list" => browse::bm_list(ctx, args).await,
        "bm_find" => browse::bm_find(ctx, args).await,
        "bm_search" => search::bm_search(ctx, args).await,
        "bm_context" => context::bm_context(ctx, args).await,
        "bm_read" => notes::bm_read(ctx, args).await,
        "bm_write" => notes::bm_write(ctx, args).await,
        "bm_edit" => notes::bm_edit(ctx, args).await,
        "bm_move" => notes::bm_move(ctx, args).await,
        "bm_delete" => notes::bm_delete(ctx, args).await,
        "bm_schema_validate" => schema_man::bm_schema_validate(ctx, args).await,
        "bm_schema_infer" => schema_man::bm_schema_infer(ctx, args).await,
        "bm_schema_diff" => schema_man::bm_schema_diff(ctx, args).await,
        "bm_man" => schema_man::bm_man(ctx, args).await,

        // Backward-compatible fallbacks for 1.0.0 clients still calling bm_project / bm_schema
        "bm_project" => match arg_str(args, &["command", "action"]).unwrap_or("list") {
            "list" => projects::bm_project_list(ctx, args).await,
            "create" => projects::bm_project_create(ctx, args).await,
            "delete" => projects::bm_project_delete(ctx, args).await,
            "recent" => projects::bm_recent(ctx, args).await,
            other => Err(ToolError::invalid(format!("Unknown bm_project command: {other}"))),
        },
        "bm_schema" => match arg_str(args, &["command", "action"]).unwrap_or("validate") {
            "validate" => schema_man::bm_schema_validate(ctx, args).await,
            "infer" => schema_man::bm_schema_infer(ctx, args).await,
            "diff" => schema_man::bm_schema_diff(ctx, args).await,
            other => Err(ToolError::invalid(format!("Unknown bm_schema command: {other}"))),
        },

        other => Err(ToolError::not_found(format!("Unknown tool: {other}"))),
    }
}

pub fn extract_audit_target(name: &str, args: &Map<String, Value>) -> Option<String> {
    match name {
        "bm_search" => arg_str(args, &["query"]).map(|s| format!("q:{s}")),
        "bm_list" | "bm_find" => arg_str(args, &["path", "dir_name", "folder"]).map(|s| s.to_string()),
        "bm_move" => arg_str(args, &["identifier", "file_path", "path"])
            .map(|src| format!("{src} -> {}", arg_str(args, &["destination", "to"]).unwrap_or("?"))),
        "bm_project_create" | "bm_project_delete" => arg_str(args, &["name", "project_name"]).map(|s| s.to_string()),
        "bm_schema_validate" | "bm_schema_infer" | "bm_schema_diff" => {
            arg_str(args, &["note_type", "type", "identifier"]).map(|s| s.to_string())
        }
        "bm_man" => arg_str(args, &["page", "query"]).map(|s| s.to_string()),
        _ => arg_str(args, &["identifier", "file_path", "url", "title", "path"]).map(|s| s.to_string()),
    }
}

fn tool_def(
    name: &str,
    title: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    read_only: bool,
    destructive: bool,
    idempotent: bool,
) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
        },
        "annotations": {
            "title": title,
            "readOnlyHint": read_only,
            "destructiveHint": destructive,
            "idempotentHint": idempotent,
            "openWorldHint": false
        }
    })
}

/// Official latest 17-tool catalog (aligned with upstream SPEC-35.2).
pub fn tool_definitions() -> Vec<Value> {
    vec![
        tool_def(
            "bm_project_list",
            "List projects",
            "List all available Basic Memory projects.",
            json!({
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &[],
            true,
            false,
            true,
        ),
        tool_def(
            "bm_project_create",
            "Create project",
            "Create a new project backed by a folder under the knowledge root.",
            json!({
                "name": {"type": "string", "description": "The new project's name."},
                "path": {"type": "string", "description": "Relative folder path for the project's notes."},
                "set_default": {"type": "boolean", "default": false},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &["name", "path"],
            false,
            false,
            false,
        ),
        tool_def(
            "bm_project_delete",
            "Delete project",
            "Remove a project from Basic Memory (requires server enable_project_delete).",
            json!({
                "name": {"type": "string", "description": "Project name to delete."},
                "delete_notes": {"type": "boolean", "default": false},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &["name"],
            false,
            true,
            false,
        ),
        tool_def(
            "bm_recent",
            "Recent activity",
            "Show recently updated notes in one project.",
            json!({
                "project": {"type": "string", "description": "Project name."},
                "since": {"type": "string", "default": "7d", "description": "Timeframe such as '7d', '24h', or YYYY-MM-DD."},
                "page": {"type": "integer", "default": 1, "minimum": 1},
                "page_size": {"type": "integer", "default": 10, "minimum": 1, "maximum": 100},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &[],
            true,
            false,
            true,
        ),
        tool_def(
            "bm_list",
            "List directory",
            "List one directory level within a project (folders first, then notes).",
            json!({
                "project": {"type": "string"},
                "path": {"type": "string", "default": "/"},
                "glob": {"type": "string", "description": "Optional filename glob such as '*.md'."},
                "sort": {"type": "string", "enum": ["name", "updated_at"]},
                "page": {"type": "integer", "default": 1, "minimum": 1},
                "page_size": {"type": "integer", "default": 10, "minimum": 1, "maximum": 100},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &[],
            true,
            false,
            true,
        ),
        tool_def(
            "bm_find",
            "Find files",
            "Recursively find files by filename glob or notes by frontmatter filters.",
            json!({
                "project": {"type": "string"},
                "path": {"type": "string", "default": "/"},
                "name": {"type": "string", "description": "File-name glob, e.g. '*.md'."},
                "filters": {"type": "object", "description": "Frontmatter field equality filters."},
                "fields": {"type": "array", "items": {"type": "string"}, "description": "Frontmatter fields to include."},
                "depth": {"type": "integer", "default": 10, "minimum": 1, "maximum": 10},
                "page": {"type": "integer", "default": 1, "minimum": 1},
                "page_size": {"type": "integer", "default": 10, "minimum": 1, "maximum": 100},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &[],
            true,
            false,
            true,
        ),
        tool_def(
            "bm_search",
            "Search notes",
            "Search notes and observations with CJK bigram + ASCII compound tokenization, PostgreSQL full-text ranking, frontmatter filters, and date scopes.",
            json!({
                "query": {"type": "string", "description": "Search query keywords."},
                "project": {"type": "string"},
                "projects": {"type": "array", "items": {"type": "string"}},
                "all_projects": {"type": "boolean", "default": false},
                "mode": {"type": "string", "default": "text"},
                "path": {"type": "string", "description": "Limit to folder prefix."},
                "identifier": {"type": "string", "description": "Search inside a single note."},
                "note_types": {"type": "array", "items": {"type": "string"}},
                "items": {"type": "array", "items": {"type": "string"}},
                "categories": {"type": "array", "items": {"type": "string"}},
                "filters": {"type": "object"},
                "since": {"type": "string"},
                "lines": {"type": "integer", "minimum": 0, "maximum": 10},
                "max_matches": {"type": "integer", "default": 10, "minimum": 1, "maximum": 100},
                "compact": {"type": "boolean", "default": false},
                "page": {"type": "integer", "default": 1, "minimum": 1},
                "page_size": {"type": "integer", "default": 10, "minimum": 1, "maximum": 100},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &[],
            true,
            false,
            true,
        ),
        tool_def(
            "bm_context",
            "Build graph context",
            "Build multi-hop [[wikilink]] relation graph context starting from a note path, permalink, memory:// URL, or pattern.",
            json!({
                "identifier": {"type": "string", "description": "Starting note path, permalink, memory:// URL, or glob pattern."},
                "project": {"type": "string"},
                "depth": {"type": "integer", "default": 1, "minimum": 1, "maximum": 5},
                "since": {"type": "string", "default": "7d"},
                "max_related": {"type": "integer", "default": 10, "minimum": 0, "maximum": 100},
                "compact": {"type": "boolean", "default": false},
                "page": {"type": "integer", "default": 1, "minimum": 1},
                "page_size": {"type": "integer", "default": 10, "minimum": 1, "maximum": 50},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "json"}
            }),
            &["identifier"],
            true,
            false,
            true,
        ),
        tool_def(
            "bm_read",
            "Read note",
            "Read a Markdown note (full content, section, or line slice) along with its SHA-256 checksum.",
            json!({
                "identifier": {"type": "string", "description": "Note path, permalink, memory:// URL, or exact title."},
                "project": {"type": "string"},
                "section": {"type": "string"},
                "start_line": {"type": "integer", "minimum": 1},
                "end_line": {"type": "integer", "minimum": 1},
                "max_tokens": {"type": "integer", "minimum": 1},
                "include_frontmatter": {"type": "boolean", "default": true},
                "include_content": {"type": "boolean", "default": true},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &["identifier"],
            true,
            false,
            true,
        ),
        tool_def(
            "bm_write",
            "Write note",
            "Create or replace one Markdown note. Supports overwrite guard and expected_checksum optimistic concurrency.",
            json!({
                "content": {"type": "string"},
                "project": {"type": "string"},
                "identifier": {"type": "string"},
                "title": {"type": "string"},
                "directory": {"type": "string"},
                "note_type": {"type": "string", "default": "note"},
                "tags": {"oneOf": [{"type": "array", "items": {"type": "string"}}, {"type": "string"}]},
                "metadata": {"type": "object"},
                "overwrite": {"type": "boolean"},
                "expected_checksum": {"type": "string"},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &["content"],
            false,
            true,
            false,
        ),
        tool_def(
            "bm_edit",
            "Edit note",
            "Edit an existing note using append, prepend, find_replace, replace_section, insert_before_section, insert_after_section, or set_metadata.",
            json!({
                "identifier": {"type": "string"},
                "command": {
                    "type": "string",
                    "enum": ["append", "prepend", "find_replace", "replace_section", "insert_before_section", "insert_after_section", "set_metadata"]
                },
                "project": {"type": "string"},
                "content": {"type": "string"},
                "section": {"type": "string"},
                "find_text": {"type": "string"},
                "expected_replacements": {"type": "integer", "default": 1, "minimum": 1},
                "replace_subsections": {"type": "boolean", "default": true},
                "metadata": {"type": "object"},
                "expected_checksum": {"type": "string"},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &["identifier", "command"],
            false,
            true,
            false,
        ),
        tool_def(
            "bm_move",
            "Move note or directory",
            "Move or rename a note or directory within or across projects.",
            json!({
                "destination": {"type": "string"},
                "project": {"type": "string"},
                "identifier": {"type": "string"},
                "path": {"type": "string"},
                "expected_checksum": {"type": "string"},
                "destination_project": {"type": "string"},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &["destination"],
            false,
            true,
            false,
        ),
        tool_def(
            "bm_delete",
            "Delete note or directory",
            "Delete one note or one directory (requires recursive=true for directories).",
            json!({
                "project": {"type": "string"},
                "identifier": {"type": "string"},
                "path": {"type": "string"},
                "recursive": {"type": "boolean", "default": false},
                "expected_checksum": {"type": "string"},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &[],
            false,
            true,
            false,
        ),
        tool_def(
            "bm_schema_validate",
            "Validate schema",
            "Validate notes against their Picoschema note (`type: schema`).",
            json!({
                "project": {"type": "string"},
                "note_type": {"type": "string"},
                "identifier": {"type": "string"},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &[],
            true,
            false,
            true,
        ),
        tool_def(
            "bm_schema_infer",
            "Infer schema",
            "Infer a candidate Picoschema from existing notes of a given note_type.",
            json!({
                "note_type": {"type": "string"},
                "project": {"type": "string"},
                "threshold": {"type": "number", "default": 0.25, "minimum": 0.0, "maximum": 1.0},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &["note_type"],
            true,
            false,
            true,
        ),
        tool_def(
            "bm_schema_diff",
            "Diff schema",
            "Find drift between a note_type's notes and its declared Picoschema.",
            json!({
                "note_type": {"type": "string"},
                "project": {"type": "string"},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &["note_type"],
            true,
            false,
            true,
        ),
        tool_def(
            "bm_man",
            "Read manual",
            "Read one Basic Memory manual page, search the manual, or list every page.",
            json!({
                "page": {"type": "string"},
                "query": {"type": "string"},
                "output_format": {"type": "string", "enum": ["text", "json"], "default": "text"}
            }),
            &[],
            true,
            false,
            true,
        ),
    ]
}
