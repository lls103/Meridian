//! Request-scoped agent authentication and repository authorization.

use subtle::ConstantTimeEq;
use thiserror::Error;

use crate::config::{AgentPermission, AppConfig, RepoConfig, WriteMode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentIdentity {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    Forbidden(String),
}

pub fn constant_time_eq_str(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    ab.ct_eq(bb).into()
}

pub fn authenticate_bearer(
    config: &AppConfig,
    auth_header: Option<&str>,
) -> Result<AgentIdentity, AuthError> {
    let header = auth_header.unwrap_or("").trim();
    if header.len() < 7 || !header[..7].eq_ignore_ascii_case("bearer ") {
        return Err(AuthError::Unauthorized(
            "Missing or malformed Authorization: Bearer <token> header.".to_string(),
        ));
    }
    let token = header[7..].trim();
    if token.is_empty() {
        return Err(AuthError::Unauthorized("Empty bearer token.".to_string()));
    }

    for (expected, entry) in &config.agent_tokens {
        if constant_time_eq_str(token, expected) {
            return Ok(AgentIdentity {
                name: entry.name.clone(),
                email: entry.email.clone(),
            });
        }
    }
    Err(AuthError::Unauthorized(
        "Invalid agent bearer token.".to_string(),
    ))
}

pub fn check_repo_access(
    agent: &AgentIdentity,
    repo: &RepoConfig,
    need_write: bool,
) -> Result<(), AuthError> {
    let perm = repo.agents.get(&agent.name).ok_or_else(|| {
        AuthError::Forbidden(format!(
            "Agent '{}' has no access to repo '{}'.",
            agent.name, repo.key
        ))
    })?;
    if need_write {
        if repo.write_mode == WriteMode::ReadOnly {
            return Err(AuthError::Forbidden(format!(
                "Repo '{}' is read_only.",
                repo.key
            )));
        }
        if *perm != AgentPermission::Write {
            return Err(AuthError::Forbidden(format!(
                "Agent '{}' only has read permission on repo '{}'.",
                agent.name, repo.key
            )));
        }
    }
    Ok(())
}
