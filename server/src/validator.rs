//! Native Rust structural validator matching kb_mcp/validator.py 1:1.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use percent_encoding::percent_decode_str;
use regex::Regex;
use walkdir::WalkDir;

pub const ACTIVE_STATUSES: &[&str] = &["pending", "in_progress", "scheduled", "waiting", "recurring"];
pub const CLOSED_STATUSES: &[&str] = &["completed", "terminated", "cancelled"];
pub const FIXED_EVENTS: &[&str] = &["events/profile.md"];

pub fn is_active_status(s: &str) -> bool {
    ACTIVE_STATUSES.contains(&s)
}

pub fn is_closed_status(s: &str) -> bool {
    CLOSED_STATUSES.contains(&s)
}

pub fn topic_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9_-]*$").unwrap())
}

pub fn front_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?ms)\A\u{feff}?---[ \t]*\n(.*?)^---[ \t]*(?:\n|\z)").unwrap())
}

fn done_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^indexes/done/(?:[0-9]{4}|undated)\.md$").unwrap())
}

fn scope_heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?mi)^## +(?:收录范围|Scope)[ \t]*\n[^#\s]").unwrap())
}

fn html_comment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<!--.*?-->").unwrap())
}

fn inline_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`+[^`]*`+").unwrap())
}

fn fence_start_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ {0,3}(`{3,}|~{3,})").unwrap())
}

fn link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[[^\]\n]*\]\((<[^>\n]+>|(?:[^()\n]|\([^()\n]*\))+)\)").unwrap())
}

fn scheme_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:[a-zA-Z][\w+.-]*:|#|//)").unwrap())
}

fn trailing_comment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+#.*$").unwrap())
}

fn link_title_split_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"\s+["']"#).unwrap())
}

fn clean_scalar(value: &str) -> String {
    let no_comment = trailing_comment_re().replace(value, "");
    no_comment
        .trim()
        .trim_matches(|c| c == '\'' || c == '"')
        .to_string()
}

#[derive(Debug, Default)]
struct FrontSummary {
    id: String,
    doc_type: String,
    title: String,
    scope: String,
    status: String,
    merged_into: String,
    indexes: Option<BTreeSet<String>>,
    workspaces: Option<BTreeSet<String>>,
    seen_keys: BTreeSet<String>,
}

fn parse_frontmatter_summary<F>(text: &str, mut warn: F) -> FrontSummary
where
    F: FnMut(&str),
{
    let mut data = FrontSummary::default();
    let Some(caps) = front_re().captures(text) else {
        warn("missing-header");
        return data;
    };
    let block = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let lines: Vec<&str> = block.lines().collect();

    for (i, line) in lines.iter().enumerate() {
        let Some((key, raw)) = line.split_once(':') else {
            continue;
        };
        if !matches!(
            key,
            "id" | "type"
                | "title"
                | "scope"
                | "indexes"
                | "workspaces"
                | "status"
                | "schedule"
                | "merged_into"
        ) {
            continue;
        }
        if !data.seen_keys.insert(key.to_string()) {
            warn(&format!("duplicate-field:{key}"));
        }
        let value = clean_scalar(raw);
        if key == "indexes" || key == "workspaces" {
            let mut values: Vec<String> = Vec::new();
            if value.starts_with('[') && value.ends_with(']') {
                let inner = value[1..value.len() - 1].trim();
                if !inner.is_empty() {
                    for part in inner.split(',') {
                        let cleaned = clean_scalar(part);
                        if !cleaned.is_empty() {
                            values.push(cleaned);
                        }
                    }
                }
            } else if value.is_empty() {
                for item in &lines[i + 1..] {
                    let stripped = item.trim();
                    if stripped.is_empty() || stripped.starts_with('#') {
                        continue;
                    }
                    if let Some(rest) = stripped.strip_prefix("- ") {
                        values.push(clean_scalar(rest));
                    } else {
                        break;
                    }
                }
                if values.is_empty() {
                    warn(&format!("empty-{key}-use-[]"));
                }
            } else {
                warn(&format!("unsupported-{key}"));
            }

            if key == "indexes" {
                if values
                    .iter()
                    .any(|v| !topic_re().is_match(v) || v == "todo" || v == "done")
                {
                    warn("invalid-topic-id");
                }
            }
            let set: BTreeSet<String> = values.iter().cloned().collect();
            if set.len() != values.len() {
                warn(&format!("duplicate-{key}-id"));
            }
            if key == "indexes" {
                data.indexes = Some(set);
            } else {
                data.workspaces = Some(set);
            }
        } else {
            match key {
                "id" => data.id = value,
                "type" => data.doc_type = value,
                "title" => data.title = value,
                "scope" => data.scope = value,
                "status" => data.status = value,
                "merged_into" => data.merged_into = value,
                _ => {}
            }
        }
    }

    if data.id.is_empty() {
        warn("missing-id");
    }
    data
}

fn markdown_lines(text: &str) -> Vec<String> {
    let body = match front_re().find(text) {
        Some(m) => &text[m.end()..],
        None => text,
    };
    let stripped = html_comment_re().replace_all(body, "");
    let mut out = Vec::new();
    let mut fence: Option<String> = None;

    for line in stripped.lines() {
        if let Some(ref f) = fence {
            if line.trim().starts_with(f.as_str()) {
                fence = None;
            }
            continue;
        }
        if let Some(caps) = fence_start_re().captures(line) {
            fence = Some(caps[1].to_string());
            continue;
        }
        out.push(inline_code_re().replace_all(line, "").into_owned());
    }
    out
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn to_posix(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn is_symlink(p: &Path) -> bool {
    fs::symlink_metadata(p)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

pub fn check_repo(root: &Path) -> Vec<String> {
    let root = match fs::canonicalize(root) {
        Ok(p) => p,
        Err(_) => return vec![format!("missing-root  {}", root.display())],
    };

    let mut errors: Vec<String> = Vec::new();
    let mut texts: BTreeMap<String, String> = BTreeMap::new();

    let load = |rel: &str, errors: &mut Vec<String>, texts: &mut BTreeMap<String, String>| {
        let f = root.join(rel);
        if is_symlink(&f) {
            errors.push(format!("unsafe-path  {rel}"));
            return;
        }
        if !f.is_file() {
            errors.push(format!("missing-file  {rel}"));
            return;
        }
        let resolved = match fs::canonicalize(&f) {
            Ok(p) if p.starts_with(&root) => p,
            _ => {
                errors.push(format!("unsafe-path  {rel}"));
                return;
            }
        };
        match fs::read_to_string(&resolved) {
            Ok(s) => {
                texts.insert(rel.to_string(), s);
            }
            Err(_) => {
                errors.push(format!("unreadable  {rel}"));
            }
        }
    };

    load("INDEX.md", &mut errors, &mut texts);

    for folder in ["events", "indexes", "journal"] {
        let base = root.join(folder);
        if is_symlink(&base) || !base.is_dir() {
            errors.push(format!("unsafe-or-missing-folder  {folder}"));
            continue;
        }
        let mut entries: Vec<PathBuf> = WalkDir::new(&base)
            .min_depth(1)
            .into_iter()
            .filter_map(|e| e.ok())
            .map(|e| e.into_path())
            .collect();
        entries.sort();
        for f in entries {
            let rel = match f.strip_prefix(&root) {
                Ok(r) => to_posix(r),
                Err(_) => continue,
            };
            if is_symlink(&f) {
                errors.push(format!("unsafe-path  {rel}"));
            } else if f.extension().and_then(|s| s.to_str()) == Some("md") && f.is_file() {
                load(&rel, &mut errors, &mut texts);
            }
        }
    }

    let todo = "indexes/todo.md";
    let done = "indexes/done.md";
    for req in [todo, done] {
        if !texts.contains_key(req) {
            errors.push(format!("missing-list  {req}"));
        }
    }

    let mut events: BTreeMap<String, FrontSummary> = BTreeMap::new();
    let mut topics: BTreeMap<String, String> = BTreeMap::new();
    let mut workspaces: BTreeMap<String, String> = BTreeMap::new();
    let mut annual: BTreeSet<String> = BTreeSet::new();
    let mut event_ids: HashMap<String, String> = HashMap::new();
    let mut topic_ids: HashMap<String, String> = HashMap::new();
    let mut workspace_ids: HashMap<String, String> = HashMap::new();

    for (path, text) in &texts {
        if path.starts_with("events/") {
            let record = parse_frontmatter_summary(text, |code| {
                errors.push(format!("{code}  {path}"));
            });
            if record.doc_type.is_empty() {
                errors.push(format!("missing-type  {path}"));
            }
            if !record.id.is_empty() {
                if event_ids.contains_key(&record.id) {
                    errors.push(format!("duplicate-event-id  {path}"));
                }
                event_ids.insert(record.id.clone(), path.clone());
            }
            events.insert(path.clone(), record);
        } else if path.starts_with("indexes/done/") {
            if !done_path_re().is_match(path) {
                errors.push(format!("invalid-done-path  {path}"));
            }
            annual.insert(path.clone());
        } else if path.starts_with("indexes/workspaces/") {
            let info = parse_frontmatter_summary(text, |code| {
                errors.push(format!("{code}  {path}"));
            });
            if info.id.is_empty() {
                errors.push(format!("invalid-workspace-id  {path}"));
            }
            if workspace_ids.contains_key(&info.id) {
                errors.push(format!("duplicate-workspace-id  {path}"));
            }
            workspace_ids.insert(info.id.clone(), path.clone());
            workspaces.insert(path.clone(), info.id);
        } else if path.starts_with("indexes/") && path != todo && path != done {
            let info = parse_frontmatter_summary(text, |code| {
                errors.push(format!("{code}  {path}"));
            });
            let has_scope = !info.scope.is_empty() || scope_heading_re().is_match(text);
            if info.title.is_empty() || !has_scope {
                errors.push(format!("missing-topic-description  {path}"));
            }
            if !topic_re().is_match(&info.id) || info.id == "todo" || info.id == "done" {
                errors.push(format!("invalid-topic-id  {path}"));
            }
            if topic_ids.contains_key(&info.id) {
                errors.push(format!("duplicate-topic-id  {path}"));
            }
            topic_ids.insert(info.id.clone(), path.clone());
            topics.insert(path.clone(), info.id);
        }
    }

    let mut links: HashMap<String, Vec<String>> = HashMap::new();
    let mut tree: HashMap<String, Vec<String>> = HashMap::new();
    let mut registrations: HashMap<String, usize> = HashMap::new();

    for (path, text) in &texts {
        let mut cache: HashMap<String, String> = HashMap::new();
        let bytes_parent = root.join(path).parent().unwrap_or(&root).to_path_buf();

        for line in markdown_lines(text) {
            for caps in link_re().captures_iter(&line) {
                let full_match = caps.get(0).unwrap();
                // Skip image syntax ![alt](...)
                if full_match.start() > 0 && line.as_bytes()[full_match.start() - 1] == b'!' {
                    continue;
                }
                let mut raw = caps[1].trim().to_string();
                if scheme_re().is_match(&raw) {
                    continue;
                }
                if raw.starts_with('<') && raw.ends_with('>') && raw.len() >= 2 {
                    raw = raw[1..raw.len() - 1].to_string();
                } else {
                    raw = link_title_split_re()
                        .split(&raw)
                        .next()
                        .unwrap_or("")
                        .to_string();
                }
                let base_part = raw.split(['?', '#']).next().unwrap_or("");
                let decoded = percent_decode_str(base_part)
                    .decode_utf8_lossy()
                    .into_owned();
                if decoded.is_empty() || (!decoded.ends_with(".md") && !decoded.ends_with('/')) {
                    continue;
                }

                let dest = if let Some(cached) = cache.get(&decoded) {
                    cached.clone()
                } else {
                    let candidate = normalize_path(&bytes_parent.join(&decoded));
                    if !candidate.starts_with(&root) {
                        errors.push(format!("unsafe-link  {path}"));
                        continue;
                    }
                    let rel_dest = match candidate.strip_prefix(&root) {
                        Ok(r) => to_posix(r),
                        Err(_) => {
                            errors.push(format!("unsafe-link  {path}"));
                            continue;
                        }
                    };
                    cache.insert(decoded.clone(), rel_dest.clone());
                    rel_dest
                };

                let dest_abs = root.join(&dest);
                if !dest_abs.exists() {
                    errors.push(format!("broken-link  {path}"));
                    continue;
                }
                if is_symlink(&dest_abs) {
                    errors.push(format!("unsafe-link  {path}"));
                    continue;
                }
                links.entry(path.clone()).or_default().push(dest.clone());

                if path != "INDEX.md" && !topics.contains_key(path) {
                    continue;
                }
                let cells: Vec<&str> = line
                    .trim()
                    .trim_matches('|')
                    .split('|')
                    .map(|c| c.trim())
                    .collect();
                if cells.len() != 4 || !cells[3].contains(full_match.as_str()) {
                    continue;
                }
                if workspaces.contains_key(&dest) {
                    continue;
                }
                let valid_reg = topics
                    .get(&dest)
                    .map(|tid| cells[0] == tid && cells.iter().all(|c| !c.is_empty()))
                    .unwrap_or(false);
                if !valid_reg {
                    errors.push(format!("bad-registration  {path}"));
                    continue;
                }
                tree.entry(path.clone()).or_default().push(dest.clone());
                *registrations.entry(dest).or_insert(0) += 1;
            }
        }
    }

    if texts.contains_key("INDEX.md") {
        let idx_links = links.get("INDEX.md").cloned().unwrap_or_default();
        for req in [todo, done] {
            if !idx_links.iter().any(|l| l == req) {
                errors.push(format!("missing-fixed-link  {req}"));
            }
        }
        for wpath in workspaces.keys() {
            if !idx_links.iter().any(|l| l == wpath) {
                errors.push(format!("unregistered-workspace  {wpath}"));
            }
        }
    }

    for tpath in topics.keys() {
        if registrations.get(tpath).copied().unwrap_or(0) != 1 {
            errors.push(format!("missing-or-duplicate-parent  {tpath}"));
        }
    }

    let mut reachable: BTreeSet<String> = BTreeSet::new();
    let mut q = VecDeque::new();
    q.push_back("INDEX.md".to_string());
    while let Some(node) = q.pop_front() {
        if reachable.insert(node.clone()) {
            if let Some(children) = tree.get(&node) {
                for c in children {
                    q.push_back(c.clone());
                }
            }
        }
    }
    for tpath in topics.keys() {
        if !reachable.contains(tpath) {
            errors.push(format!("unreachable-topic  {tpath}"));
        }
    }

    let mut in_deg: HashMap<String, usize> = topics
        .keys()
        .map(|node| (node.clone(), registrations.get(node).copied().unwrap_or(0)))
        .collect();
    let mut tq = VecDeque::new();
    tq.push_back("INDEX.md".to_string());
    for (node, deg) in &in_deg {
        if *deg == 0 {
            tq.push_back(node.clone());
        }
    }
    while let Some(node) = tq.pop_front() {
        if let Some(children) = tree.get(&node) {
            for child in children {
                if let Some(d) = in_deg.get_mut(child) {
                    if *d > 0 {
                        *d -= 1;
                        if *d == 0 {
                            tq.push_back(child.clone());
                        }
                    }
                }
            }
        }
    }
    if in_deg.values().any(|&v| v > 0) {
        errors.push("topic-cycle  INDEX.md".to_string());
    }

    let mut reverse: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut reverse_ws: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut tasks: HashMap<String, Vec<String>> = HashMap::new();

    let mut check_sources: BTreeSet<String> = BTreeSet::new();
    check_sources.extend(topics.keys().cloned());
    check_sources.extend(workspaces.keys().cloned());
    check_sources.insert(todo.to_string());
    check_sources.insert(done.to_string());
    check_sources.extend(annual.iter().cloned());

    let done_links = links.get(done).cloned().unwrap_or_default();
    for path in check_sources {
        if annual.contains(&path) {
            let cnt = done_links.iter().filter(|l| l.as_str() == path).count();
            if cnt != 1 {
                errors.push(format!("missing-or-duplicate-year  {path}"));
            }
        }
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        if let Some(plinks) = links.get(&path) {
            for dest in plinks {
                *counts.entry(dest.clone()).or_insert(0) += 1;
            }
        }
        for (dest, count) in counts {
            if !events.contains_key(&dest) {
                continue;
            }
            if count > 1 {
                errors.push(format!("duplicate-reference  {path}"));
            }
            if path == done {
                errors.push(format!("use-year-for-done  {path}"));
            } else if let Some(tid) = topics.get(&path) {
                reverse.entry(dest).or_default().insert(tid.clone());
            } else if let Some(wid) = workspaces.get(&path) {
                reverse_ws.entry(dest).or_default().insert(wid.clone());
            } else {
                tasks.entry(dest).or_default().push(path.clone());
            }
        }
    }

    let empty_set = BTreeSet::new();
    let empty_vec = Vec::new();
    for (path, info) in &events {
        let actual = reverse.get(path).unwrap_or(&empty_set);
        let actual_ws = reverse_ws.get(path).unwrap_or(&empty_set);
        let task_list = tasks.get(path).unwrap_or(&empty_vec);

        if !info.merged_into.is_empty() {
            let mut seen = BTreeSet::new();
            seen.insert(info.id.clone());
            let mut target = info.merged_into.clone();
            while !target.is_empty() {
                let Some(tpath) = event_ids.get(&target) else {
                    errors.push(format!("bad-merge-target  {path}"));
                    break;
                };
                if !seen.insert(target.clone()) {
                    errors.push(format!("bad-merge-target  {path}"));
                    break;
                }
                target = events
                    .get(tpath)
                    .map(|e| e.merged_into.clone())
                    .unwrap_or_default();
            }
        }

        match &info.indexes {
            None => {
                if !actual.is_empty()
                    || (info.merged_into.is_empty() && !FIXED_EVENTS.contains(&path.as_str()))
                {
                    errors.push(format!("missing-indexes-field  {path}"));
                }
            }
            Some(expected) => {
                if expected.iter().any(|t| !topic_ids.contains_key(t)) {
                    errors.push(format!("unknown-topic  {path}"));
                }
                if expected.iter().any(|t| !actual.contains(t)) {
                    errors.push(format!("missing-reference  {path}"));
                }
                if actual.iter().any(|t| !expected.contains(t)) {
                    errors.push(format!("undeclared-reference  {path}"));
                }
            }
        }

        if let Some(expected_ws) = &info.workspaces {
            if expected_ws.iter().any(|w| !workspace_ids.contains_key(w)) {
                errors.push(format!("unknown-workspace  {path}"));
            }
            if expected_ws.iter().any(|w| !actual_ws.contains(w)) {
                errors.push(format!("missing-workspace-reference  {path}"));
            }
            if actual_ws.iter().any(|w| !expected_ws.contains(w)) {
                errors.push(format!("undeclared-workspace-reference  {path}"));
            }
        }

        let valid = if is_active_status(&info.status) {
            task_list.len() == 1 && task_list[0] == todo
        } else if is_closed_status(&info.status) {
            task_list.len() == 1 && annual.contains(&task_list[0])
        } else {
            info.status.is_empty() && task_list.is_empty()
        };
        if !valid {
            errors.push(format!("task-mismatch  {path}"));
        }
    }

    errors.sort();
    errors
}
