//! Git transaction manager with read/write separation, SWR background refresh, and conflict-to-MR fallback.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use chrono::Utc;
use fs2::FileExt;
use futures::future::join_all;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use thiserror::Error;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::auth::{check_repo_access, AgentIdentity, AuthError};
use crate::config::{AppConfig, RepoConfig, WriteMode};
use crate::domain::{
    append_journal, manage_topic, normalize_workspace, read_doc_view, read_overview_sections,
    upsert_event, AppendJournalArgs, DomainError, MutationPlan, ReadDocResult, ReadOptions,
    UpsertEventArgs,
};
use crate::indexer::{RepoIndexer, SearchHit, WorkspaceBrief};
use crate::validator::check_repo;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("{0}")]
    Auth(#[from] AuthError),
    #[error("{0}")]
    Domain(#[from] DomainError),
    #[error("Unknown kb '{0}'. Available: {1:?}")]
    UnknownKb(String, Vec<String>),
    #[error("Git error: {0}")]
    Git(String),
    #[error("Structural validation failed: {0}")]
    Validation(String),
    #[error("Index error: {0}")]
    Index(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("HTTP error: {0}")]
    Http(String),
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub struct RepoStore {
    pub cfg: RepoConfig,
    pub work_dir: PathBuf,
    pub lock_file: PathBuf,
    pub sync_ttl: u64,
    pub indexer: Arc<RepoIndexer>,
    write_lock: Arc<Mutex<()>>,
    last_check_epoch: AtomicU64,
    swr_in_flight: AtomicBool,
    http_client: reqwest::Client,
}

impl RepoStore {
    pub fn new(
        repo_cfg: RepoConfig,
        data_dir: &Path,
        sync_ttl_seconds: u64,
    ) -> Result<Self, StoreError> {
        let work_dir = data_dir.join("repos").join(&repo_cfg.key);
        let lock_file = data_dir.join("locks").join(format!("{}.lock", repo_cfg.key));
        let db_path = data_dir.join("index").join(format!("{}.db", repo_cfg.key));

        if let Some(p) = work_dir.parent() {
            fs::create_dir_all(p)?;
        }
        if let Some(p) = lock_file.parent() {
            fs::create_dir_all(p)?;
        }
        if let Some(p) = db_path.parent() {
            fs::create_dir_all(p)?;
        }

        let indexer = Arc::new(RepoIndexer::new(repo_cfg.key.clone(), db_path)?);
        let http_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .no_proxy()
            .build()
            .unwrap_or_default();

        Ok(Self {
            cfg: repo_cfg,
            work_dir,
            lock_file,
            sync_ttl: sync_ttl_seconds,
            indexer,
            write_lock: Arc::new(Mutex::new(())),
            last_check_epoch: AtomicU64::new(0),
            swr_in_flight: AtomicBool::new(false),
            http_client,
        })
    }

    fn lock_file_guard(&self) -> Result<std::fs::File, StoreError> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.lock_file)?;
        file.lock_exclusive()?;
        Ok(file)
    }

    fn git_auth_args(&self) -> Vec<String> {
        let token = self.cfg.resolved_gitlab_token();
        if token.is_empty()
            || !(self.cfg.git_url.starts_with("http://")
                || self.cfg.git_url.starts_with("https://"))
        {
            return vec![];
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("oauth2:{token}"));
        vec![
            "-c".to_string(),
            format!("http.extraHeader=Authorization: Basic {encoded}"),
        ]
    }

    fn git_run(
        &self,
        args: &[&str],
        cwd: Option<&Path>,
        auth: bool,
        check: bool,
    ) -> Result<(i32, String, String), StoreError> {
        let mut cmd = Command::new("git");
        if auth {
            for a in self.git_auth_args() {
                cmd.arg(a);
            }
        }
        for a in args {
            cmd.arg(a);
        }
        cmd.current_dir(cwd.unwrap_or(&self.work_dir))
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("GIT_TERMINAL_PROMPT", "0");

        let out = cmd
            .output()
            .map_err(|e| StoreError::Git(format!("spawn git failed: {e}")))?;
        let code = out.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if check && code != 0 {
            let msg = if !stderr.trim().is_empty() {
                stderr.trim().to_string()
            } else {
                stdout.trim().to_string()
            };
            return Err(StoreError::Git(format!(
                "git {} failed ({code}): {msg}",
                args.join(" ")
            )));
        }
        Ok((code, stdout, stderr))
    }

    fn head_sha(&self) -> String {
        match self.git_run(&["rev-parse", "HEAD"], None, false, false) {
            Ok((0, out, _)) => out.trim().to_string(),
            _ => String::new(),
        }
    }

    fn ensure_cloned_locked(&self) -> Result<String, StoreError> {
        let branch = &self.cfg.default_branch;
        if !self.work_dir.join(".git").exists() {
            if let Some(parent) = self.work_dir.parent() {
                fs::create_dir_all(parent)?;
                let work_str = self.work_dir.to_string_lossy().into_owned();
                self.git_run(
                    &["clone", "--branch", branch, &self.cfg.git_url, &work_str],
                    Some(parent),
                    true,
                    true,
                )?;
            }
            self.git_run(&["config", "user.name", "kb-mcp"], None, false, true)?;
            self.git_run(
                &["config", "user.email", "kb-mcp@kb.local"],
                None,
                false,
                true,
            )?;
        }
        Ok(self.head_sha())
    }

    fn reset_to_remote_locked(&self) -> Result<String, StoreError> {
        let branch = &self.cfg.default_branch;
        self.ensure_cloned_locked()?;
        self.git_run(&["fetch", "origin", branch], None, true, true)?;
        let origin_ref = format!("origin/{branch}");
        self.git_run(&["checkout", "-B", branch, &origin_ref], None, false, true)?;
        self.git_run(&["reset", "--hard", &origin_ref], None, false, true)?;
        self.git_run(&["clean", "-fd"], None, false, true)?;
        self.last_check_epoch
            .store(now_epoch_secs(), Ordering::Release);
        Ok(self.head_sha())
    }

    fn sync_index_locked(&self, changed_paths: Option<&[String]>) -> Result<(), StoreError> {
        let head = self.head_sha();
        let indexed = self.indexer.get_indexed_head();
        if indexed.is_empty() || indexed != head {
            if let (Some(paths), false) = (changed_paths, indexed.is_empty()) {
                self.indexer.update_paths(&self.work_dir, paths, &head)?;
            } else {
                self.indexer.rebuild_all(&self.work_dir, &head)?;
            }
        }
        Ok(())
    }

    fn refresh_from_remote_sync(&self, force: bool) -> Result<(), StoreError> {
        let _fg = self.lock_file_guard()?;
        self.ensure_cloned_locked()?;
        let branch = &self.cfg.default_branch;

        if !force {
            let ref_arg = format!("refs/heads/{branch}");
            if let Ok((0, out, _)) =
                self.git_run(&["ls-remote", "origin", &ref_arg], None, true, false)
            {
                let remote_sha = out.split_whitespace().next().unwrap_or("");
                if !remote_sha.is_empty() && remote_sha == self.head_sha() {
                    self.last_check_epoch
                        .store(now_epoch_secs(), Ordering::Release);
                    self.sync_index_locked(None)?;
                    return Ok(());
                }
            }
        }

        let old_sha = self.head_sha();
        let new_sha = self.reset_to_remote_locked()?;
        if !old_sha.is_empty() && old_sha != new_sha {
            let diff_paths = match self.git_run(
                &["diff", "--name-only", &old_sha, &new_sha],
                None,
                false,
                false,
            ) {
                Ok((0, out, _)) => out
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
                _ => vec![],
            };
            if diff_paths.is_empty() {
                self.sync_index_locked(None)?;
            } else {
                self.sync_index_locked(Some(&diff_paths))?;
            }
        } else {
            self.sync_index_locked(None)?;
        }
        Ok(())
    }

    /// Zero-lock fast path for reads:
    /// - If local clone & index exist, return IMMEDIATELY (0ms lock contention).
    /// - If TTL expired, spawn a single debounced SWR background refresh without blocking readers.
    /// - Only block on initial cold start or explicit force=true (check / webhook).
    pub async fn ensure_ready_for_read(self: &Arc<Self>, force: bool) -> Result<(), StoreError> {
        let is_warm = self.work_dir.join(".git").exists()
            && !self.indexer.get_indexed_head().is_empty();

        if !force && is_warm {
            let now = now_epoch_secs();
            let last = self.last_check_epoch.load(Ordering::Acquire);
            if now.saturating_sub(last) >= self.sync_ttl
                && self
                    .swr_in_flight
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                let me = Arc::clone(self);
                tokio::spawn(async move {
                    let _wl = me.write_lock.lock().await;
                    let me2 = Arc::clone(&me);
                    let res = tokio::task::spawn_blocking(move || me2.refresh_from_remote_sync(false))
                        .await;
                    if let Err(e) = res {
                        warn!(kb = %me.cfg.key, "SWR join error: {e}");
                    } else if let Ok(Err(e)) = res {
                        debug!(kb = %me.cfg.key, "SWR refresh skipped/failed: {e}");
                    }
                    me.swr_in_flight.store(false, Ordering::Release);
                });
            }
            return Ok(());
        }

        let _wl = self.write_lock.lock().await;
        let me = Arc::clone(self);
        tokio::task::spawn_blocking(move || me.refresh_from_remote_sync(force))
            .await
            .map_err(|e| StoreError::Git(format!("task join error: {e}")))?
    }

    async fn create_gitlab_mr(
        &self,
        source_branch: &str,
        title: &str,
        description: &str,
    ) -> Result<Option<String>, StoreError> {
        let token = self.cfg.resolved_gitlab_token();
        if self.cfg.gitlab_api_base.is_empty()
            || self.cfg.gitlab_project_path.is_empty()
            || token.is_empty()
        {
            return Ok(None);
        }
        let proj = utf8_percent_encode(&self.cfg.gitlab_project_path, NON_ALPHANUMERIC).to_string();
        let url = format!("{}/projects/{proj}/merge_requests", self.cfg.gitlab_api_base);
        let payload = json!({
            "source_branch": source_branch,
            "target_branch": self.cfg.default_branch,
            "title": title,
            "description": description,
            "remove_source_branch": true
        });
        let resp = self
            .http_client
            .post(&url)
            .header("PRIVATE-TOKEN", token)
            .json(&payload)
            .send()
            .await
            .map_err(|e| StoreError::Http(e.to_string()))?;
        if !resp.status().is_success() {
            let st = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            return Err(StoreError::Http(format!("GitLab MR HTTP {st}: {txt}")));
        }
        let data: JsonValue = resp
            .json()
            .await
            .map_err(|e| StoreError::Http(e.to_string()))?;
        Ok(data
            .get("web_url")
            .and_then(|v| v.as_str())
            .map(ToString::to_string))
    }

    fn run_write_sync<F>(
        &self,
        agent: &AgentIdentity,
        mutate_fn: F,
    ) -> Result<(JsonMap<String, JsonValue>, Option<(String, String, String)>), StoreError>
    where
        F: FnOnce(&Path) -> Result<MutationPlan, DomainError>,
    {
        let branch = self.cfg.default_branch.clone();
        let _fg = self.lock_file_guard()?;
        self.reset_to_remote_locked()?;

        let res = (|| -> Result<(JsonMap<String, JsonValue>, Option<(String, String, String)>), StoreError> {
            let mut plan = mutate_fn(&self.work_dir)?;
            let findings = check_repo(&self.work_dir);
            if !findings.is_empty() {
                let preview = findings.iter().take(10).cloned().collect::<Vec<_>>().join("; ");
                return Err(StoreError::Validation(preview));
            }

            let (_, status_out, _) = self.git_run(&["status", "--porcelain"], None, false, true)?;
            if status_out.trim().is_empty() {
                let mut out = plan.summary;
                out.insert("status".into(), json!("no_changes"));
                out.insert("kb".into(), json!(self.cfg.key));
                out.insert("commit".into(), json!(self.head_sha()));
                return Ok((out, None));
            }

            self.git_run(&["add", "-A"], None, false, true)?;
            let commit_body = format!("{}\n\nAgent-Id: {}\n", plan.commit_message, agent.name);
            let author = format!("--author={} <{}>", agent.name, agent.email);
            self.git_run(&["commit", "-m", &commit_body, &author], None, false, true)?;

            let use_mr = self.cfg.write_mode == WriteMode::Mr || plan.force_mr;
            if !use_mr {
                let (code, _, _) = self.git_run(&["push", "origin", &branch], None, true, false)?;
                if code == 0 {
                    let sha = self.head_sha();
                    self.sync_index_locked(Some(&plan.changed_paths))?;
                    self.last_check_epoch.store(now_epoch_secs(), Ordering::Release);
                    let mut out = plan.summary;
                    out.insert("status".into(), json!("committed"));
                    out.insert("kb".into(), json!(self.cfg.key));
                    out.insert("branch".into(), json!(branch));
                    out.insert("commit".into(), json!(sha));
                    out.insert("changed_paths".into(), json!(plan.changed_paths));
                    return Ok((out, None));
                }

                // Concurrent remote update: fetch + rebase once
                self.git_run(&["fetch", "origin", &branch], None, true, true)?;
                let origin_ref = format!("origin/{branch}");
                let (rb_code, _, _) = self.git_run(&["rebase", &origin_ref], None, false, false)?;
                if rb_code == 0 {
                    if check_repo(&self.work_dir).is_empty() {
                        let (p2_code, _, _) =
                            self.git_run(&["push", "origin", &branch], None, true, false)?;
                        if p2_code == 0 {
                            let sha = self.head_sha();
                            self.sync_index_locked(None)?;
                            self.last_check_epoch.store(now_epoch_secs(), Ordering::Release);
                            let mut out = plan.summary;
                            out.insert("status".into(), json!("committed_after_rebase"));
                            out.insert("kb".into(), json!(self.cfg.key));
                            out.insert("branch".into(), json!(branch));
                            out.insert("commit".into(), json!(sha));
                            out.insert("changed_paths".into(), json!(plan.changed_paths));
                            return Ok((out, None));
                        }
                    }
                } else {
                    let _ = self.git_run(&["rebase", "--abort"], None, false, false);
                }
                plan.mr_reasons.push("concurrent_conflict".to_string());
            }

            // Fallback or explicit MR path
            let ts = Utc::now().format("%Y%m%d-%H%M%S").to_string();
            let mr_branch = format!("agent/{}/{}-{ts}", agent.name, plan.slug);
            self.git_run(&["checkout", "-b", &mr_branch], None, false, true)?;
            self.git_run(&["push", "-u", "origin", &mr_branch], None, true, true)?;
            let sha = self.head_sha();
            let reasons_str = if plan.mr_reasons.is_empty() {
                "repo write_mode=mr".to_string()
            } else {
                plan.mr_reasons.join(", ")
            };
            let desc = format!(
                "Triggered by agent `{}`.\n\n- Reasons: {reasons_str}\n- Changed files: {}\n",
                agent.name,
                plan.changed_paths.join(", ")
            );
            self.reset_to_remote_locked()?;
            self.sync_index_locked(None)?;

            let mut out = plan.summary;
            out.insert("status".into(), json!("mr_created"));
            out.insert("kb".into(), json!(self.cfg.key));
            out.insert("branch".into(), json!(mr_branch));
            out.insert("commit".into(), json!(sha));
            out.insert("mr_reasons".into(), json!(plan.mr_reasons));
            out.insert("changed_paths".into(), json!(plan.changed_paths));
            Ok((out, Some((mr_branch, plan.commit_message, desc))))
        })();

        if res.is_err() {
            let _ = self.git_run(&["rebase", "--abort"], None, false, false);
            let _ = self.reset_to_remote_locked();
        }
        res
    }

    pub async fn run_write<F>(
        self: &Arc<Self>,
        agent: &AgentIdentity,
        mutate_fn: F,
    ) -> Result<JsonMap<String, JsonValue>, StoreError>
    where
        F: FnOnce(&Path) -> Result<MutationPlan, DomainError> + Send + 'static,
    {
        check_repo_access(agent, &self.cfg, true)?;
        let _wl = self.write_lock.lock().await;
        let me = Arc::clone(self);
        let ag = agent.clone();
        let (mut out, mr_req) =
            tokio::task::spawn_blocking(move || me.run_write_sync(&ag, mutate_fn))
                .await
                .map_err(|e| StoreError::Git(format!("task join error: {e}")))??;

        if let Some((mr_branch, title, desc)) = mr_req {
            let mr_url = self.create_gitlab_mr(&mr_branch, &title, &desc).await?;
            out.insert("mr_url".into(), json!(mr_url));
        }
        Ok(out)
    }

    pub async fn overview(
        self: &Arc<Self>,
        agent: &AgentIdentity,
    ) -> Result<JsonMap<String, JsonValue>, StoreError> {
        check_repo_access(agent, &self.cfg, false)?;
        self.ensure_ready_for_read(false).await?;
        let me = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let commits = match me.git_run(
                &["log", "-n", "5", "--pretty=format:%h %ad %an: %s", "--date=short"],
                None,
                false,
                false,
            ) {
                Ok((0, out, _)) => out
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect(),
                _ => vec![],
            };
            let mut data = read_overview_sections(&me.work_dir, commits);
            data.insert("kb".into(), json!(me.cfg.key));
            data.insert("description".into(), json!(me.cfg.description));
            data.insert("write_mode".into(), json!(me.cfg.write_mode.as_str()));
            Ok(data)
        })
        .await
        .map_err(|e| StoreError::Git(format!("task join error: {e}")))?
    }

    pub async fn read_doc(
        self: &Arc<Self>,
        agent: &AgentIdentity,
        id_or_path: String,
        opts: ReadOptions,
    ) -> Result<ReadDocResult, StoreError> {
        check_repo_access(agent, &self.cfg, false)?;
        self.ensure_ready_for_read(false).await?;
        let me = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            read_doc_view(&me.cfg.key, &me.work_dir, &id_or_path, &opts).map_err(StoreError::from)
        })
        .await
        .map_err(|e| StoreError::Git(format!("task join error: {e}")))?
    }

    pub async fn read_docs_batch(
        self: &Arc<Self>,
        agent: &AgentIdentity,
        ids: Vec<String>,
        opts: ReadOptions,
    ) -> Result<Vec<JsonValue>, StoreError> {
        check_repo_access(agent, &self.cfg, false)?;
        self.ensure_ready_for_read(false).await?;
        let me = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let mut results = Vec::with_capacity(ids.len());
            for id in ids {
                match read_doc_view(&me.cfg.key, &me.work_dir, &id, &opts) {
                    Ok(doc) => results.push(serde_json::to_value(doc).unwrap_or(json!({}))),
                    Err(e) => results.push(json!({"id_or_path": id, "error": e.to_string()})),
                }
            }
            Ok(results)
        })
        .await
        .map_err(|e| StoreError::Git(format!("task join error: {e}")))?
    }

    pub async fn check(
        self: &Arc<Self>,
        agent: &AgentIdentity,
    ) -> Result<JsonMap<String, JsonValue>, StoreError> {
        check_repo_access(agent, &self.cfg, false)?;
        self.ensure_ready_for_read(true).await?;
        let work_dir = self.work_dir.clone();
        let kb_key = self.cfg.key.clone();
        let findings = tokio::task::spawn_blocking(move || check_repo(&work_dir))
            .await
            .map_err(|e| StoreError::Git(format!("task join error: {e}")))?;
        let mut out = JsonMap::new();
        out.insert("kb".into(), json!(kb_key));
        out.insert("ok".into(), json!(findings.is_empty()));
        out.insert("finding_count".into(), json!(findings.len()));
        out.insert("findings".into(), json!(findings));
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn search(
        self: &Arc<Self>,
        agent: &AgentIdentity,
        query: String,
        doc_type: Option<String>,
        topic: Option<String>,
        status: Option<String>,
        workspace: Option<String>,
        agent_filter: Option<String>,
        limit: usize,
    ) -> Result<Vec<SearchHit>, StoreError> {
        check_repo_access(agent, &self.cfg, false)?;
        self.ensure_ready_for_read(false).await?;
        let idx = Arc::clone(&self.indexer);
        tokio::task::spawn_blocking(move || {
            idx.search(
                &query,
                doc_type.as_deref(),
                topic.as_deref(),
                status.as_deref(),
                workspace.as_deref(),
                agent_filter.as_deref(),
                limit,
            )
            .map_err(StoreError::from)
        })
        .await
        .map_err(|e| StoreError::Git(format!("task join error: {e}")))?
    }

    pub async fn brief(
        self: &Arc<Self>,
        agent: &AgentIdentity,
        workspace: String,
        since: Option<String>,
        activity_limit: usize,
    ) -> Result<WorkspaceBrief, StoreError> {
        check_repo_access(agent, &self.cfg, false)?;
        self.ensure_ready_for_read(false).await?;
        let norm_ws = normalize_workspace(Some(&workspace))?;
        let idx = Arc::clone(&self.indexer);
        tokio::task::spawn_blocking(move || {
            idx.workspace_brief(&norm_ws, since.as_deref(), activity_limit)
                .map_err(StoreError::from)
        })
        .await
        .map_err(|e| StoreError::Git(format!("task join error: {e}")))?
    }
}

pub struct KBManager {
    pub config: AppConfig,
    pub stores: BTreeMap<String, Arc<RepoStore>>,
}

impl KBManager {
    pub fn new(config: AppConfig) -> Result<Self, StoreError> {
        let mut stores = BTreeMap::new();
        for (key, rcfg) in &config.repos {
            let store = RepoStore::new(rcfg.clone(), &config.data_dir, config.sync_ttl_seconds)?;
            stores.insert(key.clone(), Arc::new(store));
        }
        Ok(Self { config, stores })
    }

    pub fn get_store(&self, kb: Option<&str>) -> Result<Arc<RepoStore>, StoreError> {
        let key = kb
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.config.default_repo);
        self.stores.get(key).cloned().ok_or_else(|| {
            StoreError::UnknownKb(key.to_string(), self.stores.keys().cloned().collect())
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn search_all(
        &self,
        agent: &AgentIdentity,
        query: String,
        kb: Option<String>,
        doc_type: Option<String>,
        topic: Option<String>,
        status: Option<String>,
        workspace: Option<String>,
        agent_filter: Option<String>,
        limit: usize,
    ) -> Result<Vec<SearchHit>, StoreError> {
        let targets: Vec<Arc<RepoStore>> = if let Some(ref k) = kb.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            vec![self.get_store(Some(k))?]
        } else {
            self.stores
                .values()
                .filter(|s| s.cfg.agents.contains_key(&agent.name))
                .cloned()
                .collect()
        };

        // Concurrent multi-repo search
        let futs = targets.into_iter().map(|store| {
            let ag = agent.clone();
            let q = query.clone();
            let dt = doc_type.clone();
            let tp = topic.clone();
            let st = status.clone();
            let ws = workspace.clone();
            let af = agent_filter.clone();
            async move { store.search(&ag, q, dt, tp, st, ws, af, limit).await }
        });

        let results = join_all(futs).await;
        let mut hits = Vec::new();
        for res in results {
            hits.extend(res?);
        }

        // Preserve BM25 + recency relevance ranking across repos (fixes Python v1 bug!)
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.updated.cmp(&a.updated))
        });
        hits.truncate(limit.clamp(1, 50));
        Ok(hits)
    }

    pub async fn upsert_event(
        &self,
        agent: &AgentIdentity,
        kb: Option<&str>,
        mut args: UpsertEventArgs,
    ) -> Result<JsonMap<String, JsonValue>, StoreError> {
        let store = self.get_store(kb)?;
        args.agent_name = agent.name.clone();
        store
            .run_write(agent, move |d| upsert_event(d, args))
            .await
    }

    pub async fn append_journal(
        &self,
        agent: &AgentIdentity,
        kb: Option<&str>,
        mut args: AppendJournalArgs,
    ) -> Result<JsonMap<String, JsonValue>, StoreError> {
        let store = self.get_store(kb)?;
        args.agent_name = agent.name.clone();
        store
            .run_write(agent, move |d| append_journal(d, args))
            .await
    }

    pub async fn manage_topic(
        &self,
        agent: &AgentIdentity,
        kb: Option<&str>,
        topic_id: String,
        title: String,
        scope: String,
        parent_id: Option<String>,
    ) -> Result<JsonMap<String, JsonValue>, StoreError> {
        let store = self.get_store(kb)?;
        store
            .run_write(agent, move |d| {
                manage_topic(d, &topic_id, &title, &scope, parent_id.as_deref())
            })
            .await
    }

    pub async fn handle_webhook(&self, project_path: &str) -> Result<Vec<String>, StoreError> {
        let norm = project_path.trim_matches('/');
        let mut refreshed = Vec::new();
        for (key, store) in &self.stores {
            if norm.is_empty() || store.cfg.gitlab_project_path == norm {
                store.ensure_ready_for_read(true).await?;
                refreshed.push(key.clone());
            }
        }
        Ok(refreshed)
    }
}
