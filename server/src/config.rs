//! Configuration loader compatible with existing repos.yaml and .env variables.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("KB config file not found: {0}")]
    NotFound(String),
    #[error("Failed to read config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("Failed to parse repos.yaml: {0}")]
    Yaml(#[from] serde_yaml::Error),
    #[error("Invalid configuration: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    Direct,
    Mr,
    ReadOnly,
}

impl WriteMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            WriteMode::Direct => "direct",
            WriteMode::Mr => "mr",
            WriteMode::ReadOnly => "read_only",
        }
    }

    fn parse(raw: &str, repo_key: &str) -> Result<Self, ConfigError> {
        match raw.trim() {
            "direct" | "" => Ok(WriteMode::Direct),
            "mr" => Ok(WriteMode::Mr),
            "read_only" => Ok(WriteMode::ReadOnly),
            other => Err(ConfigError::Invalid(format!(
                "Invalid write_mode '{other}' in repo '{repo_key}'."
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentPermission {
    Read,
    Write,
}

impl AgentPermission {
    fn parse(raw: &str, agent: &str, repo_key: &str) -> Result<Self, ConfigError> {
        match raw.trim() {
            "read" => Ok(AgentPermission::Read),
            "write" => Ok(AgentPermission::Write),
            other => Err(ConfigError::Invalid(format!(
                "Invalid permission '{other}' for agent '{agent}' in repo '{repo_key}'."
            ))),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RepoConfig {
    pub key: String,
    pub description: String,
    pub git_url: String,
    pub gitlab_api_base: String,
    pub gitlab_project_path: String,
    pub default_branch: String,
    pub write_mode: WriteMode,
    pub gitlab_token_env: String,
    pub gitlab_token: String,
    pub agents: BTreeMap<String, AgentPermission>,
}

impl RepoConfig {
    pub fn resolved_gitlab_token(&self) -> String {
        if !self.gitlab_token.is_empty() {
            return self.gitlab_token.clone();
        }
        if !self.gitlab_token_env.is_empty() {
            if let Ok(v) = env::var(&self.gitlab_token_env) {
                let t = v.trim();
                if !t.is_empty() {
                    return t.to_string();
                }
            }
        }
        env::var("KB_GITLAB_TOKEN")
            .unwrap_or_default()
            .trim()
            .to_string()
    }
}

#[derive(Debug, Clone)]
pub struct AgentTokenConfig {
    pub name: String,
    pub email: String,
    pub token: String,
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub data_dir: PathBuf,
    pub default_repo: String,
    pub sync_ttl_seconds: u64,
    pub repos: BTreeMap<String, RepoConfig>,
    pub agent_tokens: BTreeMap<String, AgentTokenConfig>,
    pub webhook_secret: String,
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    default_repo: Option<String>,
    sync_ttl_seconds: Option<u64>,
    repos: Option<BTreeMap<String, RawRepo>>,
}

#[derive(Debug, Deserialize)]
struct RawRepo {
    description: Option<String>,
    git_url: String,
    gitlab_api_base: Option<String>,
    gitlab_project_path: Option<String>,
    default_branch: Option<String>,
    write_mode: Option<String>,
    gitlab_token_env: Option<String>,
    gitlab_token: Option<String>,
    agents: Option<BTreeMap<String, String>>,
}

pub fn load_agent_tokens_from_env() -> BTreeMap<String, AgentTokenConfig> {
    let mut tokens = BTreeMap::new();
    let mut register = |name: &str, token: &str| {
        let tok = token.trim();
        if tok.is_empty() {
            return;
        }
        let norm = name.trim().to_ascii_lowercase().replace('_', "-");
        if norm.is_empty() {
            return;
        }
        tokens.insert(
            tok.to_string(),
            AgentTokenConfig {
                email: format!("{norm}@kb.local"),
                name: norm,
                token: tok.to_string(),
            },
        );
    };

    const PREFIX: &str = "KB_AGENT_TOKEN_";
    for (key, val) in env::vars() {
        if let Some(rest) = key.strip_prefix(PREFIX) {
            if !val.trim().is_empty() {
                register(rest, &val);
            }
        }
    }

    if let Ok(raw_list) = env::var("KB_AGENT_TOKENS") {
        for item in raw_list.split(',') {
            if let Some((name, tok)) = item.split_once(':') {
                register(name, tok);
            }
        }
    }
    tokens
}

pub fn load_config(config_path: Option<&Path>) -> Result<AppConfig, ConfigError> {
    let raw_path = match config_path {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(env::var("KB_CONFIG").unwrap_or_else(|_| "repos.yaml".to_string())),
    };
    let path = fs::canonicalize(&raw_path)
        .map_err(|_| ConfigError::NotFound(raw_path.display().to_string()))?;
    if !path.is_file() {
        return Err(ConfigError::NotFound(path.display().to_string()));
    }

    let content = fs::read_to_string(&path)?;
    let parsed: RawConfig = serde_yaml::from_str(&content)?;
    let raw_repos = parsed.repos.unwrap_or_default();
    if raw_repos.is_empty() {
        return Err(ConfigError::Invalid(
            "Config must define at least one repository under 'repos'.".to_string(),
        ));
    }

    let mut repos = BTreeMap::new();
    for (key, cfg) in raw_repos {
        let mut agents = BTreeMap::new();
        for (agent_name, perm) in cfg.agents.unwrap_or_default() {
            let norm = agent_name.trim().to_ascii_lowercase();
            let parsed_perm = AgentPermission::parse(&perm, &norm, &key)?;
            agents.insert(norm, parsed_perm);
        }
        let write_mode = WriteMode::parse(cfg.write_mode.as_deref().unwrap_or("direct"), &key)?;
        repos.insert(
            key.clone(),
            RepoConfig {
                key,
                description: cfg.description.unwrap_or_default(),
                git_url: cfg.git_url,
                gitlab_api_base: cfg
                    .gitlab_api_base
                    .unwrap_or_default()
                    .trim_end_matches('/')
                    .to_string(),
                gitlab_project_path: cfg
                    .gitlab_project_path
                    .unwrap_or_default()
                    .trim_matches('/')
                    .to_string(),
                default_branch: cfg
                    .default_branch
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "main".to_string()),
                write_mode,
                gitlab_token_env: cfg.gitlab_token_env.unwrap_or_default(),
                gitlab_token: cfg.gitlab_token.unwrap_or_default(),
                agents,
            },
        );
    }

    let default_repo = parsed
        .default_repo
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| repos.keys().next().cloned().unwrap_or_default());
    if !repos.contains_key(&default_repo) {
        return Err(ConfigError::Invalid(format!(
            "default_repo '{default_repo}' not found in repos."
        )));
    }

    let default_data_dir = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("data");
    let data_dir = env::var("KB_DATA_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or(default_data_dir);

    let sync_ttl_seconds = env::var("KB_SYNC_TTL_SECONDS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or(parsed.sync_ttl_seconds)
        .unwrap_or(30);

    let webhook_secret = env::var("KB_WEBHOOK_SECRET")
        .unwrap_or_default()
        .trim()
        .to_string();
    let host = env::var("KB_HOST")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "0.0.0.0".to_string());
    let port = env::var("KB_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(8765);

    Ok(AppConfig {
        data_dir,
        default_repo,
        sync_ttl_seconds,
        repos,
        agent_tokens: load_agent_tokens_from_env(),
        webhook_secret,
        host,
        port,
    })
}
