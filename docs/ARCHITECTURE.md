# Meridian 架构设计

Meridian 在设计理念上**基于并衍生优化自 [`EricFeng9/whoami`](https://github.com/EricFeng9/whoami)**，将单机 Git + Markdown 知识库范式扩展为面向多智能体协同的高性能服务端与客户端薄插件体系，核心遵循两条第一性原理：
1. **Git + Markdown 作为唯一事实源**：人可读、可 diff、可回滚、可 CI 校验，不依赖重型外部图数据库或黑盒云存储。
2. **服务端厚内核（MCP） + 客户端薄外衣（Plugin）**：跨 Agent 互通靠开放的 Streamable HTTP MCP 协议，主动预热与工作流封装靠极薄的客户端插件 Hook / Skill。

---

## 一、四层知识库目录模型

```text
personal/
├── documents/                 # L-Source：数据来源（附件 <=10MB 放 files/，外部资料摘录放 sources/）
├── journal/YYYY/MM/DD.md      # L-Process：按自然日记录各 Agent 执行轨迹（## HH:MM · <agent> @ <workspace>）
├── events/<event_id>.md       # L-Record：按议题存放最终结论、架构基线与长期偏好（扁平命名，永不因改分类搬文件）
├── indexes/                   # L-View：纯链接多维汇集视图（由服务端自动双向维护）
│   ├── workspaces/<ws>.md     #   按项目工作区自动汇集不同 Agent 的 events 与 journal
│   ├── <topic>.md             #   按领域主题汇集（支持多级子主题）
│   ├── todo.md                #   跟进中事务（与 done 互斥）
│   └── done/YYYY.md           #   按年度归档的已完结事务
├── INDEX.md                   # 总入口
├── AGENTS.md                  # 仓库级极简操作协议
└── tools/check_indexes.py     # 零依赖结构校验脚本（供 GitLab CI 执行）
```

---

## 二、L0 / L1 / L2 渐进披露与低 Token 机制

传统记忆 MCP 常一次性吐出整篇 Markdown 或缩进 JSON，导致上下文窗口迅速膨胀。Meridian 将读取拆为三层：

| 层级 | 工具调用 | 典型体积 | 适用场景 |
| :--- | :--- | :--- | :--- |
| **L0（极简简报）** | `kb_brief(workspace)` | ~300–600 Token | 会话启动自动预热、跨 Agent 接力快速对齐 |
| **L1（目录大纲 / 命中摘要）** | `kb_search(query)` / `kb_read(view="outline")` | ~100–300 Token | 定位相关文档、精确到具体 `##` 小节与行号 |
| **L2（定向片段 / 批量读取）** | `kb_read(view="tail"\|"section", ids=[...])` | 按需可控 | 仅拉取最近 N 段或命中的单个章节，避免整篇盲读 |

---

## 三、高性能并发与检索引擎（`server/src/`）

1. **按节多词 FTS5 引擎（`indexer.rs`）**：
   - 同时维护 `docs` / `docs_fts` 与 `sections` / `sections_fts`（按 `## ` 二级标题切块，记录 `start_line`、`end_line`、`agent`、`workspace`）。
   - 多词查询自动拆词：长词（≥3 字符）走 FTS5 `trigram`，短词（1–2 字符）组合 `LIKE` 取 `AND` 交集（无命中时平滑降级 `OR` 召回）。
   - 排序保留真实 `bm25` 权重并叠加平滑时间衰减，彻底避免“最新无关文档压过最相关老文档”。
2. **零锁读路径 + SWR 后台刷新（`store.rs`）**：
   - SQLite 开启 `WAL` + `mmap_size=256MB` + 4 条只读连接池；读请求**完全不等待写锁**。
   - 超过 `sync_ttl_seconds` 时，读请求立即返回本地热索引（`<1 ms`），同时用原子防抖标志 `AtomicBool` 派生单个后台任务异步执行 `git ls-remote` 与增量 `git diff` 索引更新。
   - 多仓库搜索使用 `futures::future::join_all` 并行执行。
3. **单写者强一致事务与 MR 护栏（`domain.rs` + `store.rs` + `validator.rs`）**：
   - 写请求受 `tokio::sync::Mutex` + 进程级文件锁 `fs2` 串行保护，提交前执行原生 Rust `check_repo` 全仓结构校验，失败自动回滚工作区。
   - 命中敏感凭据正则或推送 rebase 冲突时，自动切分支 `agent/<agent>/<slug>-<ts>` 推送并调用 GitLab API 创建 Merge Request，绝不直接写入 `main`。

---

## 四、客户端薄插件架构（`plugins/`）

- **零本地状态 & 零凭据复制**：插件脚本 `meridian_hook.py` 直接读取客户端现有 `mcp_config.json` / `.claude.json` 中的 `kb` 连接信息。
- **Fail-Open 设计**：Hook 硬超时 `1.5s`、默认绕过系统代理；服务离线或空项目时静默返回 `{}`，绝不阻塞或打断会话。
- **按需技能（Progressive Skills）**：`kb-record` 与 `kb-handoff` 仅在明确触发沉淀、蒸馏或跨 Agent 交接时才展开完整 SOP，平时几乎零系统提示词开销。
