use serde_json::{Map, Value, json};

use crate::markdown::{
    apply_edit, extract_section_text, merge_frontmatter, parse_frontmatter_json,
    render_with_frontmatter, sha256_hex, split_frontmatter,
};
use crate::sync::{
    index_note_file, normalize_rel_path, project_disk_path, resolve_project,
    resolve_project_relations, safe_join, sync_project,
};
use crate::tools::{
    ToolContext, ToolError, ToolResult, arg_bool, arg_i64, arg_str, arg_str_raw, arg_string_list,
    clean_identifier, resolve_entity,
};

pub async fn bm_read(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let raw_id = arg_str(args, &["identifier", "file_path", "path", "url"])
        .ok_or_else(|| ToolError::invalid("`identifier` is required"))?;
    let proj = resolve_project(ctx.pool, arg_str(args, &["project"]))
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;

    let entity = resolve_entity(ctx.pool, proj.id, raw_id)
        .await?
        .ok_or_else(|| ToolError::not_found(format!("Note not found: {raw_id}")))?;

    let include_content = arg_bool(args, &["include_content"], true);
    let include_frontmatter = arg_bool(args, &["include_frontmatter"], true);
    let section = arg_str(args, &["section"]);
    let start_line = args.get("start_line").and_then(|v| v.as_u64()).map(|n| n.max(1) as usize);
    let end_line = args.get("end_line").and_then(|v| v.as_u64()).map(|n| n.max(1) as usize);
    let max_tokens = args.get("max_tokens").and_then(|v| v.as_u64()).map(|n| n as usize);

    let mut result = json!({
        "project": proj.name,
        "title": entity.title,
        "file_path": entity.file_path,
        "permalink": entity.permalink,
        "type": entity.note_type,
        "tags": entity.tags,
        "checksum": entity.checksum,
        "updated_at": entity.updated_at.to_rfc3339(),
        "partial": false,
    });

    if !include_content {
        return Ok(result);
    }

    let mut text = if let Some(sel) = section {
        result["partial"] = Value::Bool(true);
        result["section"] = Value::String(sel.to_string());
        extract_section_text(&entity.content, sel).map_err(|e| ToolError::not_found(e.to_string()))?
    } else if !include_frontmatter {
        let (_, body) = split_frontmatter(&entity.content);
        body.to_string()
    } else {
        entity.content.clone()
    };

    if start_line.is_some() || end_line.is_some() {
        let (sliced, s, e, total_lines) = {
            let all_lines: Vec<&str> = text.lines().collect();
            let total = all_lines.len();
            let s = start_line.unwrap_or(1).saturating_sub(1).min(total);
            let e = end_line.unwrap_or(total).min(total);
            let slice = if s < e { all_lines[s..e].join("\n") } else { String::new() };
            (slice, s, e, total)
        };
        text = sliced;
        result["partial"] = Value::Bool(true);
        result["start_line"] = json!(s + 1);
        result["end_line"] = json!(e);
        result["total_lines"] = json!(total_lines);
    }

    if let Some(budget) = max_tokens {
        // Approximate 3 chars per token (safe for mixed CJK/ASCII)
        let char_budget = budget.saturating_mul(3);
        if text.chars().count() > char_budget {
            let truncated: String = text.chars().take(char_budget).collect();
            let consumed_lines = truncated.lines().count();
            text = truncated;
            result["partial"] = Value::Bool(true);
            result["next_start_line"] = json!(consumed_lines + 1);
        }
    }

    result["content"] = Value::String(text);
    Ok(result)
}

pub async fn bm_write(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let raw_content = arg_str_raw(args, &["content"])
        .ok_or_else(|| ToolError::invalid("`content` is required"))?;
    let proj = resolve_project(ctx.pool, arg_str(args, &["project"]))
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;

    let rel_file_path = if let Some(ident) = arg_str(args, &["identifier", "file_path", "path"]) {
        let mut p = normalize_rel_path(&clean_identifier(ident))
            .map_err(|e| ToolError::invalid(e.to_string()))?;
        if p.is_empty() {
            return Err(ToolError::invalid("`identifier` must not be empty"));
        }
        if !p.to_lowercase().ends_with(".md") {
            p.push_str(".md");
        }
        p
    } else if let Some(title) = arg_str(args, &["title"]) {
        let dir = arg_str(args, &["directory", "folder", "dir"]).unwrap_or("");
        let clean_dir = normalize_rel_path(dir).map_err(|e| ToolError::invalid(e.to_string()))?;
        let safe_name = sanitize_filename(title);
        if clean_dir.is_empty() {
            format!("{safe_name}.md")
        } else {
            format!("{clean_dir}/{safe_name}.md")
        }
    } else {
        return Err(ToolError::invalid("Provide either `identifier` or `title`"));
    };

    let proj_root = project_disk_path(ctx.config, &proj)?;
    let abs_path = safe_join(&proj_root, &rel_file_path)
        .map_err(|e| ToolError::invalid(e.to_string()))?;

    let expected_checksum = arg_str(args, &["expected_checksum"]);
    let overwrite = args
        .get("overwrite")
        .and_then(|v| v.as_bool())
        .unwrap_or(expected_checksum.is_some());

    let existing_bytes = tokio::fs::read(&abs_path).await.ok();
    let existing_fm = if let Some(ref bytes) = existing_bytes {
        let cur_checksum = sha256_hex(bytes);
        if let Some(exp) = expected_checksum {
            if exp != cur_checksum {
                return Err(ToolError::conflict(format!(
                    "Checksum mismatch for '{rel_file_path}': expected {exp}, current {cur_checksum}"
                )));
            }
        } else if !overwrite {
            return Err(ToolError::exists(format!(
                "Note '{rel_file_path}' already exists; pass overwrite=true or expected_checksum to replace"
            )));
        }
        let txt = String::from_utf8_lossy(bytes);
        let (fm_s, _) = split_frontmatter(&txt);
        parse_frontmatter_json(fm_s)
    } else {
        if let Some(exp) = expected_checksum {
            return Err(ToolError::conflict(format!(
                "Note '{rel_file_path}' does not exist (expected checksum {exp})"
            )));
        }
        Value::Object(Map::new())
    };

    // Merge incoming frontmatter + title + note_type + tags + metadata
    let (new_fm_str, new_body) = split_frontmatter(raw_content);
    let new_fm = parse_frontmatter_json(new_fm_str);
    let mut merged = match existing_fm {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    if let Value::Object(new_map) = new_fm {
        for (k, v) in new_map {
            merged.insert(k, v);
        }
    }
    if let Some(title) = arg_str(args, &["title"])
        && !merged.contains_key("title")
    {
        merged.insert("title".into(), Value::String(title.to_string()));
    }
    if let Some(nt) = arg_str(args, &["note_type"])
        && !merged.contains_key("type")
    {
        merged.insert("type".into(), Value::String(nt.to_string()));
    }
    let tags = arg_string_list(args, &["tags"]);
    if !tags.is_empty() {
        merged.insert(
            "tags".into(),
            Value::Array(tags.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(meta) = args.get("metadata").and_then(|v| v.as_object()) {
        let merged_val = merge_frontmatter(&Value::Object(merged), meta);
        merged = merged_val.as_object().cloned().unwrap_or_default();
    }

    let final_text = if merged.is_empty() {
        raw_content.to_string()
    } else {
        render_with_frontmatter(&Value::Object(merged), new_body)
            .map_err(|e| ToolError::internal(e.to_string()))?
    };

    if let Some(parent) = abs_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| ToolError::internal(format!("Failed creating directory: {e}")))?;
    }
    tokio::fs::write(&abs_path, final_text.as_bytes())
        .await
        .map_err(|e| ToolError::internal(format!("Failed writing file: {e}")))?;

    index_note_file(ctx.pool, proj.id, &rel_file_path, &abs_path).await?;
    resolve_project_relations(ctx.pool, proj.id).await?;

    let new_checksum = sha256_hex(final_text.as_bytes());
    Ok(json!({
        "action": if existing_bytes.is_some() { "updated" } else { "created" },
        "project": proj.name,
        "file_path": rel_file_path,
        "checksum": new_checksum,
    }))
}

pub async fn bm_edit(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let raw_id = arg_str(args, &["identifier", "file_path", "path"])
        .ok_or_else(|| ToolError::invalid("`identifier` is required"))?;
    let command = arg_str(args, &["command", "operation"])
        .ok_or_else(|| ToolError::invalid("`command` is required"))?;
    let proj = resolve_project(ctx.pool, arg_str(args, &["project"]))
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;

    let entity = resolve_entity(ctx.pool, proj.id, raw_id)
        .await?
        .ok_or_else(|| ToolError::not_found(format!("Note not found: {raw_id}")))?;

    let proj_root = project_disk_path(ctx.config, &proj)?;
    let abs_path = safe_join(&proj_root, &entity.file_path)?;
    let disk_bytes = tokio::fs::read(&abs_path)
        .await
        .map_err(|e| ToolError::not_found(format!("Note missing on disk: {e}")))?;
    let cur_checksum = sha256_hex(&disk_bytes);

    if let Some(exp) = arg_str(args, &["expected_checksum"])
        && exp != cur_checksum
    {
        return Err(ToolError::conflict(format!(
            "Checksum mismatch for '{}': expected {exp}, current {cur_checksum}",
            entity.file_path
        )));
    }

    let content = arg_str_raw(
        args,
        &["content", "new_string", "new_content", "replacement", "replace_with"],
    );
    let section = arg_str(args, &["section", "heading", "section_heading"]);
    let find_text = arg_str_raw(
        args,
        &["find_text", "old_string", "find", "old_text", "old_content", "search"],
    );
    let expected_replacements = arg_i64(args, &["expected_replacements"], 1).max(1) as usize;
    let replace_subsections = arg_bool(args, &["replace_subsections"], true);
    let metadata = args.get("metadata").and_then(|v| v.as_object());

    let raw_text = String::from_utf8_lossy(&disk_bytes);
    let updated = apply_edit(
        &raw_text,
        command,
        content,
        section,
        find_text,
        expected_replacements,
        replace_subsections,
        metadata,
    )
    .map_err(|e| ToolError::invalid(e.to_string()))?;

    tokio::fs::write(&abs_path, updated.as_bytes())
        .await
        .map_err(|e| ToolError::internal(format!("Failed writing edited note: {e}")))?;

    index_note_file(ctx.pool, proj.id, &entity.file_path, &abs_path).await?;
    resolve_project_relations(ctx.pool, proj.id).await?;

    let new_checksum = sha256_hex(updated.as_bytes());
    Ok(json!({
        "action": "edited",
        "command": command,
        "project": proj.name,
        "file_path": entity.file_path,
        "checksum": new_checksum,
    }))
}

pub async fn bm_move(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let raw_dest = arg_str(args, &["destination", "destination_path", "destination_folder", "to", "new_path"])
        .ok_or_else(|| ToolError::invalid("`destination` is required"))?;
    let src_proj = resolve_project(ctx.pool, arg_str(args, &["project"]))
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;
    let dst_proj = match arg_str(args, &["destination_project"]) {
        Some(dp) => resolve_project(ctx.pool, Some(dp))
            .await
            .map_err(|e| ToolError::not_found(e.to_string()))?,
        None => src_proj.clone(),
    };

    let src_root = project_disk_path(ctx.config, &src_proj)?;
    let dst_root = project_disk_path(ctx.config, &dst_proj)?;
    let dest_is_dir_hint = raw_dest.ends_with('/');
    let norm_dest = normalize_rel_path(raw_dest).map_err(|e| ToolError::invalid(e.to_string()))?;

    if let Some(ident) = arg_str(args, &["identifier", "file_path"]) {
        let entity = resolve_entity(ctx.pool, src_proj.id, ident)
            .await?
            .ok_or_else(|| ToolError::not_found(format!("Note not found: {ident}")))?;
        let src_abs = safe_join(&src_root, &entity.file_path)?;

        if let Some(exp) = arg_str(args, &["expected_checksum"]) {
            let cur = sha256_hex(&tokio::fs::read(&src_abs).await.map_err(|e| ToolError::not_found(e.to_string()))?);
            if exp != cur {
                return Err(ToolError::conflict(format!(
                    "Checksum mismatch: expected {exp}, current {cur}"
                )));
            }
        }

        let file_name = entity.file_path.rsplit('/').next().unwrap_or(&entity.file_path);
        let final_rel = if dest_is_dir_hint || norm_dest.is_empty() {
            if norm_dest.is_empty() {
                file_name.to_string()
            } else {
                format!("{norm_dest}/{file_name}")
            }
        } else if !norm_dest.to_lowercase().ends_with(".md") {
            format!("{norm_dest}.md")
        } else {
            norm_dest
        };

        let dst_abs = safe_join(&dst_root, &final_rel)?;
        if dst_abs.exists() {
            return Err(ToolError::exists(format!("Destination already exists: {final_rel}")));
        }
        if let Some(parent) = dst_abs.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| ToolError::internal(e.to_string()))?;
        }
        tokio::fs::rename(&src_abs, &dst_abs)
            .await
            .map_err(|e| ToolError::internal(format!("Failed moving note: {e}")))?;

        sqlx::query("DELETE FROM entities WHERE id = $1")
            .bind(entity.id)
            .execute(ctx.pool)
            .await?;
        index_note_file(ctx.pool, dst_proj.id, &final_rel, &dst_abs).await?;
        resolve_project_relations(ctx.pool, dst_proj.id).await?;

        return Ok(json!({
            "action": "moved",
            "from": entity.file_path,
            "to": final_rel,
            "project": dst_proj.name
        }));
    }

    if let Some(dir) = arg_str(args, &["path", "dir_name", "folder"]) {
        let norm_src = normalize_rel_path(dir).map_err(|e| ToolError::invalid(e.to_string()))?;
        if norm_src.is_empty() {
            return Err(ToolError::invalid("Cannot move project root"));
        }
        let src_abs = safe_join(&src_root, &norm_src)?;
        if !src_abs.is_dir() {
            return Err(ToolError::not_found(format!("Directory not found: {norm_src}")));
        }
        let folder_name = norm_src.rsplit('/').next().unwrap_or(&norm_src);
        let final_rel = if dest_is_dir_hint {
            format!("{norm_dest}/{folder_name}")
        } else {
            norm_dest
        };
        let dst_abs = safe_join(&dst_root, &final_rel)?;
        if dst_abs.exists() {
            return Err(ToolError::exists(format!("Destination already exists: {final_rel}")));
        }
        if let Some(parent) = dst_abs.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| ToolError::internal(e.to_string()))?;
        }
        tokio::fs::rename(&src_abs, &dst_abs)
            .await
            .map_err(|e| ToolError::internal(format!("Failed moving directory: {e}")))?;

        sync_project(ctx.pool, ctx.config, &src_proj).await?;
        if dst_proj.id != src_proj.id {
            sync_project(ctx.pool, ctx.config, &dst_proj).await?;
        }
        return Ok(json!({
            "action": "moved_directory",
            "from": norm_src,
            "to": final_rel,
            "project": dst_proj.name
        }));
    }

    Err(ToolError::invalid("Provide either `identifier` (note) or `path` (directory)"))
}

pub async fn bm_delete(ctx: &ToolContext<'_>, args: &Map<String, Value>) -> ToolResult {
    let proj = resolve_project(ctx.pool, arg_str(args, &["project"]))
        .await
        .map_err(|e| ToolError::not_found(e.to_string()))?;
    let proj_root = project_disk_path(ctx.config, &proj)?;

    if let Some(ident) = arg_str(args, &["identifier", "file_path"]) {
        let entity = resolve_entity(ctx.pool, proj.id, ident)
            .await?
            .ok_or_else(|| ToolError::not_found(format!("Note not found: {ident}")))?;
        let abs = safe_join(&proj_root, &entity.file_path)?;

        if let Some(exp) = arg_str(args, &["expected_checksum"]) {
            let cur = sha256_hex(&tokio::fs::read(&abs).await.map_err(|e| ToolError::not_found(e.to_string()))?);
            if exp != cur {
                return Err(ToolError::conflict(format!(
                    "Checksum mismatch: expected {exp}, current {cur}"
                )));
            }
        }

        if abs.exists() {
            tokio::fs::remove_file(&abs)
                .await
                .map_err(|e| ToolError::internal(format!("Failed deleting file: {e}")))?;
        }
        sqlx::query("DELETE FROM entities WHERE id = $1")
            .bind(entity.id)
            .execute(ctx.pool)
            .await?;

        return Ok(json!({
            "action": "deleted",
            "project": proj.name,
            "file_path": entity.file_path
        }));
    }

    if let Some(dir) = arg_str(args, &["path", "dir_name", "folder"]) {
        if !arg_bool(args, &["recursive"], false) {
            return Err(ToolError::invalid("Deleting a directory requires `recursive: true`"));
        }
        let norm = normalize_rel_path(dir).map_err(|e| ToolError::invalid(e.to_string()))?;
        if norm.is_empty() {
            return Err(ToolError::forbidden("Cannot delete project root directory"));
        }
        let abs = safe_join(&proj_root, &norm)?;
        if !abs.is_dir() {
            return Err(ToolError::not_found(format!("Directory not found: {norm}")));
        }
        tokio::fs::remove_dir_all(&abs)
            .await
            .map_err(|e| ToolError::internal(format!("Failed deleting directory: {e}")))?;
        sync_project(ctx.pool, ctx.config, &proj).await?;

        return Ok(json!({
            "action": "deleted_directory",
            "project": proj.name,
            "path": norm
        }));
    }

    Err(ToolError::invalid("Provide either `identifier` (note) or `path` (directory)"))
}

fn sanitize_filename(title: &str) -> String {
    let cleaned: String = title
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            _ => c,
        })
        .collect();
    if cleaned.is_empty() {
        "untitled".to_string()
    } else {
        cleaned
    }
}
