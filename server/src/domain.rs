//! Domain operations: Markdown KB records, bidirectional indexes, journals, L0/L1/L2 progressive reads, and guardrails.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use chrono::Local;
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use sha1::{Digest, Sha1};
use thiserror::Error;
use walkdir::WalkDir;

use crate::indexer::{extract_auto_summary, parse_markdown_sections, truncate_chars};
use crate::validator::{front_re, is_active_status, is_closed_status, topic_re, ACTIVE_STATUSES, CLOSED_STATUSES};

#[derive(Debug, Error)]
pub enum DomainError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("Document not found: {0}")]
    NotFound(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

fn id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,95}$").unwrap())
}

fn date_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").unwrap())
}

fn ws_space_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn ws_bad_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"[<>:"|?*\x00-\x1f]"#).unwrap())
}

fn sensitive_patterns() -> &'static Vec<(&'static str, Regex)> {
    static PATS: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            (
                "private_key",
                Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").unwrap(),
            ),
            (
                "gitlab_token",
                Regex::new(r"\bglpat-[A-Za-z0-9_\-]{12,}\b").unwrap(),
            ),
            (
                "github_token",
                Regex::new(r"\b(?:ghp|gho|ghu|ghs|github_pat)_[A-Za-z0-9_]{16,}\b").unwrap(),
            ),
            (
                "openai_or_sk_key",
                Regex::new(r"\bsk-[A-Za-z0-9_\-]{20,}\b").unwrap(),
            ),
            (
                "aws_access_key",
                Regex::new(r"\bAKIA[0-9A-Z]{16}\b").unwrap(),
            ),
            (
                "secret_assignment",
                Regex::new(
                    r#"(?i)\b(?:password|passwd|api[_-]?key|secret[_-]?key|access[_-]?token)\s*[:=]\s*['"]?[A-Za-z0-9_\-/.+=]{10,}"#,
                )
                .unwrap(),
            ),
            (
                "cn_id_card",
                Regex::new(
                    r"(?:^|[^0-9])[1-9]\d{5}(?:19|20)\d{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01])\d{3}[\dXx](?:$|[^0-9])",
                )
                .unwrap(),
            ),
        ]
    })
}

pub fn detect_sensitive(text: &str) -> Vec<String> {
    sensitive_patterns()
        .iter()
        .filter(|(_, re)| re.is_match(text))
        .map(|(name, _)| (*name).to_string())
        .collect()
}

pub fn compute_revision(text: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..12].to_string()
}

pub fn normalize_workspace(raw: Option<&str>) -> Result<String, DomainError> {
    let Some(r) = raw else {
        return Ok(String::new());
    };
    let mut s = r.trim().trim_end_matches(['/', '\\']).to_string();
    if s.is_empty() {
        return Ok(String::new());
    }
    if s.contains('/') || s.contains('\\') {
        s = s
            .split(['/', '\\'])
            .filter(|p| !p.is_empty())
            .next_back()
            .unwrap_or("")
            .trim()
            .to_string();
    }
    s = ws_space_re().replace_all(&s, "-").into_owned();
    s = ws_bad_re().replace_all(&s, "").into_owned();
    if s.is_empty() || s == "." || s == ".." {
        return Err(DomainError::InvalidInput(format!(
            "Invalid workspace name: {r:?}"
        )));
    }
    Ok(s)
}

pub fn split_frontmatter(text: &str) -> (serde_yaml::Mapping, String) {
    if let Some(caps) = front_re().captures(text) {
        let map = caps
            .get(1)
            .and_then(|m| serde_yaml::from_str::<serde_yaml::Value>(m.as_str()).ok())
            .and_then(|v| match v {
                serde_yaml::Value::Mapping(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        let body = text[caps.get(0).unwrap().end()..]
            .trim_start_matches('\n')
            .to_string();
        (map, body)
    } else {
        (serde_yaml::Mapping::new(), text.to_string())
    }
}

pub fn render_frontmatter(meta: &serde_yaml::Mapping, body: &str) -> String {
    let val = serde_yaml::Value::Mapping(meta.clone());
    let dumped = serde_yaml::to_string(&val).unwrap_or_default();
    let dumped_trimmed = dumped
        .trim_start_matches("---\n")
        .trim_end_matches('\n')
        .to_string();
    let body_clean = if body.trim().is_empty() {
        String::new()
    } else {
        format!("{}\n", body.trim_end())
    };
    format!("---\n{dumped_trimmed}\n---\n\n{body_clean}")
}

fn rel_link(from_file: &Path, to_file: &Path) -> String {
    let from_dir = from_file.parent().unwrap_or_else(|| Path::new("."));
    let from_comps: Vec<Component<'_>> = from_dir.components().collect();
    let to_comps: Vec<Component<'_>> = to_file.components().collect();
    let mut common = 0;
    while common < from_comps.len()
        && common < to_comps.len()
        && from_comps[common] == to_comps[common]
    {
        common += 1;
    }
    let mut rel = PathBuf::new();
    for _ in common..from_comps.len() {
        rel.push("..");
    }
    for comp in &to_comps[common..] {
        rel.push(comp.as_os_str());
    }
    rel.to_string_lossy().replace('\\', "/")
}

fn to_posix(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn dedup_preserve(items: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in items {
        if !item.is_empty() && seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn map_get_str(map: &serde_yaml::Mapping, key: &str) -> String {
    match map.get(serde_yaml::Value::String(key.to_string())) {
        Some(serde_yaml::Value::String(s)) => s.trim().to_string(),
        Some(serde_yaml::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn map_get_str_list(map: &serde_yaml::Mapping, key: &str) -> Vec<String> {
    match map.get(serde_yaml::Value::String(key.to_string())) {
        Some(serde_yaml::Value::Sequence(seq)) => seq
            .iter()
            .filter_map(|v| match v {
                serde_yaml::Value::String(s) => {
                    let t = s.trim();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    }
                }
                _ => None,
            })
            .collect(),
        _ => vec![],
    }
}

fn map_set_str(map: &mut serde_yaml::Mapping, key: &str, val: &str) {
    map.insert(
        serde_yaml::Value::String(key.to_string()),
        serde_yaml::Value::String(val.to_string()),
    );
}

fn map_set_list(map: &mut serde_yaml::Mapping, key: &str, vals: &[String]) {
    let seq = vals
        .iter()
        .map(|s| serde_yaml::Value::String(s.clone()))
        .collect();
    map.insert(
        serde_yaml::Value::String(key.to_string()),
        serde_yaml::Value::Sequence(seq),
    );
}

pub fn discover_topics(repo_dir: &Path) -> BTreeMap<String, PathBuf> {
    let mut topics = BTreeMap::new();
    let idx_dir = repo_dir.join("indexes");
    if !idx_dir.is_dir() {
        return topics;
    }
    let mut files: Vec<PathBuf> = WalkDir::new(&idx_dir)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
        .map(|e| e.into_path())
        .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("md"))
        .collect();
    files.sort();

    for f in files {
        if fs::symlink_metadata(&f)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            continue;
        }
        let Ok(rel) = f.strip_prefix(repo_dir) else {
            continue;
        };
        let rel_s = to_posix(rel);
        if rel_s == "indexes/todo.md"
            || rel_s == "indexes/done.md"
            || rel_s.starts_with("indexes/done/")
            || rel_s.starts_with("indexes/workspaces/")
        {
            continue;
        }
        let Ok(text) = fs::read_to_string(&f) else {
            continue;
        };
        let (meta, _) = split_frontmatter(&text);
        let tid = map_get_str(&meta, "id");
        if !tid.is_empty() && topic_re().is_match(&tid) {
            topics.insert(tid, f);
        }
    }
    topics
}

pub fn discover_workspaces(repo_dir: &Path) -> BTreeMap<String, PathBuf> {
    let mut out = BTreeMap::new();
    let ws_dir = repo_dir.join("indexes").join("workspaces");
    if !ws_dir.is_dir() {
        return out;
    }
    let Ok(rd) = fs::read_dir(&ws_dir) else {
        return out;
    };
    let mut files: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("md"))
        .collect();
    files.sort();

    for f in files {
        if fs::symlink_metadata(&f)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            continue;
        }
        let Ok(text) = fs::read_to_string(&f) else {
            continue;
        };
        let (meta, _) = split_frontmatter(&text);
        let wid = {
            let id = map_get_str(&meta, "id");
            if id.is_empty() {
                f.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            } else {
                id
            }
        };
        if !wid.is_empty() {
            out.insert(wid, f);
        }
    }
    out
}

fn sync_link_in_section(
    file_path: &Path,
    section_heading: &str,
    target_file: &Path,
    title: &str,
    should_exist: bool,
) -> Result<bool, DomainError> {
    let rel = rel_link(file_path, target_file);
    let text = if file_path.exists() {
        fs::read_to_string(file_path)?
    } else {
        String::new()
    };
    let target_suffix = format!("]({rel})");
    let mut changed = false;
    let mut found = false;
    let mut cleaned: Vec<String> = Vec::new();

    for line in text.lines() {
        if line.contains(&target_suffix) && line.trim_start().starts_with("- [") {
            if should_exist && !found {
                let replacement = format!("- [{title}]({rel})");
                if line != replacement {
                    changed = true;
                }
                found = true;
                cleaned.push(replacement);
            } else {
                changed = true;
            }
            continue;
        }
        cleaned.push(line.to_string());
    }

    if should_exist && !found {
        let sec_idx = cleaned.iter().position(|l| l.trim() == section_heading);
        if let Some(si) = sec_idx {
            let mut insert_at = cleaned.len();
            for (j, line) in cleaned.iter().enumerate().skip(si + 1) {
                if line.starts_with("## ") {
                    insert_at = j;
                    break;
                }
            }
            while insert_at > si + 1 && cleaned[insert_at - 1].trim().is_empty() {
                insert_at -= 1;
            }
            if insert_at == si + 1 {
                cleaned.insert(insert_at, String::new());
                insert_at += 1;
            }
            cleaned.insert(insert_at, format!("- [{title}]({rel})"));
        } else {
            if cleaned.last().map(|l| !l.trim().is_empty()).unwrap_or(false) {
                cleaned.push(String::new());
            }
            cleaned.push(section_heading.to_string());
            cleaned.push(String::new());
            cleaned.push(format!("- [{title}]({rel})"));
        }
        changed = true;
    }

    if changed {
        let out = format!("{}\n", cleaned.join("\n").trim_end());
        fs::write(file_path, out)?;
    }
    Ok(changed)
}

fn upsert_workspace_row_in_index(
    repo_dir: &Path,
    ws_id: &str,
    ws_file: &Path,
) -> Result<bool, DomainError> {
    let index_file = repo_dir.join("INDEX.md");
    if !index_file.is_file() {
        return Ok(false);
    }
    let rel = rel_link(&index_file, ws_file);
    let row = format!("| {ws_id} | {ws_id} | 跨 Agent 项目工作区汇集 | [{ws_id}]({rel}) |");
    let text = fs::read_to_string(&index_file)?;
    if text.contains(&format!("({rel})")) {
        return Ok(false);
    }

    let mut lines: Vec<String> = text.lines().map(ToString::to_string).collect();
    let ws_sec = lines
        .iter()
        .position(|l| l.trim().starts_with("## 项目工作区"));

    if let Some(si) = ws_sec {
        let mut inserted = false;
        for i in (si + 1)..lines.len() {
            if lines[i].starts_with("## ") {
                break;
            }
            if lines[i].trim().starts_with("| --- |") {
                let mut j = i + 1;
                while j < lines.len() && lines[j].trim().starts_with('|') {
                    j += 1;
                }
                lines.insert(j, row.clone());
                inserted = true;
                break;
            }
        }
        if !inserted {
            lines.insert(si + 1, row);
        }
    } else {
        lines.extend([
            String::new(),
            "## 项目工作区".to_string(),
            String::new(),
            "| ID | 工作区 | 说明 | 入口 |".to_string(),
            "| --- | --- | --- | --- |".to_string(),
            row,
        ]);
    }

    fs::write(&index_file, format!("{}\n", lines.join("\n").trim_end()))?;
    Ok(true)
}

fn ensure_workspace_index(
    repo_dir: &Path,
    ws_id: &str,
) -> Result<(PathBuf, Vec<String>), DomainError> {
    let ws_dir = repo_dir.join("indexes").join("workspaces");
    fs::create_dir_all(&ws_dir)?;
    let ws_file = ws_dir.join(format!("{ws_id}.md"));
    let mut changed = Vec::new();
    if !ws_file.exists() {
        let mut meta = serde_yaml::Mapping::new();
        map_set_str(&mut meta, "id", ws_id);
        map_set_str(&mut meta, "title", &format!("工作区 · {ws_id}"));
        let body = format!(
            "# 工作区 · {ws_id}\n\n\
             自动汇集不同 Agent 在 `{ws_id}` 工作区下的最终记录与执行过程。\n\n\
             ## 最终记录（events）\n\n\
             ## 执行过程（journal）\n"
        );
        fs::write(&ws_file, render_frontmatter(&meta, &body))?;
        changed.push(to_posix(ws_file.strip_prefix(repo_dir).unwrap()));
    }
    if upsert_workspace_row_in_index(repo_dir, ws_id, &ws_file)? {
        changed.push("INDEX.md".to_string());
    }
    Ok((ws_file, changed))
}

fn sync_link_in_list_file(
    file_path: &Path,
    target_file: &Path,
    title: &str,
    should_exist: bool,
) -> Result<bool, DomainError> {
    let rel = rel_link(file_path, target_file);
    let text = if file_path.exists() {
        fs::read_to_string(file_path)?
    } else {
        String::new()
    };
    let target_suffix = format!("]({rel})");
    let mut new_lines: Vec<String> = Vec::new();
    let mut found = false;
    let mut changed = false;

    for line in text.lines() {
        if line.contains(&target_suffix) && line.trim_start().starts_with("- [") {
            if should_exist {
                let replacement = format!("- [{title}]({rel})");
                if !found {
                    if line != replacement {
                        changed = true;
                    }
                    new_lines.push(replacement);
                    found = true;
                } else {
                    changed = true;
                }
            } else {
                changed = true;
            }
            continue;
        }
        new_lines.push(line.to_string());
    }

    if should_exist && !found {
        if let Some(last) = new_lines.last() {
            if !last.trim().is_empty() && !last.trim_start().starts_with("- ") {
                new_lines.push(String::new());
            }
        }
        new_lines.push(format!("- [{title}]({rel})"));
        changed = true;
    }

    if changed {
        fs::write(file_path, format!("{}\n", new_lines.join("\n").trim_end()))?;
    }
    Ok(changed)
}

fn ensure_annual_done(repo_dir: &Path, year_str: &str) -> Result<PathBuf, DomainError> {
    let done_dir = repo_dir.join("indexes").join("done");
    fs::create_dir_all(&done_dir)?;
    let annual = done_dir.join(format!("{year_str}.md"));
    if !annual.exists() {
        fs::write(&annual, format!("# {year_str} 已完结事项\n\n"))?;
    }
    let done_index = repo_dir.join("indexes").join("done.md");
    sync_link_in_list_file(&done_index, &annual, &format!("{year_str} 年完结清单"), true)?;
    Ok(annual)
}

#[derive(Debug, Clone)]
pub struct MutationPlan {
    pub changed_paths: Vec<String>,
    pub commit_message: String,
    pub slug: String,
    pub force_mr: bool,
    pub mr_reasons: Vec<String>,
    pub summary: JsonMap<String, JsonValue>,
}

#[derive(Debug, Clone)]
pub struct UpsertEventArgs {
    pub event_id: String,
    pub event_type: String,
    pub title: String,
    pub content: String,
    pub summary: Option<String>,
    pub indexes: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
    pub status: Option<String>,
    pub workspace: Option<String>,
    pub sources: Option<Vec<String>>,
    pub journal_note: Option<String>,
    pub mode: String,
    pub expected_revision: Option<String>,
    pub agent_name: String,
}

pub fn upsert_event(repo_dir: &Path, args: UpsertEventArgs) -> Result<MutationPlan, DomainError> {
    let eid = args.event_id.trim().to_ascii_lowercase();
    if !id_re().is_match(&eid) {
        return Err(DomainError::InvalidInput(
            "Invalid event_id: use lowercase letters, digits, '-' or '_' (1-96 chars).".to_string(),
        ));
    }
    let mode = if args.mode.trim().is_empty() {
        "append"
    } else {
        args.mode.trim()
    };
    if mode != "append" && mode != "replace" {
        return Err(DomainError::InvalidInput(
            "mode must be 'append' or 'replace'.".to_string(),
        ));
    }

    let ws_clean = normalize_workspace(args.workspace.as_deref())?;
    let status_clean = args
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    if let Some(ref st) = status_clean {
        if !is_active_status(st) && !is_closed_status(st) {
            let mut allowed: Vec<&str> = ACTIVE_STATUSES
                .iter()
                .chain(CLOSED_STATUSES.iter())
                .copied()
                .collect();
            allowed.sort();
            return Err(DomainError::InvalidInput(format!(
                "Unsupported status '{st}'. Allowed: {allowed:?}"
            )));
        }
    }

    let events_dir = repo_dir.join("events");
    fs::create_dir_all(&events_dir)?;
    let event_path = events_dir.join(format!("{eid}.md"));
    let existed = event_path.exists();

    let (old_meta, old_body, old_rev) = if existed {
        let raw = fs::read_to_string(&event_path)?;
        let rev = compute_revision(&raw);
        let (m, b) = split_frontmatter(&raw);
        (m, b, rev)
    } else {
        (serde_yaml::Mapping::new(), String::new(), String::new())
    };

    let etype = {
        let t = args.event_type.trim();
        if !t.is_empty() {
            t.to_string()
        } else {
            map_get_str(&old_meta, "type")
        }
    };
    if etype.is_empty() {
        return Err(DomainError::InvalidInput("event_type is required.".to_string()));
    }

    let title_clean = {
        let t = args.title.trim();
        if !t.is_empty() {
            t.to_string()
        } else {
            map_get_str(&old_meta, "title")
        }
    };
    if title_clean.is_empty() {
        return Err(DomainError::InvalidInput("title is required.".to_string()));
    }

    if existed && mode == "replace" {
        let Some(exp) = args.expected_revision.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(DomainError::InvalidInput(format!(
                "Replacing existing event 'events/{eid}.md' requires expected_revision from kb_read (current revision: {old_rev}), or use mode='append' to safely add an update without overwriting."
            )));
        };
        if exp != old_rev {
            return Err(DomainError::InvalidInput(format!(
                "Revision conflict on 'events/{eid}.md': expected '{exp}', actual '{old_rev}'. Call kb_read to inspect the latest content before replacing."
            )));
        }
    }

    let today = Local::now().format("%Y-%m-%d").to_string();
    let topic_map = discover_topics(repo_dir);

    let old_indexes: Vec<String> = map_get_str_list(&old_meta, "indexes")
        .into_iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let resolved_indexes = match args.indexes {
        None => old_indexes,
        Some(inc) => {
            let incoming: Vec<String> = inc
                .into_iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if existed && mode == "append" {
                dedup_preserve([old_indexes, incoming].concat())
            } else {
                dedup_preserve(incoming)
            }
        }
    };

    let unknown: Vec<&String> = resolved_indexes
        .iter()
        .filter(|t| !topic_map.contains_key(*t))
        .collect();
    if !unknown.is_empty() {
        let avail: Vec<&String> = topic_map.keys().collect();
        return Err(DomainError::InvalidInput(format!(
            "Unknown topic id(s): {unknown:?}. Create them first with kb_manage_topic, or choose from existing topics: {avail:?}"
        )));
    }

    let old_tags = map_get_str_list(&old_meta, "tags");
    let resolved_tags = match args.tags {
        None => old_tags,
        Some(inc) => {
            let incoming: Vec<String> = inc
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if existed && mode == "append" {
                dedup_preserve([old_tags, incoming].concat())
            } else {
                dedup_preserve(incoming)
            }
        }
    };

    let agent_lower = args.agent_name.trim().to_ascii_lowercase();
    let created_by = {
        let prev = map_get_str(&old_meta, "created_by").to_ascii_lowercase();
        if prev.is_empty() {
            agent_lower.clone()
        } else {
            prev
        }
    };
    let old_contributors: Vec<String> = map_get_str_list(&old_meta, "contributors")
        .into_iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let mut contrib_all = vec![created_by.clone()];
    contrib_all.extend(old_contributors);
    contrib_all.push(agent_lower.clone());
    let resolved_contributors = dedup_preserve(contrib_all);

    let mut old_ws = Vec::new();
    for w in map_get_str_list(&old_meta, "workspaces") {
        if let Ok(norm) = normalize_workspace(Some(&w)) {
            if !norm.is_empty() {
                old_ws.push(norm);
            }
        }
    }
    if !ws_clean.is_empty() {
        old_ws.push(ws_clean.clone());
    }
    let resolved_workspaces = dedup_preserve(old_ws);

    let old_sources = map_get_str_list(&old_meta, "sources");
    let resolved_sources = match args.sources {
        None => old_sources,
        Some(inc) => {
            let incoming: Vec<String> = inc
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if existed && mode == "append" {
                dedup_preserve([old_sources, incoming].concat())
            } else {
                dedup_preserve(incoming)
            }
        }
    };

    let effective_status = if existed && mode == "append" && status_clean.is_none() {
        let prev = map_get_str(&old_meta, "status");
        if prev.is_empty() { None } else { Some(prev) }
    } else {
        status_clean
    };

    let final_body = if existed && mode == "append" {
        let addition = args.content.trim();
        if addition.is_empty() {
            return Err(DomainError::InvalidInput(
                "content must not be empty when appending.".to_string(),
            ));
        }
        let stamp = Local::now().format("%Y-%m-%d %H:%M").to_string();
        let who = if ws_clean.is_empty() {
            agent_lower.clone()
        } else {
            format!("{agent_lower} @ {ws_clean}")
        };
        format!("{}\n\n## {stamp} · {who}\n\n{addition}\n", old_body.trim_end())
    } else {
        args.content.clone()
    };

    let resolved_summary = if let Some(s) = args.summary.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        truncate_chars(s, 160)
    } else {
        let prev = map_get_str(&old_meta, "summary");
        if existed && mode == "append" && !prev.is_empty() {
            prev
        } else {
            extract_auto_summary(&final_body, 140)
        }
    };

    let created_date = {
        let prev = map_get_str(&old_meta, "created");
        if prev.is_empty() { today.clone() } else { prev }
    };

    let mut meta = serde_yaml::Mapping::new();
    map_set_str(&mut meta, "id", &eid);
    map_set_str(&mut meta, "type", &etype);
    map_set_str(&mut meta, "title", &title_clean);
    if !resolved_summary.is_empty() {
        map_set_str(&mut meta, "summary", &resolved_summary);
    }
    map_set_str(&mut meta, "created", &created_date);
    map_set_str(&mut meta, "updated", &today);
    map_set_str(&mut meta, "created_by", &created_by);
    map_set_str(&mut meta, "updated_by", &agent_lower);
    map_set_list(&mut meta, "contributors", &resolved_contributors);
    map_set_list(&mut meta, "workspaces", &resolved_workspaces);
    map_set_list(&mut meta, "indexes", &resolved_indexes);
    if !resolved_sources.is_empty() {
        map_set_list(&mut meta, "sources", &resolved_sources);
    }
    if !resolved_tags.is_empty() {
        map_set_list(&mut meta, "tags", &resolved_tags);
    }
    if let Some(ref st) = effective_status {
        map_set_str(&mut meta, "status", st);
    }

    let rendered = render_frontmatter(&meta, &final_body);
    let new_rev = compute_revision(&rendered);
    fs::write(&event_path, &rendered)?;

    let mut changed = vec![format!("events/{eid}.md")];

    for (tid, tpath) in &topic_map {
        let should = resolved_indexes.contains(tid);
        if sync_link_in_list_file(tpath, &event_path, &title_clean, should)? {
            changed.push(to_posix(tpath.strip_prefix(repo_dir).unwrap()));
        }
    }

    let existing_ws_map = discover_workspaces(repo_dir);
    for ws_id in &resolved_workspaces {
        let (ws_file, ws_changed) = ensure_workspace_index(repo_dir, ws_id)?;
        changed.extend(ws_changed);
        if sync_link_in_section(&ws_file, "## 最终记录（events）", &event_path, &title_clean, true)? {
            changed.push(to_posix(ws_file.strip_prefix(repo_dir).unwrap()));
        }
    }
    for (ws_id, ws_file) in &existing_ws_map {
        if !resolved_workspaces.contains(ws_id)
            && sync_link_in_section(ws_file, "## 最终记录（events）", &event_path, &title_clean, false)?
        {
            changed.push(to_posix(ws_file.strip_prefix(repo_dir).unwrap()));
        }
    }

    let todo_path = repo_dir.join("indexes").join("todo.md");
    let done_dir = repo_dir.join("indexes").join("done");
    let existing_annuals: Vec<PathBuf> = if done_dir.is_dir() {
        let mut v: Vec<PathBuf> = fs::read_dir(&done_dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("md"))
            .collect();
        v.sort();
        v
    } else {
        vec![]
    };

    if let Some(ref st) = effective_status {
        if is_active_status(st) {
            if sync_link_in_list_file(&todo_path, &event_path, &title_clean, true)? {
                changed.push("indexes/todo.md".to_string());
            }
            for af in &existing_annuals {
                if sync_link_in_list_file(af, &event_path, &title_clean, false)? {
                    changed.push(to_posix(af.strip_prefix(repo_dir).unwrap()));
                }
            }
        } else if is_closed_status(st) {
            if sync_link_in_list_file(&todo_path, &event_path, &title_clean, false)? {
                changed.push("indexes/todo.md".to_string());
            }
            let year_str = &today[..4];
            let target_annual = ensure_annual_done(repo_dir, year_str)?;
            changed.push("indexes/done.md".to_string());
            for af in &existing_annuals {
                if af != &target_annual
                    && sync_link_in_list_file(af, &event_path, &title_clean, false)?
                {
                    changed.push(to_posix(af.strip_prefix(repo_dir).unwrap()));
                }
            }
            if sync_link_in_list_file(&target_annual, &event_path, &title_clean, true)? {
                changed.push(to_posix(target_annual.strip_prefix(repo_dir).unwrap()));
            }
        }
    } else {
        if sync_link_in_list_file(&todo_path, &event_path, &title_clean, false)? {
            changed.push("indexes/todo.md".to_string());
        }
        for af in &existing_annuals {
            if sync_link_in_list_file(af, &event_path, &title_clean, false)? {
                changed.push(to_posix(af.strip_prefix(repo_dir).unwrap()));
            }
        }
    }

    let mut sensitive = detect_sensitive(&rendered);
    let mut journal_rel: Option<String> = None;

    // Combined session write: optionally append a journal note in the same atomic Git transaction!
    if let Some(jnote) = args.journal_note.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let jplan = append_journal(
            repo_dir,
            AppendJournalArgs {
                content: jnote.to_string(),
                entry_date: Some(today.clone()),
                event_ids: Some(vec![eid.clone()]),
                workspace: if ws_clean.is_empty() { None } else { Some(ws_clean.clone()) },
                source_refs: if resolved_sources.is_empty() { None } else { Some(resolved_sources.clone()) },
                agent_name: agent_lower.clone(),
            },
        )?;
        changed.extend(jplan.changed_paths);
        if let Some(p) = jplan.summary.get("path").and_then(|v| v.as_str()) {
            journal_rel = Some(p.to_string());
        }
        for r in jplan.mr_reasons {
            if let Some(tag) = r.strip_prefix("sensitive:") {
                if !sensitive.iter().any(|s| s == tag) {
                    sensitive.push(tag.to_string());
                }
            }
        }
    }

    changed.sort();
    changed.dedup();

    let mr_reasons: Vec<String> = sensitive.iter().map(|s| format!("sensitive:{s}")).collect();
    let action = if existed {
        if mode == "append" { "append" } else { "replace" }
    } else {
        "create"
    };
    let ws_note = if ws_clean.is_empty() {
        String::new()
    } else {
        format!(" @{ws_clean}")
    };

    let mut summary = JsonMap::new();
    summary.insert("action".into(), json!(action));
    summary.insert("mode".into(), json!(mode));
    summary.insert("path".into(), json!(format!("events/{eid}.md")));
    summary.insert("revision".into(), json!(new_rev));
    summary.insert("created_by".into(), json!(created_by));
    summary.insert("updated_by".into(), json!(agent_lower));
    summary.insert("contributors".into(), json!(resolved_contributors));
    summary.insert("workspaces".into(), json!(resolved_workspaces));
    summary.insert("sources".into(), json!(resolved_sources));
    summary.insert("indexes".into(), json!(resolved_indexes));
    summary.insert("event_status".into(), json!(effective_status.unwrap_or_default()));
    summary.insert("sensitive_hits".into(), json!(sensitive));
    if let Some(jp) = journal_rel {
        summary.insert("journal_path".into(), json!(jp));
    }

    Ok(MutationPlan {
        changed_paths: changed,
        commit_message: format!("kb(events): {action} {eid}{ws_note} ({title_clean})"),
        slug: format!("event-{eid}"),
        force_mr: !mr_reasons.is_empty(),
        mr_reasons,
        summary,
    })
}

#[derive(Debug, Clone)]
pub struct AppendJournalArgs {
    pub content: String,
    pub entry_date: Option<String>,
    pub event_ids: Option<Vec<String>>,
    pub workspace: Option<String>,
    pub source_refs: Option<Vec<String>>,
    pub agent_name: String,
}

pub fn append_journal(
    repo_dir: &Path,
    args: AppendJournalArgs,
) -> Result<MutationPlan, DomainError> {
    let dstr = args
        .entry_date
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| Local::now().format("%Y-%m-%d").to_string());
    if !date_re().is_match(&dstr) {
        return Err(DomainError::InvalidInput(
            "entry_date must be YYYY-MM-DD.".to_string(),
        ));
    }
    let body = args.content.trim();
    if body.is_empty() {
        return Err(DomainError::InvalidInput(
            "content must not be empty.".to_string(),
        ));
    }
    let ws_clean = normalize_workspace(args.workspace.as_deref())?;

    let parts: Vec<&str> = dstr.split('-').collect();
    let jpath = repo_dir
        .join("journal")
        .join(parts[0])
        .join(parts[1])
        .join(format!("{dstr}.md"));
    if let Some(p) = jpath.parent() {
        fs::create_dir_all(p)?;
    }

    let mut link_lines = Vec::new();
    for raw_eid in args.event_ids.unwrap_or_default() {
        let clean_id = raw_eid.trim().to_ascii_lowercase();
        let target = repo_dir.join("events").join(format!("{clean_id}.md"));
        if !target.is_file() {
            return Err(DomainError::InvalidInput(format!(
                "Referenced event not found: events/{clean_id}.md"
            )));
        }
        let text = fs::read_to_string(&target)?;
        let (meta, _) = split_frontmatter(&text);
        let title = {
            let t = map_get_str(&meta, "title");
            if t.is_empty() { clean_id } else { t }
        };
        link_lines.push(format!("- [{title}]({})", rel_link(&jpath, &target)));
    }

    let src_lines: Vec<String> = args
        .source_refs
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| format!("- {s}"))
        .collect();

    let now_hm = Local::now().format("%H:%M").to_string();
    let agent_lower = args.agent_name.trim().to_ascii_lowercase();
    let who = if ws_clean.is_empty() {
        agent_lower.clone()
    } else {
        format!("{agent_lower} @ {ws_clean}")
    };
    let mut section = format!("\n## {now_hm} · {who}\n\n{body}\n");
    if !src_lines.is_empty() {
        section.push_str("\n数据来源：\n");
        section.push_str(&src_lines.join("\n"));
        section.push('\n');
    }
    if !link_lines.is_empty() {
        section.push_str("\n关联记录：\n");
        section.push_str(&link_lines.join("\n"));
        section.push('\n');
    }

    if jpath.exists() {
        let existing = fs::read_to_string(&jpath)?;
        fs::write(&jpath, format!("{}\n{section}", existing.trim_end()))?;
    } else {
        fs::write(&jpath, format!("# {dstr} 执行日志\n{section}"))?;
    }

    let rel = to_posix(jpath.strip_prefix(repo_dir).unwrap());
    let mut changed = vec![rel.clone()];
    if !ws_clean.is_empty() {
        let (ws_file, ws_changed) = ensure_workspace_index(repo_dir, &ws_clean)?;
        changed.extend(ws_changed);
        if sync_link_in_section(
            &ws_file,
            "## 执行过程（journal）",
            &jpath,
            &format!("{dstr} 执行日志"),
            true,
        )? {
            changed.push(to_posix(ws_file.strip_prefix(repo_dir).unwrap()));
        }
    }
    changed.sort();
    changed.dedup();

    let sensitive = detect_sensitive(&section);
    let mr_reasons: Vec<String> = sensitive.iter().map(|s| format!("sensitive:{s}")).collect();
    let ws_note = if ws_clean.is_empty() {
        String::new()
    } else {
        format!(" @{ws_clean}")
    };

    let mut summary = JsonMap::new();
    summary.insert("path".into(), json!(rel));
    summary.insert("date".into(), json!(dstr));
    summary.insert("agent".into(), json!(agent_lower));
    summary.insert("workspace".into(), json!(ws_clean));
    summary.insert("sensitive_hits".into(), json!(sensitive));

    Ok(MutationPlan {
        changed_paths: changed,
        commit_message: format!("kb(journal): append {dstr}{ws_note}"),
        slug: format!("journal-{dstr}"),
        force_mr: !mr_reasons.is_empty(),
        mr_reasons,
        summary,
    })
}

fn upsert_topic_row(
    parent_file: &Path,
    topic_id: &str,
    title: &str,
    scope: &str,
    topic_file: &Path,
) -> Result<(), DomainError> {
    let rel = rel_link(parent_file, topic_file);
    let row = format!("| {topic_id} | {title} | {scope} | [{title}]({rel}) |");
    let text = fs::read_to_string(parent_file)?;
    let mut lines: Vec<String> = text.lines().map(ToString::to_string).collect();

    let prefix = format!("| {topic_id} |");
    for line in &mut lines {
        if line.trim().starts_with(&prefix) {
            *line = row;
            fs::write(parent_file, format!("{}\n", lines.join("\n").trim_end()))?;
            return Ok(());
        }
    }

    let mut start_scan = 0;
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.starts_with("## 主题索引") || t.starts_with("## 子主题") {
            start_scan = i + 1;
            break;
        }
    }

    let mut inserted = false;
    for i in start_scan..lines.len() {
        if lines[i].starts_with("## ") && i > start_scan {
            break;
        }
        if lines[i].trim().starts_with("| --- | --- | --- | --- |") {
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim().starts_with('|') {
                j += 1;
            }
            lines.insert(j, row.clone());
            inserted = true;
            break;
        }
    }

    if !inserted {
        lines.extend([
            String::new(),
            "## 子主题".to_string(),
            String::new(),
            "| ID | 分类名称 | 收录范围 | 入口 |".to_string(),
            "| --- | --- | --- | --- |".to_string(),
            row,
        ]);
    }
    fs::write(parent_file, format!("{}\n", lines.join("\n").trim_end()))?;
    Ok(())
}

pub fn manage_topic(
    repo_dir: &Path,
    topic_id: &str,
    title: &str,
    scope: &str,
    parent_id: Option<&str>,
) -> Result<MutationPlan, DomainError> {
    let tid = topic_id.trim().to_ascii_lowercase();
    if !topic_re().is_match(&tid) || tid == "todo" || tid == "done" {
        return Err(DomainError::InvalidInput(
            "Invalid topic_id: lowercase letters/digits/-/_ starting with a letter; not 'todo'/'done'."
                .to_string(),
        ));
    }
    let title_clean = title.trim();
    let scope_clean = scope.trim().replace('|', "／");
    if title_clean.is_empty() || scope_clean.is_empty() {
        return Err(DomainError::InvalidInput(
            "Both title and scope are required.".to_string(),
        ));
    }

    let topics = discover_topics(repo_dir);
    let mut changed = Vec::new();
    let (action, tpath) = if let Some(existing) = topics.get(&tid) {
        let raw = fs::read_to_string(existing)?;
        let (mut meta, body) = split_frontmatter(&raw);
        map_set_str(&mut meta, "id", &tid);
        map_set_str(&mut meta, "title", title_clean);
        map_set_str(&mut meta, "scope", &scope_clean);
        fs::write(existing, render_frontmatter(&meta, &body))?;
        changed.push(to_posix(existing.strip_prefix(repo_dir).unwrap()));

        let parent_file = parent_id
            .map(|p| p.trim().to_ascii_lowercase())
            .and_then(|p| topics.get(&p).cloned())
            .unwrap_or_else(|| repo_dir.join("INDEX.md"));
        if parent_file.exists()
            && fs::read_to_string(&parent_file)?.contains(&format!("| {tid} |"))
        {
            upsert_topic_row(&parent_file, &tid, title_clean, &scope_clean, existing)?;
            changed.push(to_posix(parent_file.strip_prefix(repo_dir).unwrap()));
        }
        ("update", existing.clone())
    } else {
        let (parent_file, new_path) = if let Some(pid_raw) = parent_id.map(str::trim).filter(|s| !s.is_empty()) {
            let pid = pid_raw.to_ascii_lowercase();
            let pf = topics.get(&pid).ok_or_else(|| {
                DomainError::InvalidInput(format!("Parent topic '{pid}' does not exist."))
            })?;
            let np = pf.parent().unwrap().join(&pid).join(format!("{tid}.md"));
            (pf.clone(), np)
        } else {
            (
                repo_dir.join("INDEX.md"),
                repo_dir.join("indexes").join(format!("{tid}.md")),
            )
        };
        if let Some(p) = new_path.parent() {
            fs::create_dir_all(p)?;
        }
        let mut meta = serde_yaml::Mapping::new();
        map_set_str(&mut meta, "id", &tid);
        map_set_str(&mut meta, "title", title_clean);
        map_set_str(&mut meta, "scope", &scope_clean);
        let body = format!("# {title_clean}\n\n## 收录范围\n\n{scope_clean}\n\n## 元事件\n");
        fs::write(&new_path, render_frontmatter(&meta, &body))?;
        upsert_topic_row(&parent_file, &tid, title_clean, &scope_clean, &new_path)?;
        changed.push(to_posix(new_path.strip_prefix(repo_dir).unwrap()));
        changed.push(to_posix(parent_file.strip_prefix(repo_dir).unwrap()));
        ("create", new_path)
    };

    changed.sort();
    changed.dedup();
    let rel_tpath = to_posix(tpath.strip_prefix(repo_dir).unwrap());
    let mut summary = JsonMap::new();
    summary.insert("action".into(), json!(action));
    summary.insert("topic_id".into(), json!(tid));
    summary.insert("path".into(), json!(rel_tpath));

    Ok(MutationPlan {
        changed_paths: changed,
        commit_message: format!("kb(indexes): {action} topic {tid} ({title_clean})"),
        slug: format!("topic-{tid}"),
        force_mr: false,
        mr_reasons: vec![],
        summary,
    })
}

pub fn resolve_read_path(repo_dir: &Path, id_or_path: &str) -> Result<PathBuf, DomainError> {
    let raw = id_or_path.trim();
    if raw.is_empty() {
        return Err(DomainError::InvalidInput(
            "id_or_path is required.".to_string(),
        ));
    }
    let mut candidates = Vec::new();
    if !raw.contains('/') && !raw.ends_with(".md") {
        candidates.push(repo_dir.join("events").join(format!("{raw}.md")));
        candidates.push(repo_dir.join("indexes").join(format!("{raw}.md")));
        candidates.push(repo_dir.join("indexes").join("workspaces").join(format!("{raw}.md")));
    }
    candidates.push(repo_dir.join(raw));

    let root = fs::canonicalize(repo_dir)?;
    for cand in candidates {
        if fs::symlink_metadata(&cand)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(DomainError::InvalidInput(
                "Symlinks are not allowed.".to_string(),
            ));
        }
        if let Ok(resolved) = fs::canonicalize(&cand) {
            if !resolved.starts_with(&root) {
                return Err(DomainError::InvalidInput(
                    "Path escapes repository boundary.".to_string(),
                ));
            }
            if resolved.is_file() {
                return Ok(resolved);
            }
        }
    }
    Err(DomainError::NotFound(id_or_path.to_string()))
}

#[derive(Debug, Clone, Serialize)]
pub struct SectionOutline {
    pub heading: String,
    pub start_line: usize,
    pub end_line: usize,
    pub chars: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReadDocResult {
    pub kb: String,
    pub path: String,
    pub revision: String,
    pub view: String,
    pub total_lines: usize,
    pub total_chars: usize,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outline: Vec<SectionOutline>,
    pub content: String,
}

#[derive(Debug, Clone, Default)]
pub struct ReadOptions {
    pub view: String, // "full" | "outline" | "tail" | "section"
    pub sections: Vec<String>,
    pub tail_n: usize,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    pub max_chars: usize,
}

pub fn read_doc_view(
    kb_key: &str,
    repo_dir: &Path,
    id_or_path: &str,
    opts: &ReadOptions,
) -> Result<ReadDocResult, DomainError> {
    let resolved = resolve_read_path(repo_dir, id_or_path)?;
    let root = fs::canonicalize(repo_dir)?;
    let rel = to_posix(resolved.strip_prefix(&root).unwrap());
    let raw = fs::read_to_string(&resolved)?;
    let rev = compute_revision(&raw);
    let lines: Vec<&str> = raw.lines().collect();
    let total_lines = lines.len();
    let total_chars = raw.chars().count();
    let parsed_sections = parse_markdown_sections(&raw);
    let outline: Vec<SectionOutline> = parsed_sections
        .iter()
        .map(|s| SectionOutline {
            heading: s.heading.clone(),
            start_line: s.start_line,
            end_line: s.end_line,
            chars: s.body.chars().count(),
        })
        .collect();

    let view = if opts.view.is_empty() {
        if opts.start_line.is_some() || opts.end_line.is_some() || !opts.sections.is_empty() {
            "section"
        } else {
            "full"
        }
    } else {
        opts.view.as_str()
    };

    let max_chars = if opts.max_chars == 0 {
        12_000
    } else {
        opts.max_chars.clamp(200, 100_000)
    };

    let front_block = front_re()
        .find(&raw)
        .map(|m| raw[..m.end()].trim_end().to_string())
        .unwrap_or_default();

    let (rendered_body, mut truncated) = match view {
        "outline" => {
            let mut out = String::new();
            if !front_block.is_empty() {
                out.push_str(&front_block);
                out.push_str("\n\n");
            }
            out.push_str("## Sections\n");
            for s in &outline {
                out.push_str(&format!(
                    "- {} (L{}-L{}, {} chars)\n",
                    s.heading, s.start_line, s.end_line, s.chars
                ));
            }
            (out, false)
        }
        "tail" => {
            let n = if opts.tail_n == 0 { 3 } else { opts.tail_n };
            let mut out = String::new();
            if !front_block.is_empty() {
                out.push_str(&front_block);
                out.push_str("\n\n");
            }
            if let Some(intro) = parsed_sections.first().filter(|s| s.heading == "(intro)") {
                out.push_str(&intro.body);
                out.push_str("\n\n");
            }
            let non_intro: Vec<_> = parsed_sections
                .iter()
                .filter(|s| s.heading != "(intro)")
                .collect();
            let skip = non_intro.len().saturating_sub(n);
            if skip > 0 {
                out.push_str(&format!(
                    "... ({skip} earlier section(s) omitted; use view='outline' or sections=[...] to read them)\n\n"
                ));
            }
            for s in non_intro.into_iter().skip(skip) {
                out.push_str(&format!("## {}\n{}\n\n", s.heading, s.body));
            }
            (out.trim_end().to_string(), skip > 0)
        }
        "section" => {
            if opts.start_line.is_some() || opts.end_line.is_some() {
                let s = opts.start_line.unwrap_or(1).max(1);
                let e = opts.end_line.unwrap_or(total_lines).min(total_lines);
                let slice = if s <= e && s <= total_lines {
                    lines[(s - 1)..e].join("\n")
                } else {
                    String::new()
                };
                (slice, s > 1 || e < total_lines)
            } else {
                let filters: Vec<String> = opts
                    .sections
                    .iter()
                    .map(|x| x.trim().to_lowercase())
                    .filter(|x| !x.is_empty())
                    .collect();
                let mut out = String::new();
                if !front_block.is_empty() {
                    out.push_str(&front_block);
                    out.push_str("\n\n");
                }
                let mut matched = 0usize;
                for s in &parsed_sections {
                    let h_low = s.heading.to_lowercase();
                    if filters.iter().any(|f| h_low.contains(f)) {
                        matched += 1;
                        if s.heading == "(intro)" {
                            out.push_str(&s.body);
                        } else {
                            out.push_str(&format!("## {}\n{}", s.heading, s.body));
                        }
                        out.push_str("\n\n");
                    }
                }
                if matched == 0 {
                    out.push_str("(No matching sections found. Available sections listed in outline.)");
                }
                (out.trim_end().to_string(), matched < parsed_sections.len())
            }
        }
        _ => (raw.clone(), false),
    };

    let content = if rendered_body.chars().count() > max_chars {
        truncated = true;
        format!(
            "{}\n\n... [truncated at {max_chars} chars of {total_chars}; use view='outline'|'tail'|'section']",
            truncate_chars(&rendered_body, max_chars)
        )
    } else {
        rendered_body
    };

    Ok(ReadDocResult {
        kb: kb_key.to_string(),
        path: rel,
        revision: rev,
        view: view.to_string(),
        total_lines,
        total_chars,
        truncated,
        outline: if view == "outline" || truncated {
            outline
        } else {
            vec![]
        },
        content,
    })
}

pub fn read_overview_sections(
    repo_dir: &Path,
    recent_commits: Vec<String>,
) -> JsonMap<String, JsonValue> {
    let index_md = fs::read_to_string(repo_dir.join("INDEX.md")).unwrap_or_default();
    let todo_md = fs::read_to_string(repo_dir.join("indexes").join("todo.md")).unwrap_or_default();
    let topics: Vec<String> = discover_topics(repo_dir).into_keys().collect();
    let workspaces: Vec<String> = discover_workspaces(repo_dir).into_keys().collect();

    let mut out = JsonMap::new();
    out.insert("index_md".into(), json!(index_md));
    out.insert("todo_md".into(), json!(todo_md));
    out.insert("topics".into(), json!(topics));
    out.insert("workspaces".into(), json!(workspaces));
    out.insert("recent_commits".into(), json!(recent_commits));
    out
}
