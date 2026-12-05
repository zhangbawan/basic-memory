use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserRole {
    Full,
    McpOnly,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UserAccount {
    pub username: String,
    pub password_hash: String,
    #[serde(default = "default_role")]
    pub role: UserRole,
    #[serde(default)]
    pub default_machine: Option<String>,
}

fn default_role() -> UserRole {
    UserRole::Full
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UsersFile {
    #[serde(default)]
    pub users: Vec<UserAccount>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityMode {
    Prefer,
    Require,
}

impl IdentityMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            IdentityMode::Prefer => "prefer",
            IdentityMode::Require => "require",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub bind_addr: String,
    pub database_url: String,
    pub db_max_connections: u32,
    pub knowledge_root: PathBuf,
    pub default_project: String,
    pub default_project_dir: String,
    pub ui_dir: PathBuf,
    pub allowed_origins: Vec<String>,
    pub users: Vec<UserAccount>,
    pub auth_enabled: bool,
    pub identity_mode: IdentityMode,
    pub audit_retention_days: i64,
    pub watch_enabled: bool,
    pub enable_project_delete: bool,
}

impl AppConfig {
    pub fn from_env() -> Result<Self> {
        let bind_addr =
            std::env::var("BM_BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:48767".to_string());
        let database_url = std::env::var("BM_DATABASE_URL")
            .context("BM_DATABASE_URL must be set (e.g. postgres://user:pass@host:5432/basic_memory)")?;
        let db_max_connections = std::env::var("BM_DB_MAX_CONNECTIONS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4);
        let knowledge_root = PathBuf::from(
            std::env::var("BM_KNOWLEDGE_ROOT").unwrap_or_else(|_| "/app/data".to_string()),
        );
        let default_project =
            std::env::var("BM_DEFAULT_PROJECT").unwrap_or_else(|_| "main".to_string());
        let default_project_dir = std::env::var("BM_DEFAULT_PROJECT_DIR")
            .unwrap_or_else(|_| "basic-memory".to_string());
        let ui_dir =
            PathBuf::from(std::env::var("BM_UI_DIR").unwrap_or_else(|_| "/srv/basic-memory-ui".to_string()));
        let allowed_origins = std::env::var("BM_ALLOWED_ORIGINS")
            .unwrap_or_else(|_| "https://mcp.glassfen.com".to_string())
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let auth_enabled = std::env::var("BM_AUTH_ENABLED")
            .map(|v| !matches!(v.to_lowercase().as_str(), "0" | "false" | "no"))
            .unwrap_or(true);

        let users = if let Ok(users_file) = std::env::var("BM_USERS_FILE") {
            load_users_file(Path::new(&users_file))?
        } else if let Ok(inline) = std::env::var("BM_USERS_TOML") {
            toml::from_str::<UsersFile>(&inline)
                .context("Failed to parse BM_USERS_TOML")?
                .users
        } else {
            Vec::new()
        };

        if auth_enabled && users.is_empty() {
            anyhow::bail!(
                "BM_AUTH_ENABLED is true but no users were loaded (set BM_USERS_FILE or BM_USERS_TOML)"
            );
        }

        let identity_mode = match std::env::var("BM_IDENTITY_MODE")
            .unwrap_or_else(|_| "prefer".to_string())
            .to_lowercase()
            .as_str()
        {
            "require" | "strict" => IdentityMode::Require,
            _ => IdentityMode::Prefer,
        };

        let audit_retention_days = std::env::var("BM_AUDIT_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30);

        let watch_enabled = std::env::var("BM_WATCH_ENABLED")
            .map(|v| !matches!(v.to_lowercase().as_str(), "0" | "false" | "no"))
            .unwrap_or(true);

        let enable_project_delete = std::env::var("BM_ENABLE_PROJECT_DELETE")
            .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);

        Ok(Self {
            bind_addr,
            database_url,
            db_max_connections,
            knowledge_root,
            default_project,
            default_project_dir,
            ui_dir,
            allowed_origins,
            users,
            auth_enabled,
            identity_mode,
            audit_retention_days,
            watch_enabled,
            enable_project_delete,
        })
    }
}

pub fn load_users_file(path: &Path) -> Result<Vec<UserAccount>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read users file: {}", path.display()))?;
    let parsed: UsersFile = toml::from_str(&raw)
        .with_context(|| format!("Failed to parse TOML users file: {}", path.display()))?;
    Ok(parsed.users)
}
