use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sqlx::Row;

use crate::sync::{list_projects, normalize_rel_path, resolve_project};
use crate::tokenizer::tokenize_for_query;
use crate::tools::{
    ToolContext, ToolError, ToolResult, arg_bool, arg_i64, arg_str, arg_string_list,
    frontmatter_matches, parse_since, resolve_entity,
};

fn build_excerpt(content: &str, query: &str, max_chars: usize) -> String {
    let lower_q: Vec<String> = query
        .split_whitespace()
        .map(|s| s.to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "---" {
            continue;
        }
        let lower_line = trimmed.to_lowercase();
        if lower_q.iter().any(|term| lower_line.contains(term)) {
            return trimmed.chars().take(max_chars).collect();
        }
    }
    content
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && *l != "---")
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

fn extract_matching_lines(
    content: &str,
    query: &str,
    context_lines: usize,
    max_matches: usize,
) -> Vec<Value> {
    let lines: Vec<&str> = content.lines().collect();
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|s| s.to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let mut hits = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let lower = line.to_lowercase();
        if terms.is_empty() || terms.iter().any(|t| lower.contains(t)) {
            let start = idx.saturating_sub(context_lines);
            let end = (idx + context_lines + 1).min(lines.len());
            hits.push(json!({
                "line": idx + 1,
                "text": *line,
                "context": lines[start..end].join("\n"),
            }));
            if hits.len() >= max_matches {
                break;
            }
        }
    }
    hits
}

pub async fn bm_search(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let query = arg_str(args, &["query"]).unwrap_or("");
    let all_projects = arg_bool(args, &["all_projects", "search_all_projects"], false);
    let projects_arg = arg_string_list(args, &["projects"]);
    let single_project = arg_str(args, &["project"]);

    let target_projects = if all_projects {
        list_projects(ctx.pool).await?
    } else if !projects_arg.is_empty() {
        let mut out = Vec::new();
        for p in projects_arg {
            out.push(
                resolve_project(ctx.pool, Some(&p))
                    .await
                    .map_err(|e| ToolError::not_found(e.to_string()))?,
            );
        }
        out
    } else {
        vec![
            resolve_project(ctx.pool, single_project)
                .await
                .map_err(|e| ToolError::not_found(e.to_string()))?,
        ]
    };

    let project_ids: Vec<i32> = target_projects.iter().map(|p| p.id).collect();
    let proj_name_map: std::collections::HashMap<i32, String> = target_projects
        .iter()
        .map(|p| (p.id, p.name.clone()))
        .collect();

    // Single-note line search fast path
    if let Some(ident) = arg_str(args, &["identifier", "file_path"]) {
        let proj = &target_projects[0];
        let entity = resolve_entity(ctx.pool, proj.id, ident)
            .await?
            .ok_or_else(|| ToolError::not_found(format!("Note not found: {ident}")))?;
        let ctx_lines = arg_i64(args, &["lines", "context_lines"], 1).clamp(0, 10) as usize;
        let max_matches = arg_i64(args, &["max_matches"], 10).clamp(1, 100) as usize;
        let matches = extract_matching_lines(&entity.content, query, ctx_lines, max_matches);
        return Ok(json!({
            "project": proj.name,
            "query": query,
            "total": matches.len(),
            "has_more": false,
            "results": [{
                "file_path": entity.file_path,
                "title": entity.title,
                "permalink": entity.permalink,
                "type": entity.note_type,
                "matches": matches,
                "updated_at": entity.updated_at.to_rfc3339(),
            }]
        }));
    }

    let path_prefix = match arg_str(args, &["path"]) {
        Some(p) => {
            let norm = normalize_rel_path(p).map_err(|e| ToolError::invalid(e.to_string()))?;
            if norm.is_empty() { None } else { Some(norm) }
        }
        None => None,
    };
    let note_types = arg_string_list(args, &["note_types", "note_type", "types"]);
    let categories = arg_string_list(args, &["categories", "category"]);
    let filters = args.get("filters").and_then(|v| v.as_object());
    let since_dt = match arg_str(args, &["since"]) {
        Some(s) => Some(
            parse_since(s).ok_or_else(|| ToolError::invalid(format!("Invalid `since`: {s}")))?,
        ),
        None => None,
    };
    let compact = arg_bool(args, &["compact"], false);
    let lines_opt = args
        .get("lines")
        .or_else(|| args.get("context_lines"))
        .and_then(|v| v.as_i64())
        .map(|n| n.clamp(0, 10) as usize);
    let max_matches = arg_i64(args, &["max_matches"], 10).clamp(1, 100) as usize;
    let page = arg_i64(args, &["page"], 1).max(1) as usize;
    let page_size = arg_i64(args, &["page_size", "limit"], 10).clamp(1, 100) as usize;

    let tokenized_query = tokenize_for_query(query);
    let like_pattern = format!("%{}%", query.trim());

    let rows = if tokenized_query.is_empty() {
        sqlx::query(
            r#"
            SELECT
                e.id, e.project_id, e.file_path, e.title, e.permalink, e.note_type,
                e.content, e.frontmatter, e.tags, e.updated_at,
                1.0::double precision AS score
            FROM entities e
            WHERE e.project_id = ANY($1)
            ORDER BY e.updated_at DESC
            LIMIT 500
            "#,
        )
        .bind(&project_ids)
        .fetch_all(ctx.pool)
        .await?
    } else {
        // Ranked full-text query using jieba-tokenized tsvector + ILIKE fallback for exact substrings
        sqlx::query(
            r#"
            WITH q AS (
                SELECT plainto_tsquery('simple', $2) AS tsq
            )
            SELECT
                e.id, e.project_id, e.file_path, e.title, e.permalink, e.note_type,
                e.content, e.frontmatter, e.tags, e.updated_at,
                (
                    CASE WHEN e.search_vector @@ q.tsq
                        THEN ts_rank_cd(e.search_vector, q.tsq, 32)::double precision
                        ELSE 0.0
                    END
                    + CASE WHEN LOWER(e.title) LIKE LOWER($3) THEN 1.5 ELSE 0.0 END
                    + CASE WHEN LOWER(e.file_path) LIKE LOWER($3) THEN 0.6 ELSE 0.0 END
                    + CASE WHEN e.content ILIKE $3 THEN 0.25 ELSE 0.0 END
                ) AS score
            FROM entities e, q
            WHERE e.project_id = ANY($1)
              AND (
                  e.search_vector @@ q.tsq
                  OR e.title ILIKE $3
                  OR e.file_path ILIKE $3
                  OR e.content ILIKE $3
              )
            ORDER BY score DESC, e.updated_at DESC
            LIMIT 500
            "#,
        )
        .bind(&project_ids)
        .bind(&tokenized_query)
        .bind(&like_pattern)
        .fetch_all(ctx.pool)
        .await?
    };

    // If categories filter is set, fetch matching entity_ids from observations
    let category_entity_ids: Option<std::collections::HashSet<i64>> = if !categories.is_empty() {
        let cat_lower: Vec<String> = categories.iter().map(|c| c.to_lowercase()).collect();
        let obs_ids: Vec<i64> = sqlx::query_scalar(
            r#"
            SELECT DISTINCT o.entity_id
            FROM observations o
            JOIN entities e ON e.id = o.entity_id
            WHERE e.project_id = ANY($1)
              AND LOWER(o.category) = ANY($2)
            "#,
        )
        .bind(&project_ids)
        .bind(&cat_lower)
        .fetch_all(ctx.pool)
        .await?;
        Some(obs_ids.into_iter().collect())
    } else {
        None
    };

    let mut filtered = Vec::new();
    for row in rows {
        let entity_id: i64 = row.get("id");
        let file_path: String = row.get("file_path");
        let note_type: String = row.get("note_type");
        let fm: Value = row.get("frontmatter");
        let updated_at: DateTime<Utc> = row.get("updated_at");

        if let Some(ref prefix) = path_prefix
            && !file_path.starts_with(&format!("{prefix}/"))
            && file_path != *prefix
        {
            continue;
        }
        if !note_types.is_empty()
            && !note_types.iter().any(|t| t.eq_ignore_ascii_case(&note_type))
        {
            continue;
        }
        if let Some(ref allowed_ids) = category_entity_ids
            && !allowed_ids.contains(&entity_id)
        {
            continue;
        }
        if let Some(since) = since_dt
            && updated_at < since
        {
            continue;
        }
        if let Some(f) = filters
            && !frontmatter_matches(&fm, f)
        {
            continue;
        }

        let pid: i32 = row.get("project_id");
        let title: String = row.get("title");
        let permalink: String = row.get("permalink");
        let content: String = row.get("content");
        let tags: Vec<String> = row.get("tags");
        let score: f64 = row.get("score");

        let mut item = json!({
            "project": proj_name_map.get(&pid).cloned().unwrap_or_default(),
            "file_path": file_path,
            "title": title,
            "permalink": permalink,
            "type": note_type,
            "tags": tags,
            "score": (score * 1000.0).round() / 1000.0,
            "updated_at": updated_at.to_rfc3339(),
        });

        if let Some(ctx_lines) = lines_opt {
            item["matches"] = Value::Array(extract_matching_lines(&content, query, ctx_lines, max_matches));
        } else if !compact {
            item["excerpt"] = Value::String(build_excerpt(&content, query, 220));
        }

        filtered.push(item);
    }

    let total = filtered.len();
    let start = (page - 1) * page_size;
    let paged: Vec<Value> = filtered.into_iter().skip(start).take(page_size).collect();

    Ok(json!({
        "query": query,
        "mode": "text",
        "page": page,
        "page_size": page_size,
        "total": total,
        "has_more": start + paged.len() < total,
        "results": paged
    }))
}
