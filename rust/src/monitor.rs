use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgPool, Row};
use tokio::sync::RwLock;
use tracing::warn;

use crate::auth::ClientIdentity;
use crate::config::AppConfig;
use crate::sync::SyncMetrics;

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub db: bool,
    pub knowledge_root_ok: bool,
    pub uptime_secs: u64,
    pub version: &'static str,
}

#[derive(Debug, Serialize)]
pub struct ClientStat {
    pub machine: String,
    pub agent: String,
    pub auth_user: String,
    pub identity_source: String,
    pub sessions: i64,
    pub total_calls: i64,
    pub error_calls: i64,
    pub avg_duration_ms: f64,
    pub last_seen_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct ToolStat {
    pub tool_name: String,
    pub total_calls: i64,
    pub error_calls: i64,
    pub avg_duration_ms: f64,
}

#[derive(Debug, Serialize)]
pub struct AuditEntry {
    pub id: i64,
    pub occurred_at: DateTime<Utc>,
    pub auth_user: String,
    pub machine: String,
    pub agent: String,
    pub tool_name: String,
    pub project: Option<String>,
    pub target: Option<String>,
    pub status: String,
    pub error_code: Option<String>,
    pub duration_ms: i32,
}

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub server: ServerStatus,
    pub database: DatabaseStatus,
    pub index: IndexStatus,
    pub clients: Vec<ClientStat>,
    pub tools: Vec<ToolStat>,
    pub recent_calls: Vec<AuditEntry>,
}

#[derive(Debug, Serialize)]
pub struct ServerStatus {
    pub version: &'static str,
    pub uptime_secs: u64,
    pub started_at: DateTime<Utc>,
    pub rss_mib: Option<f64>,
    pub identity_mode: &'static str,
    pub audit_retention_days: i64,
}

#[derive(Debug, Serialize)]
pub struct DatabaseStatus {
    pub connected: bool,
    pub pool_size: u32,
    pub pool_idle: usize,
}

#[derive(Debug, Serialize)]
pub struct IndexStatus {
    pub projects: i64,
    pub notes: i64,
    pub observations: i64,
    pub relations: i64,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub last_sync_ms: u64,
    pub total_syncs: u64,
}

/// Read current process RSS in MiB (Linux `/proc/self/status`, returns None if unavailable).
pub fn read_process_rss_mib() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some((kb / 1024.0 * 100.0).round() / 100.0);
        }
    }
    None
}

pub async fn upsert_session(pool: &PgPool, session_id: &str, identity: &ClientIdentity) {
    let res = sqlx::query(
        r#"
        INSERT INTO mcp_sessions (
            session_id, auth_user, machine, agent, agent_version, identity_source, user_agent
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        ON CONFLICT (session_id) DO UPDATE SET
            machine = EXCLUDED.machine,
            agent = EXCLUDED.agent,
            agent_version = EXCLUDED.agent_version,
            identity_source = EXCLUDED.identity_source,
            last_seen_at = NOW()
        "#,
    )
    .bind(session_id)
    .bind(&identity.auth_user)
    .bind(&identity.machine)
    .bind(&identity.agent)
    .bind(&identity.agent_version)
    .bind(&identity.identity_source)
    .bind(&identity.user_agent)
    .execute(pool)
    .await;

    if let Err(err) = res {
        warn!(%err, "Failed upserting MCP session");
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn record_tool_call(
    pool: &PgPool,
    session_id: Option<&str>,
    identity: &ClientIdentity,
    tool_name: &str,
    project: Option<&str>,
    target: Option<&str>,
    is_error: bool,
    error_code: Option<&str>,
    duration_ms: i32,
) {
    let status = if is_error { "error" } else { "ok" };
    let safe_target = target.map(|s| s.chars().take(160).collect::<String>());

    if let Err(err) = sqlx::query(
        r#"
        INSERT INTO mcp_audit_logs (
            session_id, auth_user, machine, agent, tool_name, project, target, status, error_code, duration_ms
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
        "#,
    )
    .bind(session_id)
    .bind(&identity.auth_user)
    .bind(&identity.machine)
    .bind(&identity.agent)
    .bind(tool_name)
    .bind(project)
    .bind(safe_target)
    .bind(status)
    .bind(error_code)
    .bind(duration_ms)
    .execute(pool)
    .await
    {
        warn!(%err, "Failed inserting mcp_audit_logs row");
    }

    if let Some(sid) = session_id {
        let err_inc: i64 = if is_error { 1 } else { 0 };
        let _ = sqlx::query(
            r#"
            UPDATE mcp_sessions
            SET last_seen_at = NOW(),
                call_count = call_count + 1,
                error_count = error_count + $2
            WHERE session_id = $1
            "#,
        )
        .bind(sid)
        .bind(err_inc)
        .execute(pool)
        .await;
    }
}

pub fn spawn_audit_cleanup(pool: PgPool, retention_days: i64) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600 * 6));
        loop {
            interval.tick().await;
            let _ = sqlx::query(
                "DELETE FROM mcp_audit_logs WHERE occurred_at < NOW() - ($1::bigint * INTERVAL '1 day')",
            )
            .bind(retention_days)
            .execute(&pool)
            .await;
            let _ = sqlx::query(
                "DELETE FROM mcp_sessions WHERE last_seen_at < NOW() - ($1::bigint * INTERVAL '1 day')",
            )
            .bind(retention_days)
            .execute(&pool)
            .await;
        }
    });
}

pub async fn build_health(
    pool: &PgPool,
    config: &AppConfig,
    started_instant: Instant,
) -> HealthResponse {
    let db_ok = sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(pool)
        .await
        .is_ok();
    let knowledge_root_ok = config.knowledge_root.exists();
    HealthResponse {
        status: if db_ok && knowledge_root_ok { "ok" } else { "degraded" },
        db: db_ok,
        knowledge_root_ok,
        uptime_secs: started_instant.elapsed().as_secs(),
        version: env!("CARGO_PKG_VERSION"),
    }
}

pub async fn build_status(
    pool: &PgPool,
    config: &AppConfig,
    started_instant: Instant,
    started_at: DateTime<Utc>,
    sync_metrics: &Arc<RwLock<SyncMetrics>>,
) -> anyhow::Result<StatusResponse> {
    let db_ok = sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(pool)
        .await
        .is_ok();

    let counts = sqlx::query(
        r#"
        SELECT
            (SELECT COUNT(*) FROM projects) AS projects,
            (SELECT COUNT(*) FROM entities) AS notes,
            (SELECT COUNT(*) FROM observations) AS observations,
            (SELECT COUNT(*) FROM relations) AS relations
        "#,
    )
    .fetch_one(pool)
    .await?;

    let client_rows = sqlx::query(
        r#"
        WITH call_agg AS (
            SELECT
                machine,
                agent,
                auth_user,
                COUNT(*)::bigint AS total_calls,
                COUNT(*) FILTER (WHERE status = 'error')::bigint AS error_calls,
                COALESCE(AVG(duration_ms)::double precision, 0) AS avg_duration_ms,
                MAX(occurred_at) AS last_call_at
            FROM mcp_audit_logs
            GROUP BY machine, agent, auth_user
        ),
        sess_agg AS (
            SELECT
                machine,
                agent,
                auth_user,
                COUNT(*)::bigint AS sessions,
                MAX(identity_source) AS identity_source,
                MAX(last_seen_at) AS last_seen_at
            FROM mcp_sessions
            GROUP BY machine, agent, auth_user
        )
        SELECT
            COALESCE(c.machine, s.machine) AS machine,
            COALESCE(c.agent, s.agent) AS agent,
            COALESCE(c.auth_user, s.auth_user) AS auth_user,
            COALESCE(s.identity_source, 'fallback') AS identity_source,
            COALESCE(s.sessions, 0) AS sessions,
            COALESCE(c.total_calls, 0) AS total_calls,
            COALESCE(c.error_calls, 0) AS error_calls,
            COALESCE(c.avg_duration_ms, 0) AS avg_duration_ms,
            GREATEST(COALESCE(c.last_call_at, '1970-01-01'::timestamptz), COALESCE(s.last_seen_at, '1970-01-01'::timestamptz)) AS last_seen_at
        FROM call_agg c
        FULL OUTER JOIN sess_agg s
            ON c.machine = s.machine AND c.agent = s.agent AND c.auth_user = s.auth_user
        ORDER BY last_seen_at DESC
        LIMIT 50
        "#,
    )
    .fetch_all(pool)
    .await?;

    let clients = client_rows
        .into_iter()
        .map(|r| ClientStat {
            machine: r.get("machine"),
            agent: r.get("agent"),
            auth_user: r.get("auth_user"),
            identity_source: r.get("identity_source"),
            sessions: r.get("sessions"),
            total_calls: r.get("total_calls"),
            error_calls: r.get("error_calls"),
            avg_duration_ms: (r.get::<f64, _>("avg_duration_ms") * 10.0).round() / 10.0,
            last_seen_at: r.get("last_seen_at"),
        })
        .collect();

    let tool_rows = sqlx::query(
        r#"
        SELECT
            tool_name,
            COUNT(*)::bigint AS total_calls,
            COUNT(*) FILTER (WHERE status = 'error')::bigint AS error_calls,
            COALESCE(AVG(duration_ms)::double precision, 0) AS avg_duration_ms
        FROM mcp_audit_logs
        GROUP BY tool_name
        ORDER BY total_calls DESC
        LIMIT 30
        "#,
    )
    .fetch_all(pool)
    .await?;

    let tools = tool_rows
        .into_iter()
        .map(|r| ToolStat {
            tool_name: r.get("tool_name"),
            total_calls: r.get("total_calls"),
            error_calls: r.get("error_calls"),
            avg_duration_ms: (r.get::<f64, _>("avg_duration_ms") * 10.0).round() / 10.0,
        })
        .collect();

    let recent_rows = sqlx::query(
        r#"
        SELECT id, occurred_at, auth_user, machine, agent, tool_name, project, target, status, error_code, duration_ms
        FROM mcp_audit_logs
        ORDER BY id DESC
        LIMIT 30
        "#,
    )
    .fetch_all(pool)
    .await?;

    let recent_calls = recent_rows
        .into_iter()
        .map(|r| AuditEntry {
            id: r.get("id"),
            occurred_at: r.get("occurred_at"),
            auth_user: r.get("auth_user"),
            machine: r.get("machine"),
            agent: r.get("agent"),
            tool_name: r.get("tool_name"),
            project: r.get("project"),
            target: r.get("target"),
            status: r.get("status"),
            error_code: r.get("error_code"),
            duration_ms: r.get("duration_ms"),
        })
        .collect();

    let sm = sync_metrics.read().await.clone();

    Ok(StatusResponse {
        server: ServerStatus {
            version: env!("CARGO_PKG_VERSION"),
            uptime_secs: started_instant.elapsed().as_secs(),
            started_at,
            rss_mib: read_process_rss_mib(),
            identity_mode: config.identity_mode.as_str(),
            audit_retention_days: config.audit_retention_days,
        },
        database: DatabaseStatus {
            connected: db_ok,
            pool_size: pool.size(),
            pool_idle: pool.num_idle(),
        },
        index: IndexStatus {
            projects: counts.get("projects"),
            notes: counts.get("notes"),
            observations: counts.get("observations"),
            relations: counts.get("relations"),
            last_sync_at: sm.last_sync_at,
            last_sync_ms: sm.last_sync_ms,
            total_syncs: sm.total_syncs,
        },
        clients,
        tools,
        recent_calls,
    })
}
