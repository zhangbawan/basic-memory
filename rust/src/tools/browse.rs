use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use globset::{Glob, GlobMatcher};
use serde_json::{Map, Value, json};
use sqlx::Row;

use crate::sync::{normalize_rel_path, project_disk_path, resolve_project};
use crate::tools::{
    ToolContext, ToolError, ToolResult, arg_i64, arg_str, arg_string_list, frontmatter_matches,
};

fn build_glob(pattern: Option<&str>) -> Result<Option<GlobMatcher>, ToolError> {
    let Some(p) = pattern else { return Ok(None) };
    let glob = Glob::new(p).map_err(|e| ToolError::invalid(format!("Invalid glob '{p}': {e}")))?;
    Ok(Some(glob.compile_matcher()))
}

pub async fn bm_list(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let proj = resolve_project(ctx.pool, arg_str(args, &["project"]))
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;

    let raw_path = arg_str(args, &["path", "dir_name", "folder"]).unwrap_or("/");
    let dir_prefix = normalize_rel_path(raw_path).map_err(|e| ToolError::invalid(e.to_string()))?;
    let glob = build_glob(arg_str(args, &["glob", "file_name_glob", "pattern"]))?;
    let sort = arg_str(args, &["sort"]).unwrap_or("name");
    let page = arg_i64(args, &["page"], 1).max(1) as usize;
    let page_size = arg_i64(args, &["page_size", "limit"], 10).clamp(1, 100) as usize;

    let rows = sqlx::query(
        r#"
        SELECT file_path, title, permalink, note_type, updated_at
        FROM entities
        WHERE project_id = $1
        "#,
    )
    .bind(proj.id)
    .fetch_all(ctx.pool)
    .await?;

    let mut folders: BTreeMap<String, String> = BTreeMap::new();
    let mut files: Vec<(String, String, String, String, DateTime<Utc>)> = Vec::new();

    // Also include empty folders on disk so newly created directories show up
    let disk_dir = if dir_prefix.is_empty() {
        project_disk_path(ctx.config, &proj)?
    } else {
        project_disk_path(ctx.config, &proj)?.join(&dir_prefix)
    };
    if let Ok(mut rd) = tokio::fs::read_dir(&disk_dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            if let Ok(ft) = entry.file_type().await
                && ft.is_dir()
            {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with('.') {
                    let full = if dir_prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{dir_prefix}/{name}")
                    };
                    folders.insert(name, full);
                }
            }
        }
    }

    for row in rows {
        let file_path: String = row.get("file_path");
        let rest = if dir_prefix.is_empty() {
            file_path.as_str()
        } else if let Some(r) = file_path.strip_prefix(&format!("{dir_prefix}/")) {
            r
        } else {
            continue;
        };

        if let Some((sub_dir, _)) = rest.split_once('/') {
            let full = if dir_prefix.is_empty() {
                sub_dir.to_string()
            } else {
                format!("{dir_prefix}/{sub_dir}")
            };
            folders.entry(sub_dir.to_string()).or_insert(full);
        } else {
            if let Some(ref g) = glob
                && !g.is_match(rest)
            {
                continue;
            }
            files.push((
                rest.to_string(),
                file_path,
                row.get("title"),
                row.get("permalink"),
                row.get("updated_at"),
            ));
        }
    }

    if sort == "updated_at" {
        files.sort_by(|a, b| b.4.cmp(&a.4).then_with(|| a.0.cmp(&b.0)));
    } else {
        files.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    }

    let mut nodes: Vec<Value> = Vec::with_capacity(folders.len() + files.len());
    for (name, path) in folders {
        nodes.push(json!({
            "name": name,
            "type": "folder",
            "path": path,
            "file_path": path,
        }));
    }
    for (name, file_path, title, permalink, updated_at) in files {
        nodes.push(json!({
            "name": name,
            "title": title,
            "type": "file",
            "file_path": file_path,
            "path": file_path,
            "permalink": permalink,
            "updated_at": updated_at.to_rfc3339(),
            "last_modified": updated_at.to_rfc3339(),
        }));
    }

    let total = nodes.len();
    let start = (page - 1) * page_size;
    let paged: Vec<Value> = nodes.into_iter().skip(start).take(page_size).collect();
    let has_more = start + paged.len() < total;

    Ok(json!({
        "project": proj.name,
        "path": if dir_prefix.is_empty() { "/".to_string() } else { dir_prefix },
        "page": page,
        "page_size": page_size,
        "total": total,
        "has_more": has_more,
        "nodes": paged
    }))
}

pub async fn bm_find(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let proj = resolve_project(ctx.pool, arg_str(args, &["project"]))
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;

    let raw_path = arg_str(args, &["path", "dir_name", "folder"]).unwrap_or("/");
    let dir_prefix = normalize_rel_path(raw_path).map_err(|e| ToolError::invalid(e.to_string()))?;
    let glob = build_glob(arg_str(args, &["name", "glob", "pattern"]))?;
    let filters = args.get("filters").and_then(|v| v.as_object());
    let fields = arg_string_list(args, &["fields"]);
    let depth = arg_i64(args, &["depth"], 10).clamp(1, 10) as usize;
    let page = arg_i64(args, &["page"], 1).max(1) as usize;
    let page_size = arg_i64(args, &["page_size", "limit"], 10).clamp(1, 100) as usize;

    let rows = sqlx::query(
        r#"
        SELECT file_path, title, permalink, note_type, frontmatter, tags, updated_at
        FROM entities
        WHERE project_id = $1
        ORDER BY file_path ASC
        "#,
    )
    .bind(proj.id)
    .fetch_all(ctx.pool)
    .await?;

    let mut matched = Vec::new();
    for row in rows {
        let file_path: String = row.get("file_path");
        let rest = if dir_prefix.is_empty() {
            file_path.as_str()
        } else if let Some(r) = file_path.strip_prefix(&format!("{dir_prefix}/")) {
            r
        } else {
            continue;
        };

        let rel_depth = rest.matches('/').count() + 1;
        if rel_depth > depth {
            continue;
        }

        let file_name = rest.rsplit('/').next().unwrap_or(rest);
        if let Some(ref g) = glob
            && !g.is_match(file_name)
            && !g.is_match(rest)
        {
            continue;
        }

        let fm: Value = row.get("frontmatter");
        if let Some(f) = filters
            && !frontmatter_matches(&fm, f)
        {
            continue;
        }

        let updated_at: DateTime<Utc> = row.get("updated_at");
        let mut entry = json!({
            "file_path": file_path,
            "title": row.get::<String, _>("title"),
            "permalink": row.get::<String, _>("permalink"),
            "type": row.get::<String, _>("note_type"),
            "tags": row.get::<Vec<String>, _>("tags"),
            "updated_at": updated_at.to_rfc3339(),
        });

        if !fields.is_empty() {
            let mut extracted = Map::new();
            for field in &fields {
                let mut cur = &fm;
                let mut ok = true;
                for seg in field.split('.') {
                    if let Some(next) = cur.get(seg) {
                        cur = next;
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    extracted.insert(field.clone(), cur.clone());
                }
            }
            entry["fields"] = Value::Object(extracted);
        }

        matched.push(entry);
    }

    let total = matched.len();
    let start = (page - 1) * page_size;
    let paged: Vec<Value> = matched.into_iter().skip(start).take(page_size).collect();

    Ok(json!({
        "project": proj.name,
        "path": if dir_prefix.is_empty() { "/".to_string() } else { dir_prefix },
        "page": page,
        "page_size": page_size,
        "total": total,
        "has_more": start + paged.len() < total,
        "results": paged
    }))
}
