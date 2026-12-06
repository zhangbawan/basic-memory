mod auth;
mod config;
mod db;
mod manual;
mod markdown;
mod mcp;
mod monitor;
mod schema;
mod sync;
mod tokenizer;
mod tools;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use sqlx::PgPool;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::auth::{authenticate, check_same_origin};
use crate::config::AppConfig;
use crate::mcp::{SessionStore, handle_mcp_post};
use crate::monitor::{build_health, build_status, spawn_audit_cleanup};
use crate::sync::{SyncMetrics, ensure_default_project, spawn_file_watcher, sync_all_projects};

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<AppConfig>,
    pub pool: PgPool,
    pub sessions: SessionStore,
    pub sync_metrics: Arc<RwLock<SyncMetrics>>,
    pub started_instant: Instant,
    pub started_at: DateTime<Utc>,
}

const UI_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src data:; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "basic_memory_rust=info,warn".into()),
        )
        .init();

    let config = Arc::new(AppConfig::from_env()?);
    info!(
        bind = %config.bind_addr,
        knowledge_root = %config.knowledge_root.display(),
        ui_dir = %config.ui_dir.display(),
        auth_enabled = config.auth_enabled,
        identity_mode = config.identity_mode.as_str(),
        "Starting basic-memory-rust"
    );

    let pool = db::connect_and_init(&config.database_url, config.db_max_connections).await?;
    ensure_default_project(&pool, &config).await?;

    let sync_metrics = Arc::new(RwLock::new(SyncMetrics::default()));
    sync_all_projects(&pool, &config, &sync_metrics).await?;
    spawn_file_watcher(pool.clone(), config.clone(), sync_metrics.clone());
    spawn_audit_cleanup(pool.clone(), config.audit_retention_days);

    let state = AppState {
        config: config.clone(),
        pool,
        sessions: Arc::new(RwLock::new(HashMap::new())),
        sync_metrics,
        started_instant: Instant::now(),
        started_at: Utc::now(),
    };

    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(&config.bind_addr).await?;
    info!(addr = %config.bind_addr, "Listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/status", get(status_handler))
        .route("/ui/status", get(status_handler))
        .route("/ui", get(|| async { Redirect::permanent("/ui/") }))
        .route("/ui/", get(ui_index_handler))
        .route("/ui/mcp", post(ui_mcp_handler).fallback(method_forbidden))
        .route("/ui/{*file}", get(ui_static_handler))
        .route(
            "/mcp",
            post(mcp_post_handler)
                .delete(mcp_delete_handler)
                .get(mcp_get_handler),
        )
        .fallback(|| async { StatusCode::NOT_FOUND })
        .with_state(state)
}

async fn health_handler(State(state): State<AppState>) -> impl IntoResponse {
    let health = build_health(&state.pool, &state.config, state.started_instant).await;
    let code = if health.status == "ok" {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        code,
        [
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        serde_json::to_string(&health).unwrap_or_else(|_| "{}".into()),
    )
}

#[derive(Debug, Deserialize)]
struct StatusQuery {
    include_web_ui: Option<bool>,
}

async fn status_handler(
    State(state): State<AppState>,
    Query(query): Query<StatusQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, msg)) = authenticate(&headers, &state.config, true) {
        return auth_error_response(code, msg);
    }
    let include_web_ui = query.include_web_ui.unwrap_or(true);
    match build_status(
        &state.pool,
        &state.config,
        state.started_instant,
        state.started_at,
        &state.sync_metrics,
        include_web_ui,
    )
    .await
    {
        Ok(status) => {
            let mut resp = (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
                serde_json::to_string(&status).unwrap_or_else(|_| "{}".into()),
            )
                .into_response();
            apply_ui_security_headers(&mut resp);
            resp
        }
        Err(err) => {
            warn!(%err, "Failed building /status response");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed reading status").into_response()
        }
    }
}

async fn mcp_post_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let auth = match authenticate(&headers, &state.config, false) {
        Ok(a) => a,
        Err((code, msg)) => return auth_error_response(code, msg),
    };
    handle_mcp_post(
        &headers,
        &auth,
        &state.pool,
        &state.config,
        &state.sessions,
        &body,
        false,
    )
    .await
}

async fn mcp_delete_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err((code, msg)) = authenticate(&headers, &state.config, false) {
        return auth_error_response(code, msg);
    }
    if let Some(sid) = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) {
        state.sessions.write().await.remove(sid.trim());
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn mcp_get_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err((code, msg)) = authenticate(&headers, &state.config, false) {
        return auth_error_response(code, msg);
    }
    // Streamable HTTP spec: return 405 when server does not open standalone SSE notification streams on GET
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

async fn ui_mcp_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let auth = match authenticate(&headers, &state.config, true) {
        Ok(a) => a,
        Err((code, msg)) => return auth_error_response(code, msg),
    };
    if !check_same_origin(&headers, &state.config.allowed_origins) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut resp = handle_mcp_post(
        &headers,
        &auth,
        &state.pool,
        &state.config,
        &state.sessions,
        &body,
        true,
    )
    .await;
    apply_ui_security_headers(&mut resp);
    resp
}

async fn method_forbidden() -> StatusCode {
    StatusCode::FORBIDDEN
}

async fn ui_index_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    serve_ui_file(&state, &headers, "index.html").await
}

async fn ui_static_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(file): AxumPath<String>,
) -> Response {
    serve_ui_file(&state, &headers, &file).await
}

async fn serve_ui_file(state: &AppState, headers: &HeaderMap, rel: &str) -> Response {
    if let Err((code, msg)) = authenticate(headers, &state.config, true) {
        return auth_error_response(code, msg);
    }
    let clean = rel.trim_start_matches('/');
    if clean.is_empty() || clean.contains("..") || clean.contains('\\') {
        return StatusCode::NOT_FOUND.into_response();
    }

    let path: PathBuf = state.config.ui_dir.join(clean);
    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let content_type = match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    };

    let mut resp = (StatusCode::OK, [(header::CONTENT_TYPE, content_type)], bytes).into_response();
    apply_ui_security_headers(&mut resp);
    resp
}

fn apply_ui_security_headers(resp: &mut Response) {
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(UI_CSP));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
}

fn auth_error_response(code: StatusCode, msg: &'static str) -> Response {
    let mut resp = (code, msg).into_response();
    if code == StatusCode::UNAUTHORIZED {
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static(r#"Basic realm="Basic Memory""#),
        );
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    resp
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("Shutdown signal received");
}
