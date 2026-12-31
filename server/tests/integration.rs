//! Comprehensive integration, P0 feature, HTTP MCP E2E, and latency tests for kb-mcp-rs.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};
use tempfile::TempDir;

use kb_mcp_rs::auth::{authenticate_bearer, AgentIdentity};
use kb_mcp_rs::config::{AgentPermission, AgentTokenConfig, AppConfig, RepoConfig, WriteMode};
use kb_mcp_rs::domain::{
    detect_sensitive, manage_topic, read_doc_view, upsert_event, AppendJournalArgs, ReadOptions,
    UpsertEventArgs,
};
use kb_mcp_rs::indexer::RepoIndexer;
use kb_mcp_rs::mcp::build_router;
use kb_mcp_rs::store::KBManager;
use kb_mcp_rs::validator::check_repo;

fn template_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("kb-template")
}

fn copy_dir_all(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let ty = entry.file_type().unwrap();
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn git_ok(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("git spawn failed");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_bare_remote(tmp: &Path) -> PathBuf {
    let bare = tmp.join("remote.git");
    let seed = tmp.join("seed");
    git_ok(
        tmp,
        &["init", "--bare", "--initial-branch=main", bare.to_str().unwrap()],
    );
    copy_dir_all(&template_dir(), &seed);
    git_ok(&seed, &["init", "--initial-branch=main"]);
    git_ok(&seed, &["config", "user.name", "init"]);
    git_ok(&seed, &["config", "user.email", "init@kb.local"]);
    git_ok(&seed, &["add", "-A"]);
    git_ok(&seed, &["commit", "-m", "init template"]);
    git_ok(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git_ok(&seed, &["push", "-u", "origin", "main"]);
    bare
}

fn make_test_config(tmp: &Path, bare: &Path) -> AppConfig {
    let mut agents = BTreeMap::new();
    agents.insert("antigravity".to_string(), AgentPermission::Write);
    agents.insert("codex".to_string(), AgentPermission::Write);
    agents.insert("claude-code".to_string(), AgentPermission::Write);
    agents.insert("viewer".to_string(), AgentPermission::Read);

    let rcfg = RepoConfig {
        key: "personal".to_string(),
        description: "Personal KB".to_string(),
        git_url: bare.to_string_lossy().into_owned(),
        gitlab_api_base: String::new(),
        gitlab_project_path: "data/agent-memory/personal".to_string(),
        default_branch: "main".to_string(),
        write_mode: WriteMode::Direct,
        gitlab_token_env: String::new(),
        gitlab_token: String::new(),
        agents,
    };

    let mut repos = BTreeMap::new();
    repos.insert("personal".to_string(), rcfg);

    let mut tokens = BTreeMap::new();
    tokens.insert(
        "tok-ag".to_string(),
        AgentTokenConfig {
            name: "antigravity".to_string(),
            email: "antigravity@kb.local".to_string(),
            token: "tok-ag".to_string(),
        },
    );
    tokens.insert(
        "tok-codex".to_string(),
        AgentTokenConfig {
            name: "codex".to_string(),
            email: "codex@kb.local".to_string(),
            token: "tok-codex".to_string(),
        },
    );
    tokens.insert(
        "tok-view".to_string(),
        AgentTokenConfig {
            name: "viewer".to_string(),
            email: "viewer@kb.local".to_string(),
            token: "tok-view".to_string(),
        },
    );

    AppConfig {
        data_dir: tmp.join("data"),
        default_repo: "personal".to_string(),
        sync_ttl_seconds: 30,
        repos,
        agent_tokens: tokens,
        webhook_secret: "wh-sec".to_string(),
        host: "127.0.0.1".to_string(),
        port: 0,
    }
}

#[test]
fn test_template_is_structurally_valid() {
    let findings = check_repo(&template_dir());
    assert!(findings.is_empty(), "Unexpected findings: {findings:?}");
}

#[test]
fn test_multi_term_section_search_and_bm25_ranking() {
    let td = TempDir::new().unwrap();
    let repo = td.path().join("repo");
    copy_dir_all(&template_dir(), &repo);

    manage_topic(&repo, "projects", "项目", "业务项目", None).unwrap();

    // Older doc with high relevance to both "订单系统" and "权限" in a specific section
    upsert_event(
        &repo,
        UpsertEventArgs {
            event_id: "order-auth".into(),
            event_type: "architecture".into(),
            title: "订单系统权限架构".into(),
            content: "## 背景\n\n基础架构说明。\n\n## RBAC 权限校验\n\n订单系统采用网关 JWT 与细粒度 RBAC 权限矩阵控制接口访问，避免越权。\n".into(),
            summary: Some("订单系统网关与 RBAC 权限校验方案".into()),
            indexes: Some(vec!["projects".into()]),
            tags: Some(vec!["rbac".into(), "auth".into()]),
            status: Some("pending".into()),
            workspace: Some("订单系统".into()),
            sources: Some(vec!["https://internal.example.com/order-auth".into()]),
            journal_note: None,
            mode: "append".into(),
            expected_revision: None,
            agent_name: "antigravity".into(),
        },
    )
    .unwrap();

    // Unrelated doc mentioning only one term lightly
    upsert_event(
        &repo,
        UpsertEventArgs {
            event_id: "misc-ui".into(),
            event_type: "note".into(),
            title: "前端样式微调".into(),
            content: "顺便提了一句订单系统前端主题色调整，其余无涉。".into(),
            summary: None,
            indexes: Some(vec!["projects".into()]),
            tags: Some(vec!["ui".into()]),
            status: None,
            workspace: Some("订单系统".into()),
            sources: None,
            journal_note: None,
            mode: "append".into(),
            expected_revision: None,
            agent_name: "codex".into(),
        },
    )
    .unwrap();

    assert!(check_repo(&repo).is_empty());

    let idx = RepoIndexer::new("personal".into(), td.path().join("idx.db")).unwrap();
    let count = idx.rebuild_all(&repo, "sha-1").unwrap();
    assert!(count >= 4);

    // Multi-term non-adjacent Chinese query
    let hits = idx
        .search("订单系统 权限", None, Some("projects"), None, Some("订单系统"), None, 10)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "order-auth");
    assert_eq!(hits[0].matched_section, "RBAC 权限校验");
    assert!(hits[0].section_lines.is_some());

    // Single term ranking: higher BM25 relevance ranks first
    let hits_all = idx.search("订单系统", None, None, None, None, None, 10).unwrap();
    assert!(hits_all.len() >= 2);
    assert_eq!(hits_all[0].id, "order-auth");
}

#[test]
fn test_progressive_read_views_and_combined_journal_write() {
    let td = TempDir::new().unwrap();
    let repo = td.path().join("repo");
    copy_dir_all(&template_dir(), &repo);
    manage_topic(&repo, "infra", "基础设施", "工具链与服务", None).unwrap();

    // Create + append journal in ONE atomic domain plan
    let p1 = upsert_event(
        &repo,
        UpsertEventArgs {
            event_id: "kb-rust".into(),
            event_type: "project".into(),
            title: "Rust 知识库重构".into(),
            content: "初始化架构，采用 Axum + Rusqlite WAL。".into(),
            summary: Some("Rust 重写 kb-mcp 落地 P0 优化".into()),
            indexes: Some(vec!["infra".into()]),
            tags: Some(vec!["rust".into()]),
            status: Some("in_progress".into()),
            workspace: Some("/workspace/demo".into()),
            sources: None,
            journal_note: Some("完成第一阶段原型并同步建档。".into()),
            mode: "append".into(),
            expected_revision: None,
            agent_name: "antigravity".into(),
        },
    )
    .unwrap();
    assert!(p1.summary.get("journal_path").is_some());

    // Append 3 more sections from different agents
    for (ag, txt) in [
        ("codex", "补充多词分词与按节检索。"),
        ("claude-code", "补充渐进读取与批量接口。"),
        ("antigravity", "完成本地压测验证。"),
    ] {
        upsert_event(
            &repo,
            UpsertEventArgs {
                event_id: "kb-rust".into(),
                event_type: "project".into(),
                title: "Rust 知识库重构".into(),
                content: txt.into(),
                summary: None,
                indexes: None,
                tags: None,
                status: None,
                workspace: Some("demo".into()),
                sources: None,
                journal_note: None,
                mode: "append".into(),
                expected_revision: None,
                agent_name: ag.into(),
            },
        )
        .unwrap();
    }
    assert!(check_repo(&repo).is_empty());

    // L1 outline view
    let outline_res = read_doc_view(
        "personal",
        &repo,
        "kb-rust",
        &ReadOptions {
            view: "outline".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(outline_res.outline.len(), 4);
    assert!(outline_res.content.contains("codex @ demo"));

    // Tail view (latest 2 sections only)
    let tail_res = read_doc_view(
        "personal",
        &repo,
        "kb-rust",
        &ReadOptions {
            view: "tail".into(),
            tail_n: 2,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(tail_res.truncated);
    assert!(tail_res.content.contains("完成本地压测验证"));
    assert!(tail_res.content.contains("补充渐进读取"));
    assert!(!tail_res.content.contains("补充多词分词"));

    // Targeted section view
    let sec_res = read_doc_view(
        "personal",
        &repo,
        "kb-rust",
        &ReadOptions {
            view: "section".into(),
            sections: vec!["codex".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(sec_res.content.contains("补充多词分词"));
    assert!(!sec_res.content.contains("完成本地压测验证"));

    // Workspace brief check
    let idx = RepoIndexer::new("personal".into(), td.path().join("brief.db")).unwrap();
    idx.rebuild_all(&repo, "sha-brief").unwrap();
    let brief = idx.workspace_brief("demo", None, 8).unwrap();
    assert_eq!(brief.events.len(), 1);
    assert_eq!(brief.active_todos.len(), 1);
    assert!(brief.recent_activity.len() >= 3);
    assert_eq!(brief.events[0].summary, "Rust 重写 kb-mcp 落地 P0 优化");
}

#[test]
fn test_sensitive_and_auth_and_optimistic_lock() {
    assert!(detect_sensitive("token=glpat-AbCdEf1234567890").contains(&"gitlab_token".to_string()));
    assert!(detect_sensitive("-----BEGIN OPENSSH PRIVATE KEY-----").contains(&"private_key".to_string()));
    assert!(detect_sensitive("普通中文技术笔记").is_empty());

    let td = TempDir::new().unwrap();
    let bare = init_bare_remote(td.path());
    let cfg = make_test_config(td.path(), &bare);
    let ag = authenticate_bearer(&cfg, Some("Bearer tok-ag")).unwrap();
    assert_eq!(ag.name, "antigravity");
    assert!(authenticate_bearer(&cfg, Some("Bearer bad")).is_err());

    let repo = td.path().join("lock_repo");
    copy_dir_all(&template_dir(), &repo);
    manage_topic(&repo, "work", "工作", "工作记录", None).unwrap();
    let p1 = upsert_event(
        &repo,
        UpsertEventArgs {
            event_id: "e-lock".into(),
            event_type: "note".into(),
            title: "锁测试".into(),
            content: "初版".into(),
            summary: None,
            indexes: Some(vec!["work".into()]),
            tags: None,
            status: None,
            workspace: Some("demo".into()),
            sources: None,
            journal_note: None,
            mode: "append".into(),
            expected_revision: None,
            agent_name: "antigravity".into(),
        },
    )
    .unwrap();
    let rev1 = p1.summary["revision"].as_str().unwrap().to_string();

    // Replace without expected_revision must fail
    let bad = upsert_event(
        &repo,
        UpsertEventArgs {
            event_id: "e-lock".into(),
            event_type: "note".into(),
            title: "锁测试".into(),
            content: "覆写".into(),
            summary: None,
            indexes: Some(vec!["work".into()]),
            tags: None,
            status: None,
            workspace: Some("demo".into()),
            sources: None,
            journal_note: None,
            mode: "replace".into(),
            expected_revision: None,
            agent_name: "codex".into(),
        },
    );
    assert!(bad.is_err());

    // Replace with valid revision succeeds
    let ok = upsert_event(
        &repo,
        UpsertEventArgs {
            event_id: "e-lock".into(),
            event_type: "note".into(),
            title: "锁测试".into(),
            content: "定稿".into(),
            summary: None,
            indexes: Some(vec!["work".into()]),
            tags: None,
            status: Some("completed".into()),
            workspace: Some("demo".into()),
            sources: None,
            journal_note: None,
            mode: "replace".into(),
            expected_revision: Some(rev1),
            agent_name: "codex".into(),
        },
    )
    .unwrap();
    assert_eq!(ok.summary["action"], "replace");
    assert!(check_repo(&repo).is_empty());
}

#[tokio::test]
async fn test_http_mcp_e2e_concurrent_writes_and_read_latency() {
    let td = TempDir::new().unwrap();
    let bare = init_bare_remote(td.path());
    let cfg = make_test_config(td.path(), &bare);
    let mgr = Arc::new(KBManager::new(cfg).unwrap());
    let app = build_router(Arc::clone(&mgr));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let base = format!("http://{addr}");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. /health
    let health: Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["engine"], "rust");

    // 2. Unauthorized returns 401
    let unauth = client
        .post(format!("{base}/mcp"))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    // 3. MCP initialize + session header + notifications/initialized (202)
    let init_resp = client
        .post(format!("{base}/mcp"))
        .header("Authorization", "Bearer tok-ag")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "test", "version": "1.0"}}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(init_resp.status().as_u16(), 200);
    let sid = init_resp
        .headers()
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let init_json: Value = init_resp.json().await.unwrap();
    assert_eq!(init_json["result"]["serverInfo"]["name"], "kb-mcp-rs");

    let notif = client
        .post(format!("{base}/mcp"))
        .header("Authorization", "Bearer tok-ag")
        .header("Mcp-Session-Id", &sid)
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(notif.status().as_u16(), 202);

    // 4. tools/list returns all 8 tools including kb_brief
    let tools_json: Value = client
        .post(format!("{base}/mcp"))
        .header("Authorization", "Bearer tok-ag")
        .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tools = tools_json["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 8);
    assert!(tools.iter().any(|t| t["name"] == "kb_brief"));

    // 5. Create topic + combined event & journal write via MCP
    let call_mcp = |token: &'static str, id: u64, name: &'static str, args: Value| {
        let client = client.clone();
        let url = format!("{base}/mcp");
        async move {
            let v: Value = client
                .post(&url)
                .header("Authorization", format!("Bearer {token}"))
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": args}
                }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(v["result"]["isError"], false, "Tool {name} failed: {v}");
            v["result"]["content"][0]["text"].as_str().unwrap().to_string()
        }
    };

    call_mcp(
        "tok-ag",
        3,
        "kb_manage_topic",
        json!({"topic_id": "infra", "title": "基础设施", "scope": "服务与架构"}),
    )
    .await;

    let write_text = call_mcp(
        "tok-ag",
        4,
        "kb_upsert_event",
        json!({
            "event_id": "rust-mcp",
            "event_type": "architecture",
            "title": "Rust MCP 性能优化",
            "content": "## 读写分离\n\n读路径完全脱离写锁，结合 SQLite WAL 持久连接池实现亚毫秒级检索。",
            "summary": "Rust 重写实现读写分离、按节多词索引与 kb_brief",
            "indexes": ["infra"],
            "tags": ["rust", "mcp", "wal"],
            "status": "in_progress",
            "workspace": "demo",
            "journal_note": "完成 Rust 重写并跑通 HTTP MCP 集成测试。"
        }),
    )
    .await;
    let write_json: Value = serde_json::from_str(&write_text).unwrap();
    assert_eq!(write_json["status"], "committed");
    assert!(write_json["journal_path"].as_str().unwrap().starts_with("journal/"));

    // 6. Sensitive write from Codex falls back to MR branch (never lands on main)
    let sens_text = call_mcp(
        "tok-codex",
        5,
        "kb_upsert_event",
        json!({
            "event_id": "leak-test",
            "event_type": "note",
            "title": "敏感测试",
            "content": "误贴 glpat-XyZ9876543210abcdef",
            "indexes": ["infra"],
            "workspace": "demo"
        }),
    )
    .await;
    let sens_json: Value = serde_json::from_str(&sens_text).unwrap();
    assert_eq!(sens_json["status"], "mr_created");
    assert!(sens_json["branch"].as_str().unwrap().starts_with("agent/codex/"));

    // 7. Compact kb_brief & kb_search & batch kb_read
    let brief_text = call_mcp("tok-view", 6, "kb_brief", json!({"workspace": "demo"})).await;
    assert!(brief_text.contains("# Brief · demo"));
    assert!(brief_text.contains("[rust-mcp]"));
    assert!(brief_text.contains("Active Todos"));

    let search_text = call_mcp(
        "tok-view",
        7,
        "kb_search",
        json!({"query": "读写分离 连接池", "workspace": "demo"}),
    )
    .await;
    assert!(search_text.contains("[rust-mcp]"));
    assert!(search_text.contains("sec: 读写分离"));

    let batch_text = call_mcp(
        "tok-view",
        8,
        "kb_read",
        json!({"ids": ["rust-mcp", "profile"], "view": "outline"}),
    )
    .await;
    let batch_json: Value = serde_json::from_str(&batch_text).unwrap();
    assert_eq!(batch_json["count"], 2);

    // 8. Concurrent read latency benchmark (20 parallel kb_search + kb_brief over HTTP)
    let t0 = Instant::now();
    let mut futs = Vec::new();
    for i in 0..20u64 {
        if i % 2 == 0 {
            futs.push(tokio::spawn(call_mcp(
                "tok-view",
                100 + i,
                "kb_search",
                json!({"query": "读写分离", "workspace": "demo"}),
            )));
        } else {
            futs.push(tokio::spawn(call_mcp(
                "tok-view",
                100 + i,
                "kb_brief",
                json!({"workspace": "demo"}),
            )));
        }
    }
    for f in futs {
        let _ = f.await.unwrap();
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("20 concurrent HTTP MCP reads finished in {elapsed_ms:.2}ms (avg {:.2}ms/req)", elapsed_ms / 20.0);
    assert!(elapsed_ms < 2000.0, "Concurrent reads too slow: {elapsed_ms}ms");

    // 9. kb_check passes with 0 findings
    let chk_text = call_mcp("tok-view", 200, "kb_check", json!({})).await;
    let chk_json: Value = serde_json::from_str(&chk_text).unwrap();
    assert_eq!(chk_json["ok"], true);
    assert_eq!(chk_json["finding_count"], 0);

    // Verify bare repo has both antigravity author and clean main without leak-test
    let authors = git_ok(&bare, &["log", "--format=%an", "main"]);
    assert!(authors.contains("antigravity"));
    let main_files = git_ok(&bare, &["ls-tree", "-r", "--name-only", "main"]);
    assert!(!main_files.contains("events/leak-test.md"));

    // Verify journal append standalone still works
    let ag_ident = AgentIdentity {
        name: "claude-code".into(),
        email: "claude-code@kb.local".into(),
    };
    let jr = mgr
        .append_journal(
            &ag_ident,
            Some("personal"),
            AppendJournalArgs {
                content: "独立追加日志验证。".into(),
                entry_date: Some("2026-12-31".into()),
                event_ids: Some(vec!["rust-mcp".into()]),
                workspace: Some("demo".into()),
                source_refs: None,
                agent_name: "claude-code".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(jr["status"], "committed");

    server_handle.abort();
}

#[tokio::test]
async fn test_benchmark_200_docs_latency_and_token_reduction() {
    let td = TempDir::new().unwrap();
    let repo = td.path().join("bench_repo");
    copy_dir_all(&template_dir(), &repo);
    manage_topic(&repo, "projects", "项目", "项目记录", None).unwrap();

    // Seed 120 realistic multi-section events across 4 workspaces
    let workspaces = ["订单系统", "demo", "billing-core", "analytics-hub"];
    for i in 0..120usize {
        let ws = workspaces[i % workspaces.len()];
        let content = format!(
            "## 架构设计\n\n第 {i} 号模块在 {ws} 中的核心设计与接口约定，包含网关、缓存与数据库索引策略。\n\n\
             ## 2026-12-28 10:00 · antigravity @ {ws}\n\n完成初始调研与表结构评审，记录关键约束条件与依赖清单。\n\n\
             ## 2026-12-29 14:30 · codex @ {ws}\n\n实现后端接口并补充并发压测，排查权限校验与慢查询问题。\n\n\
             ## 2026-12-30 16:00 · claude-code @ {ws}\n\n复核边界条件，确认最终交付状态与回归检查结果。"
        );
        upsert_event(
            &repo,
            UpsertEventArgs {
                event_id: format!("mod-{i:03}"),
                event_type: "project".into(),
                title: format!("{ws} 模块 {i:03}"),
                content,
                summary: Some(format!("{ws} 模块 {i:03} 架构与并发权限实现总结")),
                indexes: Some(vec!["projects".into()]),
                tags: Some(vec!["arch".into(), format!("m{i}")]),
                status: if i < 3 { Some("in_progress".into()) } else { None },
                workspace: Some(ws.into()),
                sources: None,
                journal_note: None,
                mode: "append".into(),
                expected_revision: None,
                agent_name: "antigravity".into(),
            },
        )
        .unwrap();
    }

    // 1. Structural check speed on 120+ docs
    let t_chk = Instant::now();
    let findings = check_repo(&repo);
    let chk_ms = t_chk.elapsed().as_secs_f64() * 1000.0;
    assert!(findings.is_empty(), "findings: {findings:?}");

    // 2. Full FTS5 + section index rebuild speed
    let idx = RepoIndexer::new("personal".into(), td.path().join("bench.db")).unwrap();
    let t_reb = Instant::now();
    let indexed = idx.rebuild_all(&repo, "sha-bench").unwrap();
    let reb_ms = t_reb.elapsed().as_secs_f64() * 1000.0;
    assert!(indexed >= 120);

    // 3. Multi-term query latency (100 runs)
    let t_q = Instant::now();
    let mut last_hits = vec![];
    for _ in 0..100 {
        last_hits = idx
            .search("并发 权限", None, None, None, Some("订单系统"), None, 10)
            .unwrap();
    }
    let q_avg_ms = (t_q.elapsed().as_secs_f64() * 1000.0) / 100.0;
    assert!(!last_hits.is_empty());

    // 4. Workspace brief latency (100 runs)
    let t_b = Instant::now();
    let mut brief = idx.workspace_brief("订单系统", None, 8).unwrap();
    for _ in 0..99 {
        brief = idx.workspace_brief("订单系统", None, 8).unwrap();
    }
    let b_avg_ms = (t_b.elapsed().as_secs_f64() * 1000.0) / 100.0;
    assert_eq!(brief.events.len(), 30);

    // 5. Compare token/char footprint: full-doc dump vs progressive section/tail + brief
    let mut full_chars = 0usize;
    let mut sec_chars = 0usize;
    for i in (0..12).step_by(4) {
        let id = format!("mod-{i:03}");
        let full = read_doc_view("personal", &repo, &id, &ReadOptions::default()).unwrap();
        let sec = read_doc_view(
            "personal",
            &repo,
            &id,
            &ReadOptions {
                view: "section".into(),
                sections: vec!["codex".into()],
                ..Default::default()
            },
        )
        .unwrap();
        full_chars += full.content.chars().count();
        sec_chars += sec.content.chars().count();
    }
    let reduction = full_chars as f64 / sec_chars.max(1) as f64;

    println!(
        "BENCH_120_DOCS: check_repo={chk_ms:.2}ms | rebuild_index({indexed} docs)={reb_ms:.2}ms | \
         multi_term_search_avg={q_avg_ms:.2}ms | workspace_brief_avg={b_avg_ms:.2}ms | \
         read_chars full={full_chars} vs section={sec_chars} ({reduction:.2}x smaller)"
    );
}
