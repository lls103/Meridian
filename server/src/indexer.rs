//! High-performance SQLite WAL + FTS5 (trigram) section-aware search & brief engine.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::NaiveDate;
use regex::Regex;
use rusqlite::{params_from_iter, types::Value as SqlValue, Connection, OpenFlags};
use serde::Serialize;
use walkdir::WalkDir;

use crate::validator::{front_re, is_active_status};

#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub kb: String,
    pub path: String,
    pub id: String,
    #[serde(rename = "type")]
    pub doc_type: String,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub contributors: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub updated: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub matched_section: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section_lines: Option<(usize, usize)>,
    pub snippet: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BriefEventItem {
    pub id: String,
    pub path: String,
    pub title: String,
    pub doc_type: String,
    pub status: String,
    pub updated: String,
    pub updated_by: String,
    pub contributors: Vec<String>,
    pub summary: String,
    pub latest_heading: String,
    pub char_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct BriefActivityItem {
    pub path: String,
    pub doc_title: String,
    pub heading: String,
    pub agent: String,
    pub workspace: String,
    pub updated: String,
    pub start_line: usize,
    pub end_line: usize,
    pub excerpt: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceBrief {
    pub kb: String,
    pub workspace: String,
    pub events: Vec<BriefEventItem>,
    pub active_todos: Vec<BriefEventItem>,
    pub recent_activity: Vec<BriefActivityItem>,
}

#[derive(Debug, Clone)]
pub struct ParsedSection {
    pub section_idx: usize,
    pub heading: String,
    pub start_line: usize,
    pub end_line: usize,
    pub agent: String,
    pub workspace: String,
    pub body: String,
}

#[derive(Debug, Clone)]
struct ParsedDoc {
    path: String,
    doc_id: String,
    doc_type: String,
    title: String,
    summary: String,
    status: String,
    indexes: String,
    workspaces: String,
    contributors: String,
    updated_by: String,
    tags: String,
    updated: String,
    char_count: usize,
    body: String,
    sections: Vec<ParsedSection>,
}

fn h1_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^#\s+(.+)$").unwrap())
}

fn heading_attr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^##\s+[^\n·]+·\s*([a-z0-9_-]+)(?:\s*@\s*([^\s\n]+))?").unwrap()
    })
}

fn term_split_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\s,，、;；|/]+").unwrap())
}

fn yaml_as_str_list(val: Option<&serde_yaml::Value>) -> Vec<String> {
    match val {
        Some(serde_yaml::Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                vec![]
            } else {
                vec![t.to_string()]
            }
        }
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
                serde_yaml::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect(),
        _ => vec![],
    }
}

fn yaml_as_str(val: Option<&serde_yaml::Value>) -> String {
    match val {
        Some(serde_yaml::Value::String(s)) => s.trim().to_string(),
        Some(serde_yaml::Value::Number(n)) => n.to_string(),
        Some(serde_yaml::Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

pub fn extract_auto_summary(body: &str, max_chars: usize) -> String {
    let mut collected = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with("```")
            || trimmed.starts_with("| ---")
        {
            if !collected.is_empty() && trimmed.starts_with('#') {
                break;
            }
            continue;
        }
        let clean = trimmed
            .trim_start_matches(['-', '*', '>'])
            .trim()
            .replace("**", "");
        if !clean.is_empty() {
            collected.push(clean);
        }
        let joined = collected.join(" ");
        if joined.chars().count() >= max_chars {
            return truncate_chars(&joined, max_chars);
        }
    }
    truncate_chars(&collected.join(" "), max_chars)
}

pub fn parse_markdown_sections(full_text: &str) -> Vec<ParsedSection> {
    let lines: Vec<&str> = full_text.lines().collect();
    let body_start_line = match front_re().find(full_text) {
        Some(m) => full_text[..m.end()].lines().count() + 1,
        None => 1,
    };

    let mut sections = Vec::new();
    let mut cur_heading = "(intro)".to_string();
    let mut cur_start = body_start_line;
    let mut cur_lines: Vec<&str> = Vec::new();
    let mut in_fence = false;

    let flush = |sections: &mut Vec<ParsedSection>,
                 heading: &str,
                 start_line: usize,
                 end_line: usize,
                 buf: &[&str]| {
        let body = buf.join("\n").trim().to_string();
        if body.is_empty() && heading == "(intro)" {
            return;
        }
        let (agent, workspace) = if let Some(caps) = heading_attr_re().captures(heading) {
            (
                caps.get(1)
                    .map(|m| m.as_str().trim().to_ascii_lowercase())
                    .unwrap_or_default(),
                caps.get(2)
                    .map(|m| m.as_str().trim().to_string())
                    .unwrap_or_default(),
            )
        } else {
            (String::new(), String::new())
        };
        let clean_heading = heading.trim_start_matches('#').trim().to_string();
        let idx = sections.len();
        sections.push(ParsedSection {
            section_idx: idx,
            heading: clean_heading,
            start_line,
            end_line: end_line.max(start_line),
            agent,
            workspace,
            body,
        });
    };

    for (idx0, line) in lines.iter().enumerate() {
        let line_no = idx0 + 1;
        if line_no < body_start_line {
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        }
        if !in_fence && line.starts_with("## ") {
            if line_no > cur_start || !cur_lines.is_empty() {
                flush(
                    &mut sections,
                    &cur_heading,
                    cur_start,
                    line_no.saturating_sub(1),
                    &cur_lines,
                );
            }
            cur_heading = (*line).to_string();
            cur_start = line_no;
            cur_lines.clear();
        } else {
            cur_lines.push(line);
        }
    }

    if !cur_lines.is_empty() || cur_heading != "(intro)" {
        flush(
            &mut sections,
            &cur_heading,
            cur_start,
            lines.len().max(cur_start),
            &cur_lines,
        );
    }
    sections
}

fn parse_doc(path: &str, text: &str) -> ParsedDoc {
    let mut meta = serde_yaml::Mapping::new();
    let body = if let Some(caps) = front_re().captures(text) {
        if let Some(m) = caps.get(1) {
            if let Ok(serde_yaml::Value::Mapping(map)) = serde_yaml::from_str(m.as_str()) {
                meta = map;
            }
        }
        text[caps.get(0).unwrap().end()..].trim().to_string()
    } else {
        text.trim().to_string()
    };

    let get = |k: &str| meta.get(serde_yaml::Value::String(k.to_string()));

    let mut title = yaml_as_str(get("title"));
    if title.is_empty() {
        title = h1_re()
            .captures(&body)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_else(|| {
                Path::new(path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(path)
                    .to_string()
            });
    }

    let raw_indexes = yaml_as_str_list(get("indexes"));
    let raw_tags = yaml_as_str_list(get("tags"));
    let mut raw_workspaces = yaml_as_str_list(get("workspaces"));
    let mut raw_contributors = yaml_as_str_list(get("contributors"));
    let updated_by = yaml_as_str(get("updated_by")).to_ascii_lowercase();

    for key in ["created_by", "updated_by"] {
        let v = yaml_as_str(get(key)).to_ascii_lowercase();
        if !v.is_empty() && !raw_contributors.contains(&v) {
            raw_contributors.push(v);
        }
    }

    let sections = parse_markdown_sections(text);
    for sec in &sections {
        if !sec.agent.is_empty() && !raw_contributors.contains(&sec.agent) {
            raw_contributors.push(sec.agent.clone());
        }
        if !sec.workspace.is_empty() && !raw_workspaces.contains(&sec.workspace) {
            raw_workspaces.push(sec.workspace.clone());
        }
    }

    let mut doc_type = yaml_as_str(get("type"));
    if doc_type.is_empty() {
        doc_type = if path.starts_with("journal/") {
            "journal".to_string()
        } else if path.starts_with("documents/") {
            "source".to_string()
        } else if path.starts_with("indexes/workspaces/") {
            "workspace_index".to_string()
        } else {
            "note".to_string()
        };
    }

    let mut updated = yaml_as_str(get("updated"));
    if updated.is_empty() && path.starts_with("journal/") {
        if let Some(stem) = Path::new(path).file_stem().and_then(|s| s.to_str()) {
            if stem.len() == 10 {
                updated = stem.to_string();
            }
        }
    }

    let mut summary = yaml_as_str(get("summary"));
    if summary.is_empty() {
        summary = extract_auto_summary(&body, 140);
    }

    let doc_id = {
        let id = yaml_as_str(get("id"));
        if id.is_empty() {
            Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(path)
                .to_string()
        } else {
            id
        }
    };

    let final_updated_by = if !updated_by.is_empty() {
        updated_by
    } else {
        sections
            .iter()
            .rev()
            .find(|s| !s.agent.is_empty())
            .map(|s| s.agent.clone())
            .or_else(|| raw_contributors.last().cloned())
            .unwrap_or_default()
    };

    ParsedDoc {
        path: path.to_string(),
        doc_id,
        doc_type,
        title,
        summary,
        status: yaml_as_str(get("status")),
        indexes: raw_indexes.join(","),
        workspaces: raw_workspaces.join(","),
        contributors: raw_contributors.join(","),
        updated_by: final_updated_by,
        tags: raw_tags.join(","),
        updated,
        char_count: text.chars().count(),
        body,
        sections,
    }
}

pub struct RepoIndexer {
    pub kb_key: String,
    pub db_path: PathBuf,
    /// Persistent write connection (protected by Mutex, separate from read pool).
    write_conn: Mutex<Connection>,
    /// Persistent read-only connection pool for zero-lock concurrent reads under WAL.
    read_pool: Vec<Mutex<Connection>>,
    read_rr: std::sync::atomic::AtomicUsize,
}

impl RepoIndexer {
    pub fn new(kb_key: String, db_path: PathBuf) -> rusqlite::Result<Self> {
        if let Some(parent) = db_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let write_conn = Self::open_rw(&db_path)?;
        Self::init_schema(&write_conn)?;

        let mut read_pool = Vec::with_capacity(4);
        for _ in 0..4 {
            read_pool.push(Mutex::new(Self::open_ro(&db_path)?));
        }

        Ok(Self {
            kb_key,
            db_path,
            write_conn: Mutex::new(write_conn),
            read_pool,
            read_rr: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn open_rw(db_path: &Path) -> rusqlite::Result<Connection> {
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA temp_store = MEMORY;
            PRAGMA mmap_size = 268435456;
            PRAGMA busy_timeout = 10000;
            ",
        )?;
        Ok(conn)
    }

    fn open_ro(db_path: &Path) -> rusqlite::Result<Connection> {
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch(
            "
            PRAGMA query_only = ON;
            PRAGMA temp_store = MEMORY;
            PRAGMA mmap_size = 268435456;
            PRAGMA busy_timeout = 5000;
            ",
        )?;
        Ok(conn)
    }

    fn get_ro_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        let idx = self
            .read_rr
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            % self.read_pool.len();
        self.read_pool[idx].lock().unwrap()
    }

    fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            ",
        )?;

        let schema_ver: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap_or_default();

        if schema_ver != "v2_sections" {
            conn.execute_batch(
                "
                DROP TABLE IF EXISTS docs;
                DROP TABLE IF EXISTS docs_fts;
                DROP TABLE IF EXISTS sections;
                DROP TABLE IF EXISTS sections_fts;
                DELETE FROM meta WHERE key = 'head_sha';
                ",
            )?;
        }

        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS docs (
                path TEXT PRIMARY KEY,
                doc_id TEXT NOT NULL,
                doc_type TEXT NOT NULL,
                title TEXT NOT NULL,
                summary TEXT NOT NULL,
                status TEXT NOT NULL,
                indexes TEXT NOT NULL,
                workspaces TEXT NOT NULL,
                contributors TEXT NOT NULL,
                updated_by TEXT NOT NULL,
                tags TEXT NOT NULL,
                updated TEXT NOT NULL,
                char_count INTEGER NOT NULL,
                body TEXT NOT NULL
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS docs_fts USING fts5(
                path UNINDEXED,
                title,
                summary,
                tags,
                indexes,
                workspaces,
                body,
                tokenize = 'trigram'
            );

            CREATE TABLE IF NOT EXISTS sections (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL,
                section_idx INTEGER NOT NULL,
                heading TEXT NOT NULL,
                start_line INTEGER NOT NULL,
                end_line INTEGER NOT NULL,
                agent TEXT NOT NULL,
                workspace TEXT NOT NULL,
                body TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_sections_path ON sections(path);
            CREATE INDEX IF NOT EXISTS idx_sections_ws ON sections(workspace);

            CREATE VIRTUAL TABLE IF NOT EXISTS sections_fts USING fts5(
                path UNINDEXED,
                section_idx UNINDEXED,
                heading,
                body,
                tokenize = 'trigram'
            );

            INSERT OR REPLACE INTO meta(key, value) VALUES ('schema_version', 'v2_sections');
            ",
        )?;
        Ok(())
    }

    pub fn get_indexed_head(&self) -> String {
        let conn = self.get_ro_conn();
        conn.query_row("SELECT value FROM meta WHERE key = 'head_sha'", [], |r| {
            r.get(0)
        })
        .unwrap_or_default()
    }

    pub fn rebuild_all(&self, repo_dir: &Path, head_sha: &str) -> rusqlite::Result<usize> {
        let mut entries = Vec::new();
        for folder in ["events", "indexes", "journal", "documents"] {
            let base = repo_dir.join(folder);
            if !base.is_dir() {
                continue;
            }
            let mut files: Vec<PathBuf> = WalkDir::new(&base)
                .min_depth(1)
                .into_iter()
                .filter_map(|e| e.ok())
                .map(|e| e.into_path())
                .filter(|p| {
                    p.is_file()
                        && p.extension().and_then(|s| s.to_str()) == Some("md")
                        && !fs::symlink_metadata(p)
                            .map(|m| m.file_type().is_symlink())
                            .unwrap_or(false)
                })
                .collect();
            files.sort();
            for file in files {
                let Ok(rel) = file.strip_prefix(repo_dir) else {
                    continue;
                };
                let rel_posix = rel.to_string_lossy().replace('\\', "/");
                let Ok(text) = fs::read_to_string(&file) else {
                    continue;
                };
                entries.push(parse_doc(&rel_posix, &text));
            }
        }

        let mut conn = self.write_conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute_batch(
            "DELETE FROM docs; DELETE FROM docs_fts; DELETE FROM sections; DELETE FROM sections_fts;",
        )?;
        for doc in &entries {
            Self::upsert_doc_in_tx(&tx, doc)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('head_sha', ?1)",
            [head_sha],
        )?;
        tx.commit()?;
        Ok(entries.len())
    }

    pub fn update_paths(
        &self,
        repo_dir: &Path,
        rel_paths: &[String],
        head_sha: &str,
    ) -> rusqlite::Result<()> {
        let mut conn = self.write_conn.lock().unwrap();
        let tx = conn.transaction()?;
        for rel in rel_paths {
            if !rel.ends_with(".md") {
                continue;
            }
            if !(rel.starts_with("events/")
                || rel.starts_with("indexes/")
                || rel.starts_with("journal/")
                || rel.starts_with("documents/"))
            {
                continue;
            }
            tx.execute("DELETE FROM docs WHERE path = ?1", [rel])?;
            tx.execute("DELETE FROM docs_fts WHERE path = ?1", [rel])?;
            tx.execute("DELETE FROM sections WHERE path = ?1", [rel])?;
            tx.execute("DELETE FROM sections_fts WHERE path = ?1", [rel])?;

            let f = repo_dir.join(rel);
            let is_link = fs::symlink_metadata(&f)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if f.is_file() && !is_link {
                if let Ok(text) = fs::read_to_string(&f) {
                    let parsed = parse_doc(rel, &text);
                    Self::upsert_doc_in_tx(&tx, &parsed)?;
                }
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('head_sha', ?1)",
            [head_sha],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn upsert_doc_in_tx(tx: &rusqlite::Transaction<'_>, doc: &ParsedDoc) -> rusqlite::Result<()> {
        tx.execute(
            "INSERT OR REPLACE INTO docs(
                path, doc_id, doc_type, title, summary, status, indexes, workspaces,
                contributors, updated_by, tags, updated, char_count, body
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            rusqlite::params![
                doc.path,
                doc.doc_id,
                doc.doc_type,
                doc.title,
                doc.summary,
                doc.status,
                doc.indexes,
                doc.workspaces,
                doc.contributors,
                doc.updated_by,
                doc.tags,
                doc.updated,
                doc.char_count as i64,
                doc.body
            ],
        )?;
        tx.execute(
            "INSERT INTO docs_fts(path, title, summary, tags, indexes, workspaces, body)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                doc.path,
                doc.title,
                doc.summary,
                doc.tags,
                doc.indexes,
                doc.workspaces,
                doc.body
            ],
        )?;
        for sec in &doc.sections {
            tx.execute(
                "INSERT INTO sections(path, section_idx, heading, start_line, end_line, agent, workspace, body)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                rusqlite::params![
                    doc.path,
                    sec.section_idx as i64,
                    sec.heading,
                    sec.start_line as i64,
                    sec.end_line as i64,
                    sec.agent,
                    sec.workspace,
                    sec.body
                ],
            )?;
            tx.execute(
                "INSERT INTO sections_fts(path, section_idx, heading, body)
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![doc.path, sec.section_idx as i64, sec.heading, sec.body],
            )?;
        }
        Ok(())
    }

    fn split_terms(query: &str) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for part in term_split_re().split(query.trim()) {
            let p = part.trim();
            if p.is_empty() {
                continue;
            }
            let lower = p.to_ascii_lowercase();
            if seen.insert(lower) {
                out.push(p.to_string());
            }
        }
        out
    }

    fn recency_bonus(updated: &str) -> f64 {
        let Ok(d) = NaiveDate::parse_from_str(updated, "%Y-%m-%d") else {
            return 0.0;
        };
        let today = chrono::Local::now().date_naive();
        let days = (today - d).num_days().max(0) as f64;
        // Gentle bonus: up to +0.35 for brand new docs, decaying smoothly over 60 days.
        0.35 / (1.0 + days / 30.0)
    }

    fn best_section_for_doc(
        conn: &Connection,
        path: &str,
        terms: &[String],
    ) -> Option<(String, (usize, usize), String)> {
        if terms.is_empty() {
            return None;
        }
        let long_terms: Vec<String> = terms
            .iter()
            .filter(|t| t.chars().count() >= 3)
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect();

        if !long_terms.is_empty() {
            let match_expr = long_terms.join(" OR ");
            let sql = "
                SELECT s.heading, s.start_line, s.end_line,
                       snippet(sections_fts, 3, '[', ']', '...', 16) AS snip
                FROM sections_fts
                JOIN sections s ON s.path = sections_fts.path AND s.section_idx = sections_fts.section_idx
                WHERE sections_fts.path = ?1 AND sections_fts MATCH ?2
                ORDER BY bm25(sections_fts)
                LIMIT 1
            ";
            if let Ok(row) = conn.query_row(sql, rusqlite::params![path, match_expr], |r| {
                let heading: String = r.get(0)?;
                let start: i64 = r.get(1)?;
                let end: i64 = r.get(2)?;
                let snip: String = r.get(3)?;
                Ok((heading, (start as usize, end as usize), snip))
            }) {
                return Some(row);
            }
        }

        // Fallback LIKE scan on sections of this doc (very fast, indexed by path)
        let mut stmt = conn
            .prepare("SELECT heading, start_line, end_line, body FROM sections WHERE path = ?1 ORDER BY section_idx DESC")
            .ok()?;
        let rows = stmt
            .query_map([path], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? as usize,
                    r.get::<_, i64>(2)? as usize,
                    r.get::<_, String>(3)?,
                ))
            })
            .ok()?;

        let lower_terms: Vec<String> = terms.iter().map(|t| t.to_lowercase()).collect();
        let mut best: Option<(usize, String, (usize, usize), String)> = None;
        for row in rows.flatten() {
            let hay = format!("{}\n{}", row.0, row.3).to_lowercase();
            let hits = lower_terms.iter().filter(|t| hay.contains(t.as_str())).count();
            if hits > 0 {
                if best.as_ref().map(|b| hits > b.0).unwrap_or(true) {
                    let excerpt = truncate_chars(&row.3.replace('\n', " "), 140);
                    best = Some((hits, row.0, (row.1, row.2), excerpt));
                }
            }
        }
        best.map(|(_, h, lines, snip)| (h, lines, snip))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search(
        &self,
        query: &str,
        doc_type: Option<&str>,
        topic: Option<&str>,
        status: Option<&str>,
        workspace: Option<&str>,
        agent: Option<&str>,
        limit: usize,
    ) -> rusqlite::Result<Vec<SearchHit>> {
        let limit = limit.clamp(1, 50);
        let terms = Self::split_terms(query);

        let mut base_clauses: Vec<String> = Vec::new();
        let mut base_params: Vec<SqlValue> = Vec::new();

        if let Some(dt) = doc_type.map(str::trim).filter(|s| !s.is_empty()) {
            base_clauses.push("d.doc_type = ?".to_string());
            base_params.push(SqlValue::Text(dt.to_string()));
        }
        if let Some(st) = status.map(str::trim).filter(|s| !s.is_empty()) {
            base_clauses.push("d.status = ?".to_string());
            base_params.push(SqlValue::Text(st.to_string()));
        }
        if let Some(tp) = topic.map(str::trim).filter(|s| !s.is_empty()) {
            base_clauses.push("(',' || d.indexes || ',') LIKE ?".to_string());
            base_params.push(SqlValue::Text(format!("%,{tp},%")));
        }
        if let Some(ws) = workspace.map(str::trim).filter(|s| !s.is_empty()) {
            base_clauses.push("(',' || lower(d.workspaces) || ',') LIKE ?".to_string());
            base_params.push(SqlValue::Text(format!("%,{},%", ws.to_lowercase())));
        }
        if let Some(ag) = agent.map(str::trim).filter(|s| !s.is_empty()) {
            base_clauses.push("(',' || lower(d.contributors) || ',') LIKE ?".to_string());
            base_params.push(SqlValue::Text(format!("%,{},%", ag.to_lowercase())));
        }

        let conn = self.get_ro_conn();

        // Try strict AND match first; if multi-term AND yields 0 rows, gracefully fallback to OR match.
        let mut hits = self.run_search_pass(&conn, &terms, &base_clauses, &base_params, limit, false)?;
        if hits.is_empty() && terms.len() > 1 {
            hits = self.run_search_pass(&conn, &terms, &base_clauses, &base_params, limit, true)?;
        }

        // Enrich hits with matched section heading & line range
        if !terms.is_empty() {
            for hit in &mut hits {
                if let Some((heading, lines, sec_snip)) =
                    Self::best_section_for_doc(&conn, &hit.path, &terms)
                {
                    hit.matched_section = heading;
                    hit.section_lines = Some(lines);
                    if !sec_snip.is_empty() {
                        hit.snippet = sec_snip.replace('\n', " ").trim().to_string();
                    }
                }
            }
        }

        Ok(hits)
    }

    fn run_search_pass(
        &self,
        conn: &Connection,
        terms: &[String],
        base_clauses: &[String],
        base_params: &[SqlValue],
        limit: usize,
        or_fallback: bool,
    ) -> rusqlite::Result<Vec<SearchHit>> {
        let long_terms: Vec<&String> = terms.iter().filter(|t| t.chars().count() >= 3).collect();
        let short_terms: Vec<&String> = terms.iter().filter(|t| t.chars().count() < 3).collect();

        let mut clauses = base_clauses.to_vec();
        let mut params = base_params.to_vec();

        let rows: Vec<SearchHit> = if !long_terms.is_empty() && !or_fallback {
            let fts_expr = long_terms
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" AND ");

            let mut all_params = vec![SqlValue::Text(fts_expr)];
            for st in &short_terms {
                let pat = format!("%{}%", st.to_lowercase());
                clauses.push(
                    "(lower(d.title) LIKE ? OR lower(d.summary) LIKE ? OR lower(d.tags) LIKE ? OR lower(d.workspaces) LIKE ? OR lower(d.body) LIKE ?)".to_string()
                );
                for _ in 0..5 {
                    params.push(SqlValue::Text(pat.clone()));
                }
            }
            let where_extra = if clauses.is_empty() {
                String::new()
            } else {
                format!(" AND {}", clauses.join(" AND "))
            };
            all_params.extend(params);
            all_params.push(SqlValue::Integer((limit * 2) as i64));

            let sql = format!(
                "SELECT d.path, d.doc_id, d.doc_type, d.title, d.summary, d.status, d.indexes,
                        d.workspaces, d.contributors, d.tags, d.updated,
                        snippet(docs_fts, 6, '[', ']', '...', 18) AS snip,
                        bm25(docs_fts, 0.0, 5.0, 3.0, 3.0, 2.0, 2.0, 1.0) AS rank_score
                 FROM docs_fts
                 JOIN docs d ON d.path = docs_fts.path
                 WHERE docs_fts MATCH ? {where_extra}
                 ORDER BY rank_score ASC, d.updated DESC
                 LIMIT ?"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mapped = stmt.query_map(params_from_iter(all_params), |r| {
                let bm25_raw: f64 = r.get(12)?;
                let updated: String = r.get(10)?;
                // SQLite bm25 is negative (more negative = better match)
                let relevance = (-bm25_raw).max(0.01) + Self::recency_bonus(&updated);
                Ok(Self::row_to_hit(&self.kb_key, r, relevance))
            })?;
            mapped.filter_map(|r| r.ok()).collect()
        } else if !terms.is_empty() {
            // Short-term query or multi-term OR fallback
            let mut term_exprs = Vec::new();
            let mut term_params = Vec::new();
            for t in terms {
                let pat = format!("%{}%", t.to_lowercase());
                term_exprs.push(
                    "(lower(d.title) LIKE ? OR lower(d.summary) LIKE ? OR lower(d.tags) LIKE ? OR lower(d.workspaces) LIKE ? OR lower(d.body) LIKE ?)".to_string(),
                );
                for _ in 0..5 {
                    term_params.push(SqlValue::Text(pat.clone()));
                }
            }
            let joiner = if or_fallback { " OR " } else { " AND " };
            clauses.push(format!("({})", term_exprs.join(joiner)));
            params.extend(term_params);

            let where_sql = format!("WHERE {}", clauses.join(" AND "));
            params.push(SqlValue::Integer((limit * 3) as i64));

            let sql = format!(
                "SELECT d.path, d.doc_id, d.doc_type, d.title, d.summary, d.status, d.indexes,
                        d.workspaces, d.contributors, d.tags, d.updated,
                        substr(d.body, 1, 180) AS snip,
                        d.body
                 FROM docs d
                 {where_sql}
                 ORDER BY d.updated DESC, d.path ASC
                 LIMIT ?"
            );
            let lower_terms: Vec<String> = terms.iter().map(|t| t.to_lowercase()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let mapped = stmt.query_map(params_from_iter(params), |r| {
                let title: String = r.get(3)?;
                let body: String = r.get(12)?;
                let updated: String = r.get(10)?;
                let title_l = title.to_lowercase();
                let body_l = body.to_lowercase();
                let mut score = Self::recency_bonus(&updated);
                for lt in &lower_terms {
                    if title_l.contains(lt) {
                        score += 3.0;
                    }
                    if body_l.contains(lt) {
                        score += 1.0;
                    }
                }
                Ok(Self::row_to_hit(&self.kb_key, r, score))
            })?;
            mapped.filter_map(|r| r.ok()).collect()
        } else {
            // Pure metadata listing (no text query)
            let where_sql = if clauses.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", clauses.join(" AND "))
            };
            params.push(SqlValue::Integer(limit as i64));
            let sql = format!(
                "SELECT d.path, d.doc_id, d.doc_type, d.title, d.summary, d.status, d.indexes,
                        d.workspaces, d.contributors, d.tags, d.updated,
                        CASE WHEN length(d.summary) > 0 THEN d.summary ELSE substr(d.body, 1, 140) END AS snip
                 FROM docs d
                 {where_sql}
                 ORDER BY d.updated DESC, d.path ASC
                 LIMIT ?"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mapped = stmt.query_map(params_from_iter(params), |r| {
                let updated: String = r.get(10)?;
                let score = 1.0 + Self::recency_bonus(&updated);
                Ok(Self::row_to_hit(&self.kb_key, r, score))
            })?;
            mapped.filter_map(|r| r.ok()).collect()
        };

        let mut sorted = rows;
        sorted.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.updated.cmp(&a.updated))
        });
        sorted.truncate(limit);
        Ok(sorted)
    }

    fn row_to_hit(kb_key: &str, r: &rusqlite::Row<'_>, score: f64) -> SearchHit {
        let split_csv = |s: String| -> Vec<String> {
            s.split(',')
                .map(|x| x.trim())
                .filter(|x| !x.is_empty())
                .map(ToString::to_string)
                .collect()
        };
        let snippet_raw: String = r.get(11).unwrap_or_default();
        SearchHit {
            kb: kb_key.to_string(),
            path: r.get(0).unwrap_or_default(),
            id: r.get(1).unwrap_or_default(),
            doc_type: r.get(2).unwrap_or_default(),
            title: r.get(3).unwrap_or_default(),
            summary: r.get(4).unwrap_or_default(),
            status: r.get(5).unwrap_or_default(),
            indexes: split_csv(r.get(6).unwrap_or_default()),
            workspaces: split_csv(r.get(7).unwrap_or_default()),
            contributors: split_csv(r.get(8).unwrap_or_default()),
            tags: split_csv(r.get(9).unwrap_or_default()),
            updated: r.get(10).unwrap_or_default(),
            matched_section: String::new(),
            section_lines: None,
            snippet: snippet_raw.replace('\n', " ").trim().to_string(),
            score: (score * 1000.0).round() / 1000.0,
        }
    }

    /// Build a compact, token-efficient Workspace Brief for cross-agent startup / handoff.
    pub fn workspace_brief(
        &self,
        workspace: &str,
        since: Option<&str>,
        activity_limit: usize,
    ) -> rusqlite::Result<WorkspaceBrief> {
        let ws_lower = workspace.trim().to_lowercase();
        let ws_like = format!("%,{ws_lower},%");
        let conn = self.get_ro_conn();

        // 1. All events under this workspace (with L0 summary & latest section heading)
        let mut latest_headings: HashMap<String, String> = HashMap::new();
        {
            let mut stmt = conn.prepare(
                "SELECT s.path, s.heading
                 FROM sections s
                 INNER JOIN (
                     SELECT path, MAX(section_idx) AS max_idx FROM sections GROUP BY path
                 ) m ON s.path = m.path AND s.section_idx = m.max_idx
                 WHERE s.path LIKE 'events/%'",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for (p, h) in rows.flatten() {
                if h != "(intro)" {
                    latest_headings.insert(p, h);
                }
            }
        }

        let mut events = Vec::new();
        let mut active_todos = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT path, doc_id, doc_type, title, summary, status, updated, updated_by, contributors, char_count
                 FROM docs
                 WHERE path LIKE 'events/%' AND (',' || lower(workspaces) || ',') LIKE ?1
                 ORDER BY updated DESC, path ASC",
            )?;
            let rows = stmt.query_map([&ws_like], |r| {
                let path: String = r.get(0)?;
                let contrib_raw: String = r.get(8)?;
                let contributors = contrib_raw
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect();
                let item = BriefEventItem {
                    id: r.get(1)?,
                    latest_heading: latest_headings.get(&path).cloned().unwrap_or_default(),
                    path,
                    doc_type: r.get(2)?,
                    title: r.get(3)?,
                    summary: r.get(4)?,
                    status: r.get(5)?,
                    updated: r.get(6)?,
                    updated_by: r.get(7)?,
                    contributors,
                    char_count: r.get::<_, i64>(9)? as usize,
                };
                Ok(item)
            })?;
            for item in rows.flatten() {
                if is_active_status(&item.status) {
                    active_todos.push(item.clone());
                }
                events.push(item);
            }
        }

        // 2. Recent cross-agent section activity (journal & appended event updates)
        let since_str = since.map(str::trim).unwrap_or("");
        let mut recent_activity = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT s.path, d.title, s.heading, s.agent, s.workspace, d.updated, s.start_line, s.end_line, s.body
                 FROM sections s
                 JOIN docs d ON d.path = s.path
                 WHERE (
                     lower(s.workspace) = ?1
                     OR ((',' || lower(d.workspaces) || ',') LIKE ?2 AND s.agent != '')
                 )
                 AND (?3 = '' OR d.updated >= ?3)
                 ORDER BY d.updated DESC, s.section_idx DESC
                 LIMIT ?4",
            )?;
            let rows = stmt.query_map(
                rusqlite::params![ws_lower, ws_like, since_str, activity_limit as i64],
                |r| {
                    let body: String = r.get(8)?;
                    Ok(BriefActivityItem {
                        path: r.get(0)?,
                        doc_title: r.get(1)?,
                        heading: r.get(2)?,
                        agent: r.get(3)?,
                        workspace: r.get(4)?,
                        updated: r.get(5)?,
                        start_line: r.get::<_, i64>(6)? as usize,
                        end_line: r.get::<_, i64>(7)? as usize,
                        excerpt: truncate_chars(&body.replace('\n', " "), 120),
                    })
                },
            )?;
            for item in rows.flatten() {
                recent_activity.push(item);
            }
        }

        Ok(WorkspaceBrief {
            kb: self.kb_key.clone(),
            workspace: workspace.to_string(),
            events,
            active_todos,
            recent_activity,
        })
    }
}
