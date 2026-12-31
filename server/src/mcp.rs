//! MCP Streamable HTTP & stdio server with compact, token-efficient responses.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::info;
use uuid::Uuid;

use crate::auth::{authenticate_bearer, constant_time_eq_str, AgentIdentity};
use crate::domain::{AppendJournalArgs, ReadOptions, UpsertEventArgs};
use crate::indexer::{truncate_chars, SearchHit, WorkspaceBrief};
use crate::store::KBManager;

const SERVER_INSTRUCTIONS: &str = concat!(
    "GitLab-backed high-performance shared Knowledge Base gateway (Rust). ",
    "Start project sessions with kb_brief(workspace) for a compact cross-agent briefing in 1 call. ",
    "Use kb_search (multi-term + section-aware) before creating new records. ",
    "Use kb_read with view='outline'|'tail'|'section' or batch ids to save tokens. ",
    "Always pass current workspace directory name via 'workspace' on writes; ",
    "kb_upsert_event defaults to mode='append' and supports optional journal_note for single-transaction session recording."
);

fn tool_definitions() -> Value {
    json!([
        {
            "name": "kb_brief",
            "description": "One-call compact startup/handoff briefing for a workspace: L0/L1 summaries of all workspace events, active todos, and recent cross-agent updates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": {"type": "string", "description": "Current project/workspace folder name (e.g. 'demo')."},
                    "since": {"type": "string", "description": "Optional YYYY-MM-DD lower bound for recent activity."},
                    "max_chars": {"type": "integer", "description": "Max output chars (default 2400)."},
                    "format": {"type": "string", "enum": ["compact", "json"], "description": "Default 'compact' (token-efficient markdown)."},
                    "kb": {"type": "string"}
                },
                "required": ["workspace"]
            }
        },
        {
            "name": "kb_overview",
            "description": "Return KB topics, workspaces, todo summary, and recent commits.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kb": {"type": "string"},
                    "compact": {"type": "boolean", "description": "Default true for compact token-saving output."}
                }
            }
        },
        {
            "name": "kb_search",
            "description": "Multi-term, section-aware full-text & metadata search ranked by BM25 + recency across authorized KBs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Space-separated keywords (Chinese/English supported)."},
                    "kb": {"type": "string"},
                    "doc_type": {"type": "string"},
                    "topic": {"type": "string"},
                    "status": {"type": "string"},
                    "workspace": {"type": "string"},
                    "agent": {"type": "string"},
                    "limit": {"type": "integer", "default": 10},
                    "format": {"type": "string", "enum": ["compact", "json"], "description": "Default 'compact'."}
                }
            }
        },
        {
            "name": "kb_read",
            "description": "Progressive L0/L1/L2 & batch reader: read single id_or_path or batch ids with view='outline'|'tail'|'section'|'full'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id_or_path": {"type": "string", "description": "Single event/topic/workspace ID or relative path."},
                    "ids": {"type": "array", "items": {"type": "string"}, "description": "Batch list of IDs or paths to read in one call."},
                    "view": {"type": "string", "enum": ["full", "outline", "tail", "section"], "description": "Progressive disclosure view (default 'full' or 'section' when sections/lines set)."},
                    "sections": {"type": "array", "items": {"type": "string"}, "description": "Section heading keywords to extract when view='section'."},
                    "tail_n": {"type": "integer", "description": "Number of latest sections for view='tail' (default 3)."},
                    "start_line": {"type": "integer"},
                    "end_line": {"type": "integer"},
                    "max_chars": {"type": "integer", "description": "Safety cap per doc (default 12000)."},
                    "kb": {"type": "string"}
                }
            }
        },
        {
            "name": "kb_upsert_event",
            "description": "Create/update final record events/<event_id>.md with automatic agent attribution, workspace aggregation, optional L0 summary, and optional journal_note in one atomic Git commit.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "event_id": {"type": "string"},
                    "event_type": {"type": "string"},
                    "title": {"type": "string"},
                    "content": {"type": "string"},
                    "summary": {"type": "string", "description": "Optional L0 one-line summary (auto-extracted if omitted)."},
                    "indexes": {"type": "array", "items": {"type": "string"}},
                    "tags": {"type": "array", "items": {"type": "string"}},
                    "status": {"type": "string"},
                    "workspace": {"type": "string"},
                    "sources": {"type": "array", "items": {"type": "string"}},
                    "journal_note": {"type": "string", "description": "Optional execution note appended to today's journal in the same atomic commit."},
                    "mode": {"type": "string", "enum": ["append", "replace"], "default": "append"},
                    "expected_revision": {"type": "string"},
                    "kb": {"type": "string"}
                },
                "required": ["event_id", "event_type", "title", "content"]
            }
        },
        {
            "name": "kb_append_journal",
            "description": "Append an execution-process note to journal/YYYY/MM/YYYY-MM-DD.md attributed with '<agent> @ <workspace>'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "content": {"type": "string"},
                    "entry_date": {"type": "string"},
                    "event_ids": {"type": "array", "items": {"type": "string"}},
                    "workspace": {"type": "string"},
                    "source_refs": {"type": "array", "items": {"type": "string"}},
                    "kb": {"type": "string"}
                },
                "required": ["content"]
            }
        },
        {
            "name": "kb_manage_topic",
            "description": "Create or update a topic index under indexes/ and register it in INDEX.md or its parent topic.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "topic_id": {"type": "string"},
                    "title": {"type": "string"},
                    "scope": {"type": "string"},
                    "parent_id": {"type": "string"},
                    "kb": {"type": "string"}
                },
                "required": ["topic_id", "title", "scope"]
            }
        },
        {
            "name": "kb_check",
            "description": "Run read-only structural validation on the knowledge base repository.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kb": {"type": "string"}
                }
            }
        }
    ])
}

fn arg_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
}

fn arg_str_list(args: &Value, key: &str) -> Option<Vec<String>> {
    args.get(key).and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|x| x.as_str().map(ToString::to_string))
            .collect()
    })
}

fn arg_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key).and_then(|v| v.as_u64()).map(|n| n as usize)
}

fn format_search_compact(hits: &[SearchHit]) -> String {
    if hits.is_empty() {
        return "0 hits.".to_string();
    }
    let mut out = format!("{} hit(s):\n", hits.len());
    for (i, h) in hits.iter().enumerate() {
        let mut meta = Vec::new();
        if !h.updated.is_empty() {
            meta.push(h.updated.clone());
        }
        if !h.workspaces.is_empty() {
            meta.push(format!("@{}", h.workspaces.join(",")));
        }
        if !h.contributors.is_empty() {
            meta.push(format!("by:{}", h.contributors.join(",")));
        }
        if !h.status.is_empty() {
            meta.push(format!("status:{}", h.status));
        }
        out.push_str(&format!(
            "{}. [{}] {} ({}) | {}\n",
            i + 1,
            h.id,
            h.title,
            h.path,
            meta.join(" · ")
        ));
        if !h.matched_section.is_empty() {
            if let Some((s, e)) = h.section_lines {
                out.push_str(&format!("   sec: {} (L{}-L{})\n", h.matched_section, s, e));
            } else {
                out.push_str(&format!("   sec: {}\n", h.matched_section));
            }
        }
        let body_line = if !h.snippet.is_empty() {
            &h.snippet
        } else {
            &h.summary
        };
        if !body_line.is_empty() {
            out.push_str(&format!("   {}\n", truncate_chars(body_line, 160)));
        }
    }
    out.trim_end().to_string()
}

fn format_brief_compact(brief: &WorkspaceBrief, max_chars: usize) -> String {
    let mut out = format!("# Brief · {} (kb: {})\n", brief.workspace, brief.kb);

    if !brief.active_todos.is_empty() {
        out.push_str("\n## Active Todos\n");
        for t in &brief.active_todos {
            out.push_str(&format!(
                "- [{}] {} ({}, updated {} by {})\n",
                t.id, t.title, t.status, t.updated, t.updated_by
            ));
        }
    }

    out.push_str(&format!("\n## Events ({})\n", brief.events.len()));
    if brief.events.is_empty() {
        out.push_str("(none yet)\n");
    } else {
        for e in &brief.events {
            let latest = if e.latest_heading.is_empty() {
                String::new()
            } else {
                format!(" | latest: {}", e.latest_heading)
            };
            out.push_str(&format!(
                "- [{}] {} ({} · {} chars · by {}{})\n",
                e.id, e.title, e.updated, e.char_count, e.updated_by, latest
            ));
            if !e.summary.is_empty() {
                out.push_str(&format!("  L0: {}\n", truncate_chars(&e.summary, 130)));
            }
        }
    }

    if !brief.recent_activity.is_empty() {
        out.push_str(&format!("\n## Recent Cross-Agent Activity ({})\n", brief.recent_activity.len()));
        for a in &brief.recent_activity {
            let who = if a.agent.is_empty() {
                String::new()
            } else {
                format!(" · {}", a.agent)
            };
            out.push_str(&format!(
                "- {} [{} L{}-L{}]{}: {} — {}\n",
                a.updated,
                a.path,
                a.start_line,
                a.end_line,
                who,
                a.heading,
                truncate_chars(&a.excerpt, 100)
            ));
        }
    }

    let trimmed = out.trim_end();
    if trimmed.chars().count() > max_chars {
        truncate_chars(trimmed, max_chars)
    } else {
        trimmed.to_string()
    }
}

pub async fn dispatch_tool(
    manager: &Arc<KBManager>,
    agent: &AgentIdentity,
    name: &str,
    args: &Value,
) -> Result<String, String> {
    match name {
        "kb_brief" => {
            let ws = arg_str(args, "workspace")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "workspace is required.".to_string())?;
            let since = arg_str(args, "since");
            let max_chars = arg_usize(args, "max_chars").unwrap_or(2400).clamp(400, 20_000);
            let format = arg_str(args, "format").unwrap_or_else(|| "compact".to_string());
            let kb = arg_str(args, "kb");
            let store = manager.get_store(kb.as_deref()).map_err(|e| e.to_string())?;
            let brief = store
                .brief(agent, ws, since, 8)
                .await
                .map_err(|e| e.to_string())?;
            if format == "json" {
                Ok(serde_json::to_string(&brief).unwrap_or_default())
            } else {
                Ok(format_brief_compact(&brief, max_chars))
            }
        }
        "kb_overview" => {
            let kb = arg_str(args, "kb");
            let compact = args.get("compact").and_then(|v| v.as_bool()).unwrap_or(true);
            let store = manager.get_store(kb.as_deref()).map_err(|e| e.to_string())?;
            let data = store.overview(agent).await.map_err(|e| e.to_string())?;
            if !compact {
                return Ok(serde_json::to_string(&data).unwrap_or_default());
            }
            let topics: Vec<&str> = data
                .get("topics")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            let workspaces: Vec<&str> = data
                .get("workspaces")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            let commits: Vec<&str> = data
                .get("recent_commits")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            let todo_md = data.get("todo_md").and_then(|v| v.as_str()).unwrap_or("").trim();
            let mut out = format!(
                "kb: {} ({})\ntopics: {}\nworkspaces: {}\n",
                data.get("kb").and_then(|v| v.as_str()).unwrap_or(""),
                data.get("write_mode").and_then(|v| v.as_str()).unwrap_or(""),
                topics.join(", "),
                workspaces.join(", ")
            );
            if !todo_md.is_empty() {
                out.push_str(&format!("\n## Todo\n{}\n", truncate_chars(todo_md, 1000)));
            }
            if !commits.is_empty() {
                out.push_str("\n## Recent Commits\n");
                for c in commits {
                    out.push_str(&format!("- {c}\n"));
                }
            }
            Ok(out.trim_end().to_string())
        }
        "kb_search" => {
            let query = arg_str(args, "query").unwrap_or_default();
            let kb = arg_str(args, "kb");
            let doc_type = arg_str(args, "doc_type");
            let topic = arg_str(args, "topic");
            let status = arg_str(args, "status");
            let workspace = arg_str(args, "workspace");
            let agent_filter = arg_str(args, "agent");
            let limit = arg_usize(args, "limit").unwrap_or(10);
            let format = arg_str(args, "format").unwrap_or_else(|| "compact".to_string());

            let hits = manager
                .search_all(
                    agent,
                    query,
                    kb,
                    doc_type,
                    topic,
                    status,
                    workspace,
                    agent_filter,
                    limit,
                )
                .await
                .map_err(|e| e.to_string())?;

            if format == "json" {
                Ok(serde_json::to_string(&json!({"count": hits.len(), "hits": hits}))
                    .unwrap_or_default())
            } else {
                Ok(format_search_compact(&hits))
            }
        }
        "kb_read" => {
            let kb = arg_str(args, "kb");
            let store = manager.get_store(kb.as_deref()).map_err(|e| e.to_string())?;
            let opts = ReadOptions {
                view: arg_str(args, "view").unwrap_or_default(),
                sections: arg_str_list(args, "sections").unwrap_or_default(),
                tail_n: arg_usize(args, "tail_n").unwrap_or(3),
                start_line: arg_usize(args, "start_line"),
                end_line: arg_usize(args, "end_line"),
                max_chars: arg_usize(args, "max_chars").unwrap_or(12_000),
            };
            if let Some(ids) = arg_str_list(args, "ids").filter(|v| !v.is_empty()) {
                let docs = store
                    .read_docs_batch(agent, ids, opts)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(serde_json::to_string(&json!({"count": docs.len(), "docs": docs}))
                    .unwrap_or_default())
            } else {
                let id_or_path = arg_str(args, "id_or_path")
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "Provide 'id_or_path' or 'ids'.".to_string())?;
                let doc = store
                    .read_doc(agent, id_or_path, opts)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(serde_json::to_string(&doc).unwrap_or_default())
            }
        }
        "kb_upsert_event" => {
            let kb = arg_str(args, "kb");
            let up = UpsertEventArgs {
                event_id: arg_str(args, "event_id").unwrap_or_default(),
                event_type: arg_str(args, "event_type").unwrap_or_default(),
                title: arg_str(args, "title").unwrap_or_default(),
                content: arg_str(args, "content").unwrap_or_default(),
                summary: arg_str(args, "summary"),
                indexes: arg_str_list(args, "indexes"),
                tags: arg_str_list(args, "tags"),
                status: arg_str(args, "status"),
                workspace: arg_str(args, "workspace"),
                sources: arg_str_list(args, "sources"),
                journal_note: arg_str(args, "journal_note"),
                mode: arg_str(args, "mode").unwrap_or_else(|| "append".to_string()),
                expected_revision: arg_str(args, "expected_revision"),
                agent_name: agent.name.clone(),
            };
            let res = manager
                .upsert_event(agent, kb.as_deref(), up)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::to_string(&res).unwrap_or_default())
        }
        "kb_append_journal" => {
            let kb = arg_str(args, "kb");
            let ja = AppendJournalArgs {
                content: arg_str(args, "content").unwrap_or_default(),
                entry_date: arg_str(args, "entry_date"),
                event_ids: arg_str_list(args, "event_ids"),
                workspace: arg_str(args, "workspace"),
                source_refs: arg_str_list(args, "source_refs"),
                agent_name: agent.name.clone(),
            };
            let res = manager
                .append_journal(agent, kb.as_deref(), ja)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::to_string(&res).unwrap_or_default())
        }
        "kb_manage_topic" => {
            let kb = arg_str(args, "kb");
            let res = manager
                .manage_topic(
                    agent,
                    kb.as_deref(),
                    arg_str(args, "topic_id").unwrap_or_default(),
                    arg_str(args, "title").unwrap_or_default(),
                    arg_str(args, "scope").unwrap_or_default(),
                    arg_str(args, "parent_id"),
                )
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::to_string(&res).unwrap_or_default())
        }
        "kb_check" => {
            let kb = arg_str(args, "kb");
            let store = manager.get_store(kb.as_deref()).map_err(|e| e.to_string())?;
            let res = store.check(agent).await.map_err(|e| e.to_string())?;
            Ok(serde_json::to_string(&res).unwrap_or_default())
        }
        other => Err(format!("Unknown tool: {other}")),
    }
}

pub async fn handle_jsonrpc_one(
    manager: &Arc<KBManager>,
    agent: &AgentIdentity,
    msg: &Value,
) -> (Option<Value>, Option<String>) {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications (no id) require no JSON-RPC response body
    if id.is_none() || method.starts_with("notifications/") {
        return (None, None);
    }
    let req_id = id.unwrap();

    match method {
        "initialize" => {
            let client_ver = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2025-03-26");
            let sid = Uuid::new_v4().to_string();
            let resp = json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": client_ver,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "kb-mcp-rs",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": SERVER_INSTRUCTIONS
                }
            });
            (Some(resp), Some(sid))
        }
        "ping" => (
            Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {}
            })),
            None,
        ),
        "tools/list" => (
            Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "tools": tool_definitions()
                }
            })),
            None,
        ),
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match dispatch_tool(manager, agent, name, &arguments).await {
                Ok(text) => (
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{"type": "text", "text": text}],
                            "isError": false
                        }
                    })),
                    None,
                ),
                Err(err) => (
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{"type": "text", "text": err}],
                            "isError": true
                        }
                    })),
                    None,
                ),
            }
        }
        _ => (
            Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32601,
                    "message": format!("Method not found: {method}")
                }
            })),
            None,
        ),
    }
}

async fn health_handler(State(manager): State<Arc<KBManager>>) -> impl IntoResponse {
    let repos: Vec<&String> = manager.config.repos.keys().collect();
    Json(json!({
        "status": "ok",
        "engine": "rust",
        "version": env!("CARGO_PKG_VERSION"),
        "default_repo": manager.config.default_repo,
        "repos": repos
    }))
}

async fn webhook_handler(
    State(manager): State<Arc<KBManager>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !manager.config.webhook_secret.is_empty() {
        let provided = headers
            .get("x-gitlab-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !constant_time_eq_str(provided, &manager.config.webhook_secret) {
            return (StatusCode::FORBIDDEN, Json(json!({"error": "invalid webhook token"})))
                .into_response();
        }
    }
    let payload: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let project_path = payload
        .get("project")
        .and_then(|p| p.get("path_with_namespace"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match manager.handle_webhook(project_path).await {
        Ok(refreshed) => (
            StatusCode::OK,
            Json(json!({"status": "ok", "refreshed": refreshed})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn mcp_post_handler(
    State(manager): State<Arc<KBManager>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let auth_header = headers.get("authorization").and_then(|v| v.to_str().ok());
    let agent = match authenticate_bearer(&manager.config, auth_header) {
        Ok(a) => a,
        Err(e) => {
            return (StatusCode::UNAUTHORIZED, Json(json!({"error": e.to_string()})))
                .into_response();
        }
    };

    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {"code": -32700, "message": format!("Parse error: {e}")}
                })),
            )
                .into_response();
        }
    };

    let mut session_id: Option<String> = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);

    let out_body: Option<Value> = if let Some(arr) = payload.as_array() {
        let mut responses = Vec::new();
        for item in arr {
            let (resp, new_sid) = handle_jsonrpc_one(&manager, &agent, item).await;
            if let Some(s) = new_sid {
                session_id = Some(s);
            }
            if let Some(r) = resp {
                responses.push(r);
            }
        }
        if responses.is_empty() {
            None
        } else {
            Some(Value::Array(responses))
        }
    } else {
        let (resp, new_sid) = handle_jsonrpc_one(&manager, &agent, &payload).await;
        if let Some(s) = new_sid {
            session_id = Some(s);
        }
        resp
    };

    let mut response = match out_body {
        Some(v) => (StatusCode::OK, Json(v)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    };
    if let Some(sid) = session_id {
        if let Ok(hv) = HeaderValue::from_str(&sid) {
            response.headers_mut().insert("mcp-session-id", hv);
        }
    }
    response
}

async fn mcp_get_handler() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

async fn mcp_delete_handler() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

pub fn build_router(manager: Arc<KBManager>) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/webhook/gitlab", post(webhook_handler))
        .route(
            "/mcp",
            post(mcp_post_handler)
                .get(mcp_get_handler)
                .delete(mcp_delete_handler),
        )
        .with_state(manager)
}

pub async fn run_stdio(manager: Arc<KBManager>, agent: AgentIdentity) -> std::io::Result<()> {
    info!(agent = %agent.name, "kb-mcp-rs listening on stdio");
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let (resp, _) = handle_jsonrpc_one(&manager, &agent, &msg).await;
        if let Some(r) = resp {
            let mut s = serde_json::to_string(&r).unwrap_or_default();
            s.push('\n');
            stdout.write_all(s.as_bytes()).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}
