use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::auth::{AuthIdentity, ClientIdentity, extract_client_identity};
use crate::config::{AppConfig, IdentityMode};
use crate::monitor::{record_tool_call, upsert_session};
use crate::tools::{ToolContext, arg_str, dispatch_tool, extract_audit_target, tool_definitions};

const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

#[derive(Debug, Clone)]
pub struct SessionState {
    pub identity: ClientIdentity,
    pub protocol_version: String,
}

pub type SessionStore = Arc<RwLock<HashMap<String, SessionState>>>;

pub async fn handle_mcp_post(
    headers: &HeaderMap,
    auth: &AuthIdentity,
    pool: &PgPool,
    config: &Arc<AppConfig>,
    sessions: &SessionStore,
    body_bytes: &[u8],
    is_web_ui: bool,
) -> Response {
    let payload: Value = match serde_json::from_slice(body_bytes) {
        Ok(v) => v,
        Err(err) => {
            return jsonrpc_response(
                StatusCode::BAD_REQUEST,
                None,
                json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {"code": -32700, "message": format!("Parse error: {err}")}
                }),
                false,
            );
        }
    };

    let wants_sse = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|a| a.contains("text/event-stream") && !a.contains("application/json"))
        .unwrap_or(false);

    let incoming_sid = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let method = payload.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = payload.get("id").cloned();
    let params = payload
        .get("params")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    // Enforce strict identity header requirement if configured
    if config.identity_mode == IdentityMode::Require && !is_web_ui {
        let probe = extract_client_identity(headers, auth, None, None, false);
        if probe.identity_source != "header" {
            return jsonrpc_response(
                StatusCode::BAD_REQUEST,
                incoming_sid.as_deref(),
                json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "error": {
                        "code": -32600,
                        "message": "Server requires X-BM-Machine and X-BM-Agent headers"
                    }
                }),
                wants_sse,
            );
        }
    }

    match method {
        "initialize" => {
            let requested_ver = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2025-11-25");
            let negotiated = if SUPPORTED_VERSIONS.contains(&requested_ver) {
                requested_ver.to_string()
            } else {
                SUPPORTED_VERSIONS[0].to_string()
            };

            let client_info = params.get("clientInfo").and_then(|v| v.as_object());
            let ci_name = client_info.and_then(|m| m.get("name")).and_then(|v| v.as_str());
            let ci_ver = client_info.and_then(|m| m.get("version")).and_then(|v| v.as_str());
            let identity = extract_client_identity(headers, auth, ci_name, ci_ver, is_web_ui);

            let sid = Uuid::new_v4().to_string();
            sessions.write().await.insert(
                sid.clone(),
                SessionState {
                    identity: identity.clone(),
                    protocol_version: negotiated.clone(),
                },
            );
            upsert_session(pool, &sid, &identity).await;

            let resp = json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "result": {
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "basic-memory-rust",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": "Basic Memory (Rust) MCP server. Pass X-BM-Machine and X-BM-Agent headers so audit monitoring attributes requests accurately."
                }
            });
            jsonrpc_response(StatusCode::OK, Some(&sid), resp, wants_sse)
        }

        "notifications/initialized" | "notifications/cancelled" => {
            let mut resp = StatusCode::ACCEPTED.into_response();
            if let Some(sid) = incoming_sid
                && let Ok(hv) = HeaderValue::from_str(&sid)
            {
                resp.headers_mut().insert("mcp-session-id", hv);
            }
            resp
        }

        "ping" => jsonrpc_response(
            StatusCode::OK,
            incoming_sid.as_deref(),
            json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "result": {}
            }),
            wants_sse,
        ),

        "tools/list" => jsonrpc_response(
            StatusCode::OK,
            incoming_sid.as_deref(),
            json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "result": {
                    "tools": tool_definitions()
                }
            }),
            wants_sse,
        ),

        "tools/call" => {
            let tool_name = match params.get("name").and_then(|v| v.as_str()) {
                Some(n) if !n.trim().is_empty() => n.trim().to_string(),
                _ => {
                    return jsonrpc_response(
                        StatusCode::OK,
                        incoming_sid.as_deref(),
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap_or(Value::Null),
                            "error": {"code": -32602, "message": "Missing tool `name`"}
                        }),
                        wants_sse,
                    );
                }
            };
            let tool_args: Map<String, Value> = params
                .get("arguments")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();

            let identity = resolve_session_identity(headers, auth, sessions, incoming_sid.as_deref(), is_web_ui).await;
            let project = arg_str(&tool_args, &["project"]).map(|s| s.to_string());
            let target = extract_audit_target(&tool_name, &tool_args);

            let start = Instant::now();
            let ctx = ToolContext { pool, config };
            let outcome = dispatch_tool(&ctx, &tool_name, &tool_args).await;
            let duration_ms = start.elapsed().as_millis() as i32;

            let (is_error, error_code, result_payload) = match outcome {
                Ok(data) => {
                    let text_repr = serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".to_string());
                    (
                        false,
                        None,
                        json!({
                            "content": [{"type": "text", "text": text_repr}],
                            "structuredContent": data,
                            "isError": false
                        }),
                    )
                }
                Err(err) => {
                    let err_obj = json!({
                        "error": err.code,
                        "message": err.message,
                    });
                    let text_repr = serde_json::to_string(&err_obj).unwrap_or_else(|_| err.message.clone());
                    (
                        true,
                        Some(err.code.to_string()),
                        json!({
                            "content": [{"type": "text", "text": text_repr}],
                            "structuredContent": err_obj,
                            "isError": true
                        }),
                    )
                }
            };

            record_tool_call(
                pool,
                incoming_sid.as_deref(),
                &identity,
                &tool_name,
                project.as_deref(),
                target.as_deref(),
                is_error,
                error_code.as_deref(),
                duration_ms,
            )
            .await;

            jsonrpc_response(
                StatusCode::OK,
                incoming_sid.as_deref(),
                json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": result_payload
                }),
                wants_sse,
            )
        }

        _ => {
            if id.is_none() {
                StatusCode::ACCEPTED.into_response()
            } else {
                jsonrpc_response(
                    StatusCode::OK,
                    incoming_sid.as_deref(),
                    json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap_or(Value::Null),
                        "error": {"code": -32601, "message": format!("Method not found: {method}")}
                    }),
                    wants_sse,
                )
            }
        }
    }
}

async fn resolve_session_identity(
    headers: &HeaderMap,
    auth: &AuthIdentity,
    sessions: &SessionStore,
    sid: Option<&str>,
    is_web_ui: bool,
) -> ClientIdentity {
    let base = if let Some(session_id) = sid {
        sessions.read().await.get(session_id).map(|s| s.identity.clone())
    } else {
        None
    };

    match base {
        Some(mut existing) => {
            // Allow per-request X-BM-Machine / X-BM-Agent headers to override session defaults
            if let Some(m) = headers
                .get("x-bm-machine")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                existing.machine = m.chars().take(64).collect();
            }
            if let Some(a) = headers
                .get("x-bm-agent")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                existing.agent = a.chars().take(64).collect();
            }
            existing
        }
        None => extract_client_identity(headers, auth, None, None, is_web_ui),
    }
}

fn jsonrpc_response(
    status: StatusCode,
    session_id: Option<&str>,
    body: Value,
    as_sse: bool,
) -> Response {
    let mut resp = if as_sse {
        let data = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
        let sse = format!("event: message\ndata: {data}\n\n");
        (
            status,
            [(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")],
            sse,
        )
            .into_response()
    } else {
        (
            status,
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string()),
        )
            .into_response()
    };

    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    if let Some(sid) = session_id
        && let Ok(hv) = HeaderValue::from_str(sid)
    {
        resp.headers_mut().insert("mcp-session-id", hv);
    }
    resp
}
