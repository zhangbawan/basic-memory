use chrono::DateTime;
use chrono::Utc;
use serde_json::{Map, Value, json};
use sqlx::Row;

use crate::sync::{
    list_projects, normalize_rel_path, project_disk_path, resolve_project, safe_join, sync_project,
};
use crate::tools::{ToolContext, ToolError, ToolResult, arg_bool, arg_i64, arg_str, parse_since};

pub async fn bm_project_list(ctx: &ToolContext<'_>, _args: &Map<String, Value>) -> ToolResult {
    let projects = list_projects(ctx.pool).await?;
    let mut items = Vec::with_capacity(projects.len());
    for p in projects {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM entities WHERE project_id = $1")
            .bind(p.id)
            .fetch_one(ctx.pool)
            .await?;
        items.push(json!({
            "name": p.name,
            "display_name": p.name,
            "qualified_name": p.name,
            "path": p.rel_path,
            "is_default": p.is_default,
            "note_count": count,
        }));
    }
    Ok(json!({ "projects": items }))
}

pub async fn bm_project_create(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let name = arg_str(args, &["name", "project_name"])
        .ok_or_else(|| ToolError::invalid("`name` is required"))?;
    let raw_path = arg_str(args, &["path", "project_path"])
        .ok_or_else(|| ToolError::invalid("`path` is required"))?;
    let set_default = arg_bool(args, &["set_default"], false);

    let rel_path = normalize_rel_path(raw_path).map_err(|e| ToolError::invalid(e.to_string()))?;
    if rel_path.is_empty() {
        return Err(ToolError::invalid("`path` must be a non-empty relative folder"));
    }

    let abs = safe_join(&ctx.config.knowledge_root, &rel_path)
        .map_err(|e| ToolError::invalid(e.to_string()))?;
    tokio::fs::create_dir_all(&abs)
        .await
        .map_err(|e| ToolError::internal(format!("Failed creating project folder: {e}")))?;

    let mut tx = ctx.pool.begin().await?;
    if set_default {
        sqlx::query("UPDATE projects SET is_default = FALSE")
            .execute(&mut *tx)
            .await?;
    }

    let row = sqlx::query(
        r#"
        INSERT INTO projects (name, rel_path, is_default)
        VALUES ($1, $2, $3)
        ON CONFLICT (name) DO NOTHING
        RETURNING id, name, rel_path, is_default
        "#,
    )
    .bind(name)
    .bind(&rel_path)
    .bind(set_default)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(row) = row else {
        return Err(ToolError::exists(format!("Project '{name}' already exists")));
    };
    tx.commit().await?;

    let proj = crate::sync::ProjectRecord {
        id: row.get("id"),
        name: row.get("name"),
        rel_path: row.get("rel_path"),
        is_default: row.get("is_default"),
    };
    let (indexed, _) = sync_project(ctx.pool, ctx.config, &proj).await?;

    Ok(json!({
        "name": proj.name,
        "path": proj.rel_path,
        "is_default": proj.is_default,
        "indexed_notes": indexed
    }))
}

pub async fn bm_project_delete(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    if !ctx.config.enable_project_delete {
        return Err(ToolError::forbidden(
            "Project deletion is disabled on this server (set BM_ENABLE_PROJECT_DELETE=true to allow)",
        ));
    }
    let name = arg_str(args, &["name", "project_name"])
        .ok_or_else(|| ToolError::invalid("`name` is required"))?;
    let delete_notes = arg_bool(args, &["delete_notes"], false);

    let proj = resolve_project(ctx.pool, Some(name))
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;
    if proj.is_default {
        return Err(ToolError::forbidden("Cannot delete the default project"));
    }

    sqlx::query("DELETE FROM projects WHERE id = $1")
        .bind(proj.id)
        .execute(ctx.pool)
        .await?;

    if delete_notes {
        let abs = project_disk_path(ctx.config, &proj)?;
        if abs.exists() {
            tokio::fs::remove_dir_all(&abs)
                .await
                .map_err(|e| ToolError::internal(format!("Failed deleting project files: {e}")))?;
        }
    }

    Ok(json!({
        "deleted": proj.name,
        "notes_deleted": delete_notes
    }))
}

pub async fn bm_recent(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let proj_name = arg_str(args, &["project"]);
    let proj = resolve_project(ctx.pool, proj_name)
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;

    let since_str = arg_str(args, &["since"]).unwrap_or("7d");
    let since_dt = parse_since(since_str)
        .ok_or_else(|| ToolError::invalid(format!("Invalid `since` value: {since_str}")))?;

    let page = arg_i64(args, &["page"], 1).max(1);
    let page_size = arg_i64(args, &["page_size", "limit"], 10).clamp(1, 100);
    let offset = (page - 1) * page_size;

    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM entities WHERE project_id = $1 AND updated_at >= $2",
    )
    .bind(proj.id)
    .bind(since_dt)
    .fetch_one(ctx.pool)
    .await?;

    let rows = sqlx::query(
        r#"
        SELECT file_path, title, permalink, note_type, tags, updated_at
        FROM entities
        WHERE project_id = $1 AND updated_at >= $2
        ORDER BY updated_at DESC
        LIMIT $3 OFFSET $4
        "#,
    )
    .bind(proj.id)
    .bind(since_dt)
    .bind(page_size)
    .bind(offset)
    .fetch_all(ctx.pool)
    .await?;

    let results: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let updated: DateTime<Utc> = r.get("updated_at");
            json!({
                "file_path": r.get::<String, _>("file_path"),
                "title": r.get::<String, _>("title"),
                "permalink": r.get::<String, _>("permalink"),
                "type": r.get::<String, _>("note_type"),
                "tags": r.get::<Vec<String>, _>("tags"),
                "updated_at": updated.to_rfc3339(),
            })
        })
        .collect();

    Ok(json!({
        "project": proj.name,
        "since": since_str,
        "page": page,
        "page_size": page_size,
        "total": total,
        "has_more": offset + (results.len() as i64) < total,
        "results": results
    }))
}
