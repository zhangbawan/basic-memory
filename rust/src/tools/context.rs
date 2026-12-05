use std::collections::{HashSet, VecDeque};

use chrono::{DateTime, Utc};
use globset::Glob;
use serde_json::{Map, Value, json};
use sqlx::Row;

use crate::sync::resolve_project;
use crate::tools::{
    ToolContext, ToolError, ToolResult, arg_bool, arg_i64, arg_str, clean_identifier, parse_since,
    resolve_entity,
};

pub async fn bm_context(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let raw_id = arg_str(args, &["identifier", "url"])
        .ok_or_else(|| ToolError::invalid("`identifier` is required"))?;
    let proj = resolve_project(ctx.pool, arg_str(args, &["project"]))
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;

    let depth = arg_i64(args, &["depth"], 1).clamp(1, 5) as usize;
    let max_related = arg_i64(args, &["max_related"], 10).clamp(0, 100) as usize;
    let compact = arg_bool(args, &["compact"], false);
    let page = arg_i64(args, &["page"], 1).max(1) as usize;
    let page_size = arg_i64(args, &["page_size", "limit", "per_page"], 10).clamp(1, 50) as usize;
    let since_dt = arg_str(args, &["since"]).and_then(parse_since);

    let cleaned = clean_identifier(raw_id);
    let is_pattern = cleaned.contains('*') || cleaned.contains('?');

    let mut root_ids: Vec<i64> = Vec::new();
    if is_pattern {
        let glob = Glob::new(&cleaned)
            .map_err(|e| ToolError::invalid(format!("Invalid pattern '{cleaned}': {e}")))?
            .compile_matcher();
        let rows = sqlx::query("SELECT id, file_path, permalink, updated_at FROM entities WHERE project_id = $1 ORDER BY updated_at DESC")
            .bind(proj.id)
            .fetch_all(ctx.pool)
            .await?;
        for r in rows {
            let fp: String = r.get("file_path");
            let pl: String = r.get("permalink");
            let upd: DateTime<Utc> = r.get("updated_at");
            if let Some(s) = since_dt
                && upd < s
            {
                continue;
            }
            if glob.is_match(&fp) || glob.is_match(&pl) {
                root_ids.push(r.get("id"));
            }
        }
    } else if let Some(ent) = resolve_entity(ctx.pool, proj.id, &cleaned).await? {
        root_ids.push(ent.id);
    }

    if root_ids.is_empty() {
        return Ok(json!({
            "project": proj.name,
            "identifier": raw_id,
            "depth": depth,
            "total": 0,
            "primary_results": [],
            "related_results": []
        }));
    }

    let total_roots = root_ids.len();
    let start = (page - 1) * page_size;
    let page_roots: Vec<i64> = root_ids.into_iter().skip(start).take(page_size).collect();

    // BFS relation traversal up to `depth` hops
    let mut visited: HashSet<i64> = page_roots.iter().copied().collect();
    let mut queue: VecDeque<(i64, usize)> = page_roots.iter().map(|&id| (id, 0)).collect();
    let mut related_ids: Vec<i64> = Vec::new();
    let mut edges: Vec<Value> = Vec::new();

    while let Some((cur_id, cur_depth)) = queue.pop_front() {
        if cur_depth >= depth || related_ids.len() >= max_related {
            break;
        }
        let rel_rows = sqlx::query(
            r#"
            SELECT r.from_entity_id, r.to_entity_id, r.to_name, r.relation_type,
                   src.file_path AS from_path, dst.file_path AS to_path
            FROM relations r
            JOIN entities src ON src.id = r.from_entity_id
            LEFT JOIN entities dst ON dst.id = r.to_entity_id
            WHERE r.from_entity_id = $1 OR r.to_entity_id = $1
            LIMIT 100
            "#,
        )
        .bind(cur_id)
        .fetch_all(ctx.pool)
        .await?;

        for r in rel_rows {
            let from_id: i64 = r.get("from_entity_id");
            let to_id: Option<i64> = r.get("to_entity_id");
            let to_name: String = r.get("to_name");
            let relation_type: String = r.get("relation_type");
            let from_path: String = r.get("from_path");
            let to_path: Option<String> = r.get("to_path");

            edges.push(json!({
                "from": from_path,
                "relation": relation_type,
                "to": to_path.unwrap_or(to_name),
            }));

            let neighbor = if from_id == cur_id { to_id } else { Some(from_id) };
            if let Some(nid) = neighbor
                && visited.insert(nid)
                && related_ids.len() < max_related
            {
                related_ids.push(nid);
                queue.push_back((nid, cur_depth + 1));
            }
        }
    }

    let primary_results = load_context_nodes(ctx.pool, &page_roots, compact).await?;
    let related_results = load_context_nodes(ctx.pool, &related_ids, compact).await?;

    Ok(json!({
        "project": proj.name,
        "identifier": raw_id,
        "depth": depth,
        "page": page,
        "page_size": page_size,
        "total": total_roots,
        "has_more": start + page_roots.len() < total_roots,
        "primary_results": primary_results,
        "related_results": related_results,
        "relations": edges,
    }))
}

async fn load_context_nodes(pool: &sqlx::PgPool, ids: &[i64], compact: bool) -> Result<Vec<Value>, ToolError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        r#"
        SELECT id, file_path, title, permalink, note_type, content, tags, updated_at
        FROM entities
        WHERE id = ANY($1)
        "#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id: i64 = row.get("id");
        let updated_at: DateTime<Utc> = row.get("updated_at");
        let mut node = json!({
            "file_path": row.get::<String, _>("file_path"),
            "title": row.get::<String, _>("title"),
            "permalink": row.get::<String, _>("permalink"),
            "type": row.get::<String, _>("note_type"),
            "tags": row.get::<Vec<String>, _>("tags"),
            "updated_at": updated_at.to_rfc3339(),
        });

        if !compact {
            let obs_rows = sqlx::query(
                "SELECT category, content, tags, context FROM observations WHERE entity_id = $1 ORDER BY id ASC",
            )
            .bind(id)
            .fetch_all(pool)
            .await?;
            let observations: Vec<Value> = obs_rows
                .into_iter()
                .map(|o| {
                    json!({
                        "category": o.get::<String, _>("category"),
                        "content": o.get::<String, _>("content"),
                        "tags": o.get::<Vec<String>, _>("tags"),
                        "context": o.get::<Option<String>, _>("context"),
                    })
                })
                .collect();
            node["observations"] = Value::Array(observations);
            let content: String = row.get("content");
            node["excerpt"] = Value::String(content.chars().take(600).collect());
        }
        out.push(node);
    }
    Ok(out)
}
