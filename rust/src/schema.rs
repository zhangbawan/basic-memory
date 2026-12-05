use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

/// Minimal Picoschema engine supporting `bm_schema_validate`, `bm_schema_infer`, and `bm_schema_diff`.
/// Schemas are notes with `type: schema` and frontmatter `entity: <note_type>` + `schema: { field: spec }`.
pub async fn load_schema_for_type(
    pool: &PgPool,
    project_id: i32,
    note_type: &str,
) -> Result<Option<(String, Value)>> {
    let row = sqlx::query(
        r#"
        SELECT file_path, frontmatter
        FROM entities
        WHERE project_id = $1
          AND note_type = 'schema'
          AND (
              LOWER(COALESCE(frontmatter->>'entity', '')) = LOWER($2)
              OR LOWER(title) = LOWER($2)
          )
        LIMIT 1
        "#,
    )
    .bind(project_id)
    .bind(note_type)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(|r| (r.get("file_path"), r.get("frontmatter"))))
}

fn infer_value_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn is_optional_field(field_name: &str) -> (&str, bool) {
    if let Some(stripped) = field_name.strip_suffix('?') {
        (stripped, true)
    } else {
        (field_name, false)
    }
}

pub async fn validate_notes(
    pool: &PgPool,
    project_id: i32,
    note_type: Option<&str>,
    identifier: Option<&str>,
) -> Result<Value> {
    let rows = if let Some(id) = identifier {
        sqlx::query(
            r#"
            SELECT file_path, title, note_type, frontmatter
            FROM entities
            WHERE project_id = $1
              AND (file_path = $2 OR permalink = $2 OR LOWER(title) = LOWER($2))
            "#,
        )
        .bind(project_id)
        .bind(id)
        .fetch_all(pool)
        .await?
    } else if let Some(nt) = note_type {
        sqlx::query(
            "SELECT file_path, title, note_type, frontmatter FROM entities WHERE project_id = $1 AND LOWER(note_type) = LOWER($2)",
        )
        .bind(project_id)
        .bind(nt)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query(
            "SELECT file_path, title, note_type, frontmatter FROM entities WHERE project_id = $1 AND note_type != 'schema'",
        )
        .bind(project_id)
        .fetch_all(pool)
        .await?
    };

    let mut schema_cache: HashMap<String, Option<(String, Value)>> = HashMap::new();
    let mut results = Vec::new();
    let mut valid_count = 0usize;
    let mut invalid_count = 0usize;

    for row in rows {
        let file_path: String = row.get("file_path");
        let nt: String = row.get("note_type");
        let fm: Value = row.get("frontmatter");
        let fm_map = fm.as_object().cloned().unwrap_or_default();

        if !schema_cache.contains_key(&nt) {
            let loaded = load_schema_for_type(pool, project_id, &nt).await?;
            schema_cache.insert(nt.clone(), loaded);
        }

        let Some((schema_path, schema_fm)) = schema_cache.get(&nt).and_then(|o| o.as_ref()) else {
            results.push(json!({
                "file_path": file_path,
                "note_type": nt,
                "valid": true,
                "schema": null,
                "errors": [],
                "warnings": ["No schema note found for this note_type"]
            }));
            valid_count += 1;
            continue;
        };

        let mut errors = Vec::new();
        if let Some(fields) = schema_fm.get("schema").and_then(|v| v.as_object()) {
            for (raw_key, spec) in fields {
                let (key, optional) = is_optional_field(raw_key);
                match fm_map.get(key) {
                    None | Some(Value::Null) if !optional => {
                        errors.push(format!("Missing required field `{key}`"));
                    }
                    Some(val) if !val.is_null() => {
                        if let Some(spec_str) = spec.as_str() {
                            let expected = spec_str.split(',').next().unwrap_or("").trim();
                            let actual = infer_value_type(val);
                            let ok = match expected {
                                "" | "any" | "string" => actual == "string",
                                "number" | "integer" | "float" => actual == "number",
                                "boolean" | "bool" => actual == "boolean",
                                "array" | "list" => actual == "array",
                                "object" => actual == "object",
                                other if other.starts_with("enum(") && other.ends_with(')') => {
                                    let inner = &other[5..other.len() - 1];
                                    let allowed: Vec<&str> = inner.split('|').map(|s| s.trim()).collect();
                                    val.as_str().map(|s| allowed.contains(&s)).unwrap_or(false)
                                }
                                _ => true,
                            };
                            if !ok {
                                errors.push(format!(
                                    "Field `{key}` expected `{expected}`, got `{actual}`"
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let valid = errors.is_empty();
        if valid {
            valid_count += 1;
        } else {
            invalid_count += 1;
        }
        results.push(json!({
            "file_path": file_path,
            "note_type": nt,
            "schema": schema_path,
            "valid": valid,
            "errors": errors,
        }));
    }

    Ok(json!({
        "total": valid_count + invalid_count,
        "valid_count": valid_count,
        "invalid_count": invalid_count,
        "results": results
    }))
}

pub async fn infer_schema(
    pool: &PgPool,
    project_id: i32,
    note_type: &str,
    threshold: f64,
) -> Result<Value> {
    let rows = sqlx::query(
        "SELECT frontmatter FROM entities WHERE project_id = $1 AND LOWER(note_type) = LOWER($2)",
    )
    .bind(project_id)
    .bind(note_type)
    .fetch_all(pool)
    .await?;

    let total = rows.len();
    let mut field_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut field_types: HashMap<String, HashMap<&'static str, usize>> = HashMap::new();

    for row in &rows {
        let fm: Value = row.get("frontmatter");
        if let Some(map) = fm.as_object() {
            for (k, v) in map {
                if matches!(k.as_str(), "title" | "type" | "permalink") {
                    continue;
                }
                *field_counts.entry(k.clone()).or_insert(0) += 1;
                *field_types
                    .entry(k.clone())
                    .or_default()
                    .entry(infer_value_type(v))
                    .or_insert(0) += 1;
            }
        }
    }

    let mut suggested = Map::new();
    for (field, count) in &field_counts {
        let ratio = if total == 0 { 0.0 } else { *count as f64 / total as f64 };
        if ratio >= threshold {
            let dominant = field_types
                .get(field)
                .and_then(|m| m.iter().max_by_key(|(_, c)| **c).map(|(t, _)| *t))
                .unwrap_or("string");
            let key = if ratio >= 0.9 {
                field.clone()
            } else {
                format!("{field}?")
            };
            suggested.insert(key, Value::String(dominant.to_string()));
        }
    }

    Ok(json!({
        "note_type": note_type,
        "notes_analyzed": total,
        "threshold": threshold,
        "suggested_schema": suggested
    }))
}

pub async fn diff_schema(pool: &PgPool, project_id: i32, note_type: &str) -> Result<Value> {
    let schema = load_schema_for_type(pool, project_id, note_type).await?;
    let inferred = infer_schema(pool, project_id, note_type, 0.25).await?;

    let Some((schema_path, schema_fm)) = schema else {
        return Ok(json!({
            "note_type": note_type,
            "schema": null,
            "status": "no_schema",
            "inferred": inferred
        }));
    };

    let declared: HashMap<String, String> = schema_fm
        .get("schema")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let (clean, _) = is_optional_field(k);
                    (clean.to_string(), v.as_str().unwrap_or("string").to_string())
                })
                .collect()
        })
        .unwrap_or_default();

    let observed: HashMap<String, String> = inferred
        .get("suggested_schema")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let (clean, _) = is_optional_field(k);
                    (clean.to_string(), v.as_str().unwrap_or("string").to_string())
                })
                .collect()
        })
        .unwrap_or_default();

    let undeclared_fields: Vec<String> = observed
        .keys()
        .filter(|k| !declared.contains_key(*k))
        .cloned()
        .collect();
    let unused_fields: Vec<String> = declared
        .keys()
        .filter(|k| !observed.contains_key(*k))
        .cloned()
        .collect();

    Ok(json!({
        "note_type": note_type,
        "schema": schema_path,
        "notes_analyzed": inferred.get("notes_analyzed").and_then(|v| v.as_u64()).unwrap_or(0),
        "undeclared_fields": undeclared_fields,
        "unused_fields": unused_fields,
        "has_drift": !undeclared_fields.is_empty() || !unused_fields.is_empty()
    }))
}
