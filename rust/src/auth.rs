use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, StatusCode, header};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};

use crate::config::{AppConfig, UserAccount, UserRole};

const AUTH_CACHE_TTL: Duration = Duration::from_secs(300);
const AUTH_CACHE_MAX_ENTRIES: usize = 64;

static AUTH_CACHE: OnceLock<RwLock<HashMap<[u8; 32], (AuthIdentity, Instant)>>> = OnceLock::new();

fn auth_cache() -> &'static RwLock<HashMap<[u8; 32], (AuthIdentity, Instant)>> {
    AUTH_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn cache_key(username: &str, password: &str, expected_hash: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(username.as_bytes());
    hasher.update(b"\0");
    hasher.update(password.as_bytes());
    hasher.update(b"\0");
    hasher.update(expected_hash.as_bytes());
    hasher.finalize().into()
}

#[derive(Debug, Clone)]
pub struct AuthIdentity {
    pub username: String,
    #[allow(dead_code)]
    pub role: UserRole,
    pub default_machine: String,
}

#[derive(Debug, Clone)]
pub struct ClientIdentity {
    pub auth_user: String,
    pub machine: String,
    pub agent: String,
    pub agent_version: String,
    /// "header", "mixed", or "fallback"
    pub identity_source: String,
    pub user_agent: String,
}

pub fn authenticate(
    headers: &HeaderMap,
    config: &AppConfig,
    require_full: bool,
) -> Result<AuthIdentity, (StatusCode, &'static str)> {
    if !config.auth_enabled {
        return Ok(AuthIdentity {
            username: "anonymous".to_string(),
            role: UserRole::Full,
            default_machine: "local".to_string(),
        });
    }

    let raw_auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or((StatusCode::UNAUTHORIZED, "Authentication required"))?;

    let b64 = raw_auth
        .strip_prefix("Basic ")
        .or_else(|| raw_auth.strip_prefix("basic "))
        .ok_or((StatusCode::UNAUTHORIZED, "Invalid authentication scheme"))?;

    let decoded = STANDARD
        .decode(b64.trim())
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid base64 credentials"))?;
    let creds = String::from_utf8(decoded)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid UTF-8 credentials"))?;
    let (username, password) = creds
        .split_once(':')
        .ok_or((StatusCode::UNAUTHORIZED, "Malformed Basic credentials"))?;

    let user = config
        .users
        .iter()
        .find(|u| u.username == username)
        .ok_or((StatusCode::UNAUTHORIZED, "Invalid username or password"))?;

    let key = cache_key(username, password, &user.password_hash);
    let cached_identity = auth_cache()
        .read()
        .ok()
        .and_then(|map| map.get(&key).cloned())
        .filter(|(_, exp)| Instant::now() < *exp)
        .map(|(id, _)| id);

    let identity = if let Some(id) = cached_identity {
        id
    } else {
        let account = verify_user_password(user, password)
            .ok_or((StatusCode::UNAUTHORIZED, "Invalid username or password"))?;
        let default_machine = account
            .default_machine
            .clone()
            .unwrap_or_else(|| infer_machine_from_user(&account.username));
        let id = AuthIdentity {
            username: account.username.clone(),
            role: account.role,
            default_machine,
        };
        if let Ok(mut map) = auth_cache().write() {
            let now = Instant::now();
            map.retain(|_, (_, exp)| *exp > now);
            if map.len() >= AUTH_CACHE_MAX_ENTRIES {
                map.clear();
            }
            map.insert(key, (id.clone(), now + AUTH_CACHE_TTL));
        }
        id
    };

    if require_full && identity.role != UserRole::Full {
        return Err((StatusCode::FORBIDDEN, "Account is restricted to MCP access"));
    }

    Ok(identity)
}

fn verify_user_password<'a>(user: &'a UserAccount, password: &str) -> Option<&'a UserAccount> {
    // Normalize PHP/Caddy $2y$ prefix to $2b$ if needed.
    let normalized = if let Some(rest) = user.password_hash.strip_prefix("$2y$") {
        format!("$2b${rest}")
    } else {
        user.password_hash.clone()
    };
    if bcrypt::verify(password, &normalized).unwrap_or(false) {
        Some(user)
    } else {
        None
    }
}

#[cfg(test)]
fn find_verified_user<'a>(
    users: &'a [UserAccount],
    username: &str,
    password: &str,
) -> Option<&'a UserAccount> {
    let user = users.iter().find(|u| u.username == username)?;
    verify_user_password(user, password)
}

pub fn infer_machine_from_user(username: &str) -> String {
    match username {
        "memory-agent" => "mac-mini".to_string(),
        other => other.to_string(),
    }
}

pub fn extract_client_identity(
    headers: &HeaderMap,
    auth: &AuthIdentity,
    client_info_name: Option<&str>,
    client_info_version: Option<&str>,
    is_web_ui: bool,
) -> ClientIdentity {
    let header_machine = clean_header(headers, "x-bm-machine")
        .or_else(|| clean_header(headers, "x-client-machine"));
    let header_agent = clean_header(headers, "x-bm-agent")
        .or_else(|| clean_header(headers, "x-client-agent"));
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(160)
        .collect::<String>();

    let (machine, has_machine_hdr) = match header_machine {
        Some(m) => (m, true),
        None => (auth.default_machine.clone(), false),
    };

    let (agent, has_agent_hdr) = match header_agent {
        Some(a) => (a, true),
        None if is_web_ui => ("web-ui".to_string(), true),
        None => {
            let fallback = client_info_name
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| infer_agent_from_ua(&user_agent));
            (fallback, false)
        }
    };

    let identity_source = match (has_machine_hdr, has_agent_hdr) {
        (true, true) => "header",
        (true, false) | (false, true) => "mixed",
        (false, false) => "fallback",
    }
    .to_string();

    ClientIdentity {
        auth_user: auth.username.clone(),
        machine,
        agent,
        agent_version: client_info_version.unwrap_or("").chars().take(64).collect(),
        identity_source,
        user_agent,
    }
}

fn clean_header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(64).collect())
}

fn infer_agent_from_ua(ua: &str) -> String {
    let lower = ua.to_lowercase();
    if lower.contains("claude") {
        "claude-code".to_string()
    } else if lower.contains("codex") {
        "codex".to_string()
    } else if lower.contains("antigravity") {
        "antigravity".to_string()
    } else if lower.contains("curl") {
        "curl-bridge".to_string()
    } else if lower.contains("mozilla") {
        "browser".to_string()
    } else if ua.is_empty() {
        "unknown".to_string()
    } else {
        ua.split('/').next().unwrap_or("unknown").chars().take(40).collect()
    }
}

pub fn check_same_origin(headers: &HeaderMap, allowed_origins: &[String]) -> bool {
    let content_type_ok = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.to_lowercase().starts_with("application/json"))
        .unwrap_or(false);
    if !content_type_ok {
        return false;
    }

    let origin = match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        Some(o) => o.trim(),
        None => return false,
    };

    allowed_origins.iter().any(|allowed| allowed == "*" || allowed == origin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_bcrypt_2a_2b_and_2y_hashes() {
        let hash_2b = bcrypt::hash("s3cr3t-pass", 4).unwrap();
        let hash_2y = hash_2b.replacen("$2b$", "$2y$", 1);
        let users = vec![UserAccount {
            username: "alice".to_string(),
            password_hash: hash_2y,
            role: UserRole::Full,
            default_machine: Some("mac-mini".to_string()),
        }];
        assert!(find_verified_user(&users, "alice", "s3cr3t-pass").is_some());
        assert!(find_verified_user(&users, "alice", "wrong").is_none());
    }

    #[test]
    fn enforces_role_and_extracts_headers() {
        let hash = bcrypt::hash("pw", 4).unwrap();
        let cfg = AppConfig {
            bind_addr: "127.0.0.1:0".into(),
            database_url: "postgres://localhost/test".into(),
            db_max_connections: 2,
            knowledge_root: "/tmp".into(),
            default_project: "main".into(),
            default_project_dir: "basic-memory".into(),
            ui_dir: "/tmp".into(),
            allowed_origins: vec!["https://mcp.glassfen.com".into()],
            users: vec![
                UserAccount {
                    username: "muse-connector".into(),
                    password_hash: hash.clone(),
                    role: UserRole::McpOnly,
                    default_machine: None,
                },
                UserAccount {
                    username: "dashone".into(),
                    password_hash: hash,
                    role: UserRole::Full,
                    default_machine: Some("dashone".into()),
                },
            ],
            auth_enabled: true,
            identity_mode: crate::config::IdentityMode::Prefer,
            audit_retention_days: 30,
            watch_enabled: false,
            enable_project_delete: false,
        };

        let mut h = HeaderMap::new();
        let token = STANDARD.encode("muse-connector:pw");
        h.insert(header::AUTHORIZATION, format!("Basic {token}").parse().unwrap());
        assert!(authenticate(&h, &cfg, false).is_ok());
        assert_eq!(authenticate(&h, &cfg, true).unwrap_err().0, StatusCode::FORBIDDEN);

        h.insert("x-bm-machine", "win-dashone".parse().unwrap());
        h.insert("x-bm-agent", "codex".parse().unwrap());
        let auth = authenticate(&h, &cfg, false).unwrap();
        let id = extract_client_identity(&h, &auth, Some("ignored"), Some("1.0"), false);
        assert_eq!(id.machine, "win-dashone");
        assert_eq!(id.agent, "codex");
        assert_eq!(id.identity_source, "header");
    }
}
