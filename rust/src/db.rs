use anyhow::{Context, Result};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tracing::warn;

pub async fn connect_and_init(database_url: &str, max_connections: u32) -> Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .min_connections(1)
        .connect(database_url)
        .await
        .context("Failed to connect to PostgreSQL")?;

    init_schema(&pool).await?;
    Ok(pool)
}

pub async fn init_schema(pool: &PgPool) -> Result<()> {
    // Best-effort pg_trgm for substring/fuzzy fallback; core search uses built-in tsvector GIN.
    if let Err(err) = sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_trgm")
        .execute(pool)
        .await
    {
        warn!(%err, "pg_trgm extension not available or lacks privilege; continuing with built-in tsvector GIN");
    }

    let statements = [
        r#"
        CREATE TABLE IF NOT EXISTS projects (
            id SERIAL PRIMARY KEY,
            name TEXT UNIQUE NOT NULL,
            rel_path TEXT NOT NULL,
            is_default BOOLEAN NOT NULL DEFAULT FALSE,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )
        "#,
        r#"
        CREATE TABLE IF NOT EXISTS entities (
            id BIGSERIAL PRIMARY KEY,
            project_id INT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            file_path TEXT NOT NULL,
            title TEXT NOT NULL,
            permalink TEXT NOT NULL,
            note_type TEXT NOT NULL DEFAULT 'note',
            content TEXT NOT NULL,
            frontmatter JSONB NOT NULL DEFAULT '{}'::jsonb,
            tags TEXT[] NOT NULL DEFAULT '{}',
            checksum TEXT NOT NULL,
            file_size BIGINT NOT NULL DEFAULT 0,
            mtime_epoch BIGINT NOT NULL DEFAULT 0,
            search_vector TSVECTOR NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE(project_id, file_path)
        )
        "#,
        "CREATE INDEX IF NOT EXISTS idx_entities_project_permalink ON entities(project_id, permalink)",
        "CREATE INDEX IF NOT EXISTS idx_entities_project_type ON entities(project_id, note_type)",
        "CREATE INDEX IF NOT EXISTS idx_entities_updated_at ON entities(project_id, updated_at DESC)",
        "CREATE INDEX IF NOT EXISTS idx_entities_search_vector ON entities USING GIN(search_vector)",
        "CREATE INDEX IF NOT EXISTS idx_entities_frontmatter ON entities USING GIN(frontmatter)",
        "CREATE INDEX IF NOT EXISTS idx_entities_tags ON entities USING GIN(tags)",
        r#"
        CREATE TABLE IF NOT EXISTS observations (
            id BIGSERIAL PRIMARY KEY,
            entity_id BIGINT NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
            category TEXT NOT NULL,
            content TEXT NOT NULL,
            tags TEXT[] NOT NULL DEFAULT '{}',
            context TEXT,
            search_vector TSVECTOR NOT NULL
        )
        "#,
        "CREATE INDEX IF NOT EXISTS idx_observations_entity ON observations(entity_id)",
        "CREATE INDEX IF NOT EXISTS idx_observations_category ON observations(category)",
        "CREATE INDEX IF NOT EXISTS idx_observations_search_vector ON observations USING GIN(search_vector)",
        r#"
        CREATE TABLE IF NOT EXISTS relations (
            id BIGSERIAL PRIMARY KEY,
            from_entity_id BIGINT NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
            to_entity_id BIGINT REFERENCES entities(id) ON DELETE SET NULL,
            to_name TEXT NOT NULL,
            relation_type TEXT NOT NULL
        )
        "#,
        "CREATE INDEX IF NOT EXISTS idx_relations_from ON relations(from_entity_id)",
        "CREATE INDEX IF NOT EXISTS idx_relations_to ON relations(to_entity_id)",
        "CREATE INDEX IF NOT EXISTS idx_relations_to_name ON relations(LOWER(to_name))",
        r#"
        CREATE TABLE IF NOT EXISTS mcp_sessions (
            session_id TEXT PRIMARY KEY,
            auth_user TEXT NOT NULL,
            machine TEXT NOT NULL,
            agent TEXT NOT NULL,
            agent_version TEXT NOT NULL DEFAULT '',
            identity_source TEXT NOT NULL,
            user_agent TEXT NOT NULL DEFAULT '',
            connected_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            last_seen_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            call_count BIGINT NOT NULL DEFAULT 0,
            error_count BIGINT NOT NULL DEFAULT 0
        )
        "#,
        "CREATE INDEX IF NOT EXISTS idx_mcp_sessions_last_seen ON mcp_sessions(last_seen_at DESC)",
        r#"
        CREATE TABLE IF NOT EXISTS mcp_audit_logs (
            id BIGSERIAL PRIMARY KEY,
            occurred_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            session_id TEXT,
            auth_user TEXT NOT NULL,
            machine TEXT NOT NULL,
            agent TEXT NOT NULL,
            tool_name TEXT NOT NULL,
            project TEXT,
            target TEXT,
            status TEXT NOT NULL,
            error_code TEXT,
            duration_ms INT NOT NULL DEFAULT 0
        )
        "#,
        "CREATE INDEX IF NOT EXISTS idx_mcp_audit_logs_occurred ON mcp_audit_logs(occurred_at DESC)",
        "CREATE INDEX IF NOT EXISTS idx_mcp_audit_logs_identity ON mcp_audit_logs(machine, agent)",
        "CREATE INDEX IF NOT EXISTS idx_mcp_audit_logs_tool ON mcp_audit_logs(tool_name)",
    ];

    for sql in statements {
        sqlx::query(sql)
            .execute(pool)
            .await
            .with_context(|| format!("Failed executing schema migration: {sql}"))?;
    }

    Ok(())
}
