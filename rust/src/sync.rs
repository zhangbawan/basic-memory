use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use sqlx::{PgPool, Row};
use tokio::sync::RwLock;
use tracing::{error, info, warn};
use walkdir::WalkDir;

use crate::config::AppConfig;
use crate::markdown::{ParsedNote, parse_note};
use crate::tokenizer::tokenize_for_index;

#[derive(Debug, Clone)]
pub struct ProjectRecord {
    pub id: i32,
    pub name: String,
    pub rel_path: String,
    pub is_default: bool,
}

#[derive(Debug, Default, Clone)]
pub struct SyncMetrics {
    pub last_sync_at: Option<DateTime<Utc>>,
    pub last_sync_ms: u64,
    pub total_syncs: u64,
}

/// Safely join a user-supplied relative path under `base`, rejecting `..` escapes.
pub fn safe_join(base: &Path, rel: &str) -> Result<PathBuf> {
    let cleaned = rel.trim().trim_start_matches('/');
    let mut out = base.to_path_buf();
    for comp in Path::new(cleaned).components() {
        match comp {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("Path traversal is not allowed: {rel}");
            }
        }
    }
    Ok(out)
}

pub fn normalize_rel_path(rel: &str) -> Result<String> {
    let cleaned = rel.trim().replace('\\', "/");
    let cleaned = cleaned.trim_start_matches('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in cleaned.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            bail!("Path traversal is not allowed: {rel}");
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

pub fn is_ignored_path(rel_path: &str) -> bool {
    for part in rel_path.split('/') {
        if part.is_empty() {
            continue;
        }
        if part.starts_with('.') {
            return true;
        }
    }
    false
}

pub fn is_markdown_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("md"))
        .unwrap_or(false)
}

pub async fn ensure_default_project(pool: &PgPool, config: &AppConfig) -> Result<ProjectRecord> {
    let default_dir = safe_join(&config.knowledge_root, &config.default_project_dir)?;
    std::fs::create_dir_all(&default_dir)
        .with_context(|| format!("Failed to create default project dir: {}", default_dir.display()))?;

    let row = sqlx::query(
        r#"
        INSERT INTO projects (name, rel_path, is_default)
        VALUES ($1, $2, TRUE)
        ON CONFLICT (name) DO UPDATE SET rel_path = EXCLUDED.rel_path
        RETURNING id, name, rel_path, is_default
        "#,
    )
    .bind(&config.default_project)
    .bind(&config.default_project_dir)
    .fetch_one(pool)
    .await?;

    Ok(ProjectRecord {
        id: row.get("id"),
        name: row.get("name"),
        rel_path: row.get("rel_path"),
        is_default: row.get("is_default"),
    })
}

pub async fn list_projects(pool: &PgPool) -> Result<Vec<ProjectRecord>> {
    let rows = sqlx::query(
        "SELECT id, name, rel_path, is_default FROM projects ORDER BY is_default DESC, name ASC",
    )
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| ProjectRecord {
            id: r.get("id"),
            name: r.get("name"),
            rel_path: r.get("rel_path"),
            is_default: r.get("is_default"),
        })
        .collect())
}

pub async fn resolve_project(pool: &PgPool, name: Option<&str>) -> Result<ProjectRecord> {
    let row = if let Some(n) = name.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        // Handle optional "workspace/project" prefix by taking last segment if exact match fails
        let exact = sqlx::query(
            "SELECT id, name, rel_path, is_default FROM projects WHERE name = $1 LIMIT 1",
        )
        .bind(n)
        .fetch_optional(pool)
        .await?;
        match exact {
            Some(r) => r,
            None => {
                let short = n.rsplit('/').next().unwrap_or(n);
                sqlx::query(
                    "SELECT id, name, rel_path, is_default FROM projects WHERE name = $1 LIMIT 1",
                )
                .bind(short)
                .fetch_optional(pool)
                .await?
                .ok_or_else(|| anyhow!("Project not found: {n}"))?
            }
        }
    } else {
        sqlx::query(
            "SELECT id, name, rel_path, is_default FROM projects ORDER BY is_default DESC, id ASC LIMIT 1",
        )
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| anyhow!("No projects configured"))?
    };

    Ok(ProjectRecord {
        id: row.get("id"),
        name: row.get("name"),
        rel_path: row.get("rel_path"),
        is_default: row.get("is_default"),
    })
}

pub fn project_disk_path(config: &AppConfig, project: &ProjectRecord) -> Result<PathBuf> {
    safe_join(&config.knowledge_root, &project.rel_path)
}

/// Upsert one markdown file from disk into PostgreSQL.
pub async fn index_note_file(
    pool: &PgPool,
    project_id: i32,
    rel_file_path: &str,
    abs_path: &Path,
) -> Result<i64> {
    let raw_bytes = tokio::fs::read(abs_path)
        .await
        .with_context(|| format!("Failed reading note file {}", abs_path.display()))?;
    let meta = tokio::fs::metadata(abs_path).await?;
    let file_size = meta.len() as i64;
    let mtime_epoch = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let updated_at = DateTime::<Utc>::from_timestamp(mtime_epoch, 0).unwrap_or_else(Utc::now);

    let parsed = parse_note(rel_file_path, &raw_bytes);
    upsert_parsed_note(
        pool,
        project_id,
        rel_file_path,
        &String::from_utf8_lossy(&raw_bytes),
        &parsed,
        file_size,
        mtime_epoch,
        updated_at,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_parsed_note(
    pool: &PgPool,
    project_id: i32,
    rel_file_path: &str,
    raw_content: &str,
    parsed: &ParsedNote,
    file_size: i64,
    mtime_epoch: i64,
    updated_at: DateTime<Utc>,
) -> Result<i64> {
    let title_tokens = tokenize_for_index(&parsed.title);
    let tag_tokens = tokenize_for_index(&format!("{} {}", parsed.tags.join(" "), parsed.permalink));
    let body_tokens = tokenize_for_index(&parsed.body);

    let mut tx = pool.begin().await?;

    let row = sqlx::query(
        r#"
        INSERT INTO entities (
            project_id, file_path, title, permalink, note_type, content,
            frontmatter, tags, checksum, file_size, mtime_epoch,
            search_vector, updated_at
        )
        VALUES (
            $1, $2, $3, $4, $5, $6,
            $7, $8, $9, $10, $11,
            setweight(to_tsvector('simple', $12), 'A')
                || setweight(to_tsvector('simple', $13), 'B')
                || setweight(to_tsvector('simple', $14), 'C'),
            $15
        )
        ON CONFLICT (project_id, file_path) DO UPDATE SET
            title = EXCLUDED.title,
            permalink = EXCLUDED.permalink,
            note_type = EXCLUDED.note_type,
            content = EXCLUDED.content,
            frontmatter = EXCLUDED.frontmatter,
            tags = EXCLUDED.tags,
            checksum = EXCLUDED.checksum,
            file_size = EXCLUDED.file_size,
            mtime_epoch = EXCLUDED.mtime_epoch,
            search_vector = EXCLUDED.search_vector,
            updated_at = EXCLUDED.updated_at
        RETURNING id
        "#,
    )
    .bind(project_id)
    .bind(rel_file_path)
    .bind(&parsed.title)
    .bind(&parsed.permalink)
    .bind(&parsed.note_type)
    .bind(raw_content)
    .bind(&parsed.frontmatter)
    .bind(&parsed.tags)
    .bind(&parsed.checksum)
    .bind(file_size)
    .bind(mtime_epoch)
    .bind(&title_tokens)
    .bind(&tag_tokens)
    .bind(&body_tokens)
    .bind(updated_at)
    .fetch_one(&mut *tx)
    .await?;

    let entity_id: i64 = row.get("id");

    // Replace observations for this entity
    sqlx::query("DELETE FROM observations WHERE entity_id = $1")
        .bind(entity_id)
        .execute(&mut *tx)
        .await?;

    for obs in &parsed.observations {
        let obs_tokens = tokenize_for_index(&format!("{} {}", obs.category, obs.content));
        sqlx::query(
            r#"
            INSERT INTO observations (entity_id, category, content, tags, context, search_vector)
            VALUES ($1, $2, $3, $4, $5, to_tsvector('simple', $6))
            "#,
        )
        .bind(entity_id)
        .bind(&obs.category)
        .bind(&obs.content)
        .bind(&obs.tags)
        .bind(&obs.context)
        .bind(&obs_tokens)
        .execute(&mut *tx)
        .await?;
    }

    // Replace outgoing relations for this entity
    sqlx::query("DELETE FROM relations WHERE from_entity_id = $1")
        .bind(entity_id)
        .execute(&mut *tx)
        .await?;

    for rel in &parsed.relations {
        sqlx::query(
            r#"
            INSERT INTO relations (from_entity_id, to_name, relation_type)
            VALUES ($1, $2, $3)
            "#,
        )
        .bind(entity_id)
        .bind(&rel.to_name)
        .bind(&rel.relation_type)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(entity_id)
}

/// Resolve `relations.to_entity_id` within a project by matching title, permalink, or file_path.
pub async fn resolve_project_relations(pool: &PgPool, project_id: i32) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE relations r
        SET to_entity_id = target.id
        FROM entities src, entities target
        WHERE r.from_entity_id = src.id
          AND src.project_id = $1
          AND target.project_id = $1
          AND (
              LOWER(target.title) = LOWER(r.to_name)
              OR LOWER(target.permalink) = LOWER(r.to_name)
              OR LOWER(target.file_path) = LOWER(r.to_name)
              OR LOWER(target.file_path) = LOWER(r.to_name || '.md')
          )
        "#,
    )
    .bind(project_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn sync_project(pool: &PgPool, config: &AppConfig, project: &ProjectRecord) -> Result<(usize, usize)> {
    let root = project_disk_path(config, project)?;
    if !root.exists() {
        std::fs::create_dir_all(&root)?;
    }

    // Load existing (file_path -> (mtime_epoch, file_size)) to skip unchanged files
    let existing_rows = sqlx::query(
        "SELECT file_path, mtime_epoch, file_size FROM entities WHERE project_id = $1",
    )
    .bind(project.id)
    .fetch_all(pool)
    .await?;

    let mut existing: HashMap<String, (i64, i64)> = HashMap::with_capacity(existing_rows.len());
    for row in existing_rows {
        existing.insert(
            row.get::<String, _>("file_path"),
            (row.get::<i64, _>("mtime_epoch"), row.get::<i64, _>("file_size")),
        );
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut indexed_count = 0usize;

    for entry in WalkDir::new(&root).follow_links(false).into_iter().filter_map(|e| e.ok()) {
        if !entry.file_type().is_file() || !is_markdown_file(entry.path()) {
            continue;
        }
        let rel = match entry.path().strip_prefix(&root) {
            Ok(p) => p.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        if is_ignored_path(&rel) {
            continue;
        }
        seen.insert(rel.clone());

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let size = meta.len() as i64;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        if existing.get(&rel) == Some(&(mtime, size)) {
            continue;
        }

        if let Err(err) = index_note_file(pool, project.id, &rel, entry.path()).await {
            warn!(%err, file = %rel, "Failed indexing markdown note");
        } else {
            indexed_count += 1;
        }
    }

    // Remove deleted files from DB
    let mut removed_count = 0usize;
    for stale_path in existing.keys() {
        if !seen.contains(stale_path) {
            sqlx::query("DELETE FROM entities WHERE project_id = $1 AND file_path = $2")
                .bind(project.id)
                .bind(stale_path)
                .execute(pool)
                .await?;
            removed_count += 1;
        }
    }

    if indexed_count > 0 || removed_count > 0 {
        resolve_project_relations(pool, project.id).await?;
    }

    Ok((indexed_count, removed_count))
}

pub async fn sync_all_projects(
    pool: &PgPool,
    config: &AppConfig,
    metrics: &Arc<RwLock<SyncMetrics>>,
) -> Result<(usize, usize)> {
    let start = Instant::now();
    let projects = list_projects(pool).await?;
    let mut total_indexed = 0usize;
    let mut total_removed = 0usize;

    for project in &projects {
        let (idx, rem) = sync_project(pool, config, project).await?;
        total_indexed += idx;
        total_removed += rem;
    }

    let elapsed_ms = start.elapsed().as_millis() as u64;
    let mut m = metrics.write().await;
    m.last_sync_at = Some(Utc::now());
    m.last_sync_ms = elapsed_ms;
    m.total_syncs += 1;

    info!(
        projects = projects.len(),
        indexed = total_indexed,
        removed = total_removed,
        elapsed_ms,
        "Completed knowledge sync"
    );
    Ok((total_indexed, total_removed))
}

/// Spawn a debounced filesystem watcher that keeps PostgreSQL synchronized with disk edits.
pub fn spawn_file_watcher(
    pool: PgPool,
    config: Arc<AppConfig>,
    metrics: Arc<RwLock<SyncMetrics>>,
) {
    if !config.watch_enabled {
        return;
    }
    let watch_root = config.knowledge_root.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(16);

    std::thread::spawn(move || {
        let tx_cb = tx.clone();
        let watcher_res: notify::Result<RecommendedWatcher> =
            notify::recommended_watcher(move |res: notify::Result<Event>| {
                if let Ok(event) = res {
                    let is_mutation = matches!(
                        event.kind,
                        notify::EventKind::Create(_)
                            | notify::EventKind::Modify(_)
                            | notify::EventKind::Remove(_)
                    );
                    let touches_md = event
                        .paths
                        .iter()
                        .any(|p| is_markdown_file(p) || p.is_dir());
                    if is_mutation && touches_md {
                        let _ = tx_cb.try_send(());
                    }
                }
            });

        let mut watcher = match watcher_res {
            Ok(w) => w,
            Err(err) => {
                error!(%err, "Failed to initialize file watcher");
                return;
            }
        };

        if let Err(err) = watcher.watch(&watch_root, RecursiveMode::Recursive) {
            error!(%err, path = %watch_root.display(), "Failed watching knowledge root");
            return;
        }
        info!(path = %watch_root.display(), "Started filesystem watcher");
        // Keep watcher alive forever in this dedicated lightweight thread
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    });

    tokio::spawn(async move {
        while rx.recv().await.is_some() {
            // Debounce rapid bursts of writes (e.g., Syncthing or editor save)
            tokio::time::sleep(Duration::from_millis(800)).await;
            while rx.try_recv().is_ok() {}
            if let Err(err) = sync_all_projects(&pool, &config, &metrics).await {
                warn!(%err, "Background watch sync failed");
            }
        }
    });
}
