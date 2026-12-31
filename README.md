<p align="center">
  <img src="assets/logo.svg" width="96" height="96" alt="Meridian Logo" />
</p>

<h1 align="center">Meridian（经纬枢）</h1>

> **跨 Agent 共享记忆与知识库中枢**：本项目基于并衍生优化自 [EricFeng9/whoami](https://github.com/EricFeng9/whoami) 的 Git + Markdown 知识库理念，以私有 GitLab / Git 仓库为单一事实源，采用纯 Rust 高性能 MCP 网关 + 客户端薄插件自动预热架构，打通 **Antigravity、Claude Code、Codex CLI** 之间的项目上下文、架构决策与工作交接。

---

## 核心特性

- **单一事实源，人类完全可审计**：全部记忆以纯 Markdown + YAML Frontmatter 托管在你的私有 GitLab / Git 仓库，支持 `git diff` / `git blame` / GitLab CI 校验，拒绝黑盒云库锁定。
- **极致性能 Rust 内核（`server/`）**：单可执行文件仅 `~8–9.5 MB`（内嵌 SQLite + FTS5 + `rustls`，零外部运行依赖），常驻内存 `~23 MB`。
  - **真正读写分离 + SWR**：读路径完全脱离写锁，走 SQLite WAL 持久只读连接池；TTL 过期先零阻塞返回本地热索引再后台异步刷新。
  - **实测基准**（128 篇多节文档 Release 模式）：20 并发 HTTP MCP 读均值 **`0.14 ms/req`**，多词按节检索 **`0.22 ms`**，工作区简报 **`0.26 ms`**，全仓结构校验 **`5.39 ms`**。
- **低 Token 渐进披露（L0 / L1 / L2）**：
  - `kb_brief(workspace)`：1 次调用返回某项目全部记录的 L0 摘要、活跃待办与跨 Agent 最近动态（仅 ~300–600 Token）。
  - `kb_search`：多词中文/英文按 `##` 小节建索引（BM25 + 时效加权），命中直达具体小节标题与行号，默认紧凑输出省 40%+ Token。
  - `kb_read`：支持 `view="outline" | "tail" | "section" | "full"` 与 `ids` 批量读取，告别整篇盲吞。
  - 单事务合写：`kb_upsert_event(..., journal_note=...)` 一次 Commit 同步落盘最终结论与当天执行日志。
- **安全与多 Agent 协作护栏**：
  - 按 Agent 独立 Bearer Token 自动归因（Git Author + Frontmatter `created_by` / `updated_by` / `contributors` + 自动汇集到 `indexes/workspaces/<workspace>.md`）。
  - 默认 `mode="append"` 安全追加；整篇重写 `mode="replace"` 强制 `expected_revision` 乐观锁防覆盖。
  - 内置敏感凭据扫描（私钥、`glpat-`/`ghp_`/`sk-`/`AKIA`、密码赋值、身份证号）与并发冲突兜底：**自动切换分支并创建 GitLab MR**，绝不污染 `main`。
- **客户端薄插件自动预热（`plugins/`）**：
  - **Antigravity** 与 **Claude Code** 插件提供 `SessionStart` 自动预热 Hook（≤1.5s 硬超时、空项目或离线静默降级、绕过本地代理）以及按需加载的 `kb-record` / `kb-handoff` 技能。

---

## 整体架构

```mermaid
flowchart LR
  subgraph Clients["本地桌面 / CLI 智能体"]
    AG["Antigravity\n(MCP + Meridian Plugin)"]
    CC["Claude Code\n(MCP + Meridian Plugin)"]
    CDX["Codex CLI\n(MCP + AGENTS.md)"]
  end

  subgraph Server["Meridian Server (Rust · Axum + Tokio)"]
    AUTH["Bearer Auth\n多 Agent 身份归因"]
    READ["零锁读路径\nSQLite WAL 连接池 + FTS5 按节索引 + SWR"]
    WRITE["单写者事务\n校验 + Commit/Push + 敏感/冲突转 MR"]
  end

  subgraph Git["私有 GitLab / Git 仓库"]
    REPO["documents/ · journal/ · events/ · indexes/"]
    CI["GitLab CI Runner\ncheck_indexes.py"]
  end

  AG & CC & CDX -- "Streamable HTTP /mcp\n(LAN / Tailscale)" --> AUTH
  AUTH --> READ
  AUTH --> WRITE
  WRITE -- "Atomic Push / Auto MR" --> REPO
  REPO -. "SWR / Webhook" .-> READ
  REPO --> CI
```

更多架构细节见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

---

## 5 分钟快速上手

### 第一步：初始化你的知识库 Git 仓库

在你的私有 GitLab（或任意 Git 服务）创建一个私有仓库（例如 `agent-memory/personal`），用本仓库提供的 `kb-template/` 完成初始化：

```bash
git clone https://github.com/lls103/Meridian.git
cd Meridian

# 将模板初始化并推送到你自己的知识库仓库
mkdir -p /tmp/my-kb && cp -R kb-template/. /tmp/my-kb/
cd /tmp/my-kb
git init -b main
git add -A && git commit -m "chore(kb): initialize meridian knowledge base"
git remote add origin http://<YOUR_GITLAB_HOST>/<GROUP>/personal.git
git push -u origin main
```

---

### 第二步：部署 Meridian 服务端（三选一）

#### 方式 A：直接下载预编译单二进制（最快，免装 Rust）

前往 [GitHub Releases](https://github.com/lls103/Meridian/releases) 下载对应平台的 `meridian-server-linux-x86_64.tar.gz` 或 `meridian-server-macos-arm64.tar.gz`，解压后配置 `repos.yaml` 与 `.env` 即可直接运行：

```bash
tar -xzf meridian-server-linux-x86_64.tar.gz && cd meridian-server-linux-x86_64
cp repos.example.yaml repos.yaml && cp .env.example .env && chmod 600 .env
# 编辑 repos.yaml 与 .env 后启动
set -a && source .env && set +a
./meridian-server --config ./repos.yaml --transport http
```

#### 方式 B：Linux / macOS 源码一键编译（内存仅 ~23 MB）

```bash
cd Meridian
./deploy/install-server.sh
```

脚本会自动编译 Rust Release 二进制，并生成 `server/repos.yaml` 与 `server/.env`（自动生成 3 个高强度随机 Agent Token）。按提示填入你的 GitLab 仓库地址与 `KB_GITLAB_TOKEN_PERSONAL`（权限：`api` + `write_repository`），即可启动：

```bash
set -a && source server/.env && set +a
./server/target/release/kb-mcp-rs --config ./server/repos.yaml --transport http
```

如需作为常驻系统服务，参考 [deploy/meridian.service](deploy/meridian.service) 和完整指南 [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md)。

#### 方式 C：Docker Compose 一键部署

```bash
cp server/repos.example.yaml server/repos.yaml
cp server/.env.example server/.env
# 编辑 server/repos.yaml 与 server/.env 填入 GitLab 地址与 Token
docker compose -f deploy/docker-compose.yml up -d --build
```

验证服务健康：

```bash
curl -sS --noproxy '*' http://<SERVER_HOST>:8765/health
# {"default_repo":"personal","engine":"rust","repos":["personal"],"status":"ok","version":"0.1.0"}
```

---

### 第三步：安装客户端（Antigravity / Claude Code / Codex）

为每个客户端使用 `server/.env` 中对应的独立 Bearer Token，一键执行：

```bash
# 安装 Antigravity（MCP + Meridian 插件 + always_on 规则）
./scripts/install-client.sh --antigravity \
  --url http://<SERVER_HOST>:8765/mcp \
  --token <KB_AGENT_TOKEN_ANTIGRAVITY>

# 安装 Claude Code（MCP + Meridian 插件 + CLAUDE.md 规则）
./scripts/install-client.sh --claude \
  --url http://<SERVER_HOST>:8765/mcp \
  --token <KB_AGENT_TOKEN_CLAUDE_CODE>

# 配置 Codex CLI（MCP + AGENTS.md 规则）
./scripts/install-client.sh --codex \
  --url http://<SERVER_HOST>:8765/mcp \
  --token <KB_AGENT_TOKEN_CODEX>
```

#### Claude Code 也可以直接从 GitHub Marketplace 安装插件

如果你已配好 `kb` MCP，可一行命令直接从 GitHub 装插件：

```bash
claude plugin marketplace add https://github.com/lls103/Meridian.git
claude plugin install meridian@meridian --scope user
```

---

## 日常使用指南

### 1. 自动预热（零手动操作）

在 **Antigravity** 或 **Claude Code** 中打开任意已沉淀过记录的项目目录时，Meridian 的 `SessionStart` Hook 会在 `~50 ms` 内自动调用 `kb_brief(workspace)`，把该项目最新的 L0 摘要、活跃待办和跨 Agent 动态静默注入上下文；无记录的新项目则自动跳过（零噪音）。

### 2. 常用自然语言指令

| 场景 | 你可以这样说 | 实际触发的能力 |
| :--- | :--- | :--- |
| **跨 Agent 接力** | “拉取这个项目的最新知识库简报，接手刚才 Codex 的工作” | `kb_brief(workspace)` → 按需 `kb_read(view="tail")` |
| **精准查历史决策** | “查一下之前关于 RBAC 权限校验的结论” | `kb_search("RBAC 权限")` → 命中具体小节与行号 |
| **沉淀本次对话** | “把今天排查的根因和结论记到知识库” | 触发 `kb-record` 技能：查重 → 脱敏 → `kb_upsert_event(..., journal_note=...)` 单次提交合写 |
| **长文档蒸馏** | “整理蒸馏一下这个项目的知识库档案” | `kb_read(view="outline")` → 合并有效结论 → `mode="replace"` + `expected_revision` |
| **仓库健康检查** | “检查知识库索引有没有坏链或格式问题” | `kb_check`（毫秒级全仓结构校验） |

### 3. 暴露的 8 个 MCP 工具一览

| 工具名 | 作用 | 核心亮点 |
| :--- | :--- | :--- |
| `kb_brief` | 工作区一键启动/接力简报 | 1 次调用返回 L0 摘要 + 活跃 Todo + 跨 Agent 动态 |
| `kb_search` | 多词按节全文与元数据检索 | 支持 `workspace`/`agent`/`topic`/`status` 过滤，BM25 + 时效排序 |
| `kb_read` | 渐进式 & 批量读取 | 支持 `view="outline"\|"tail"\|"section"\|"full"` 与 `ids` 批量读 |
| `kb_overview` | 全局目录概览 | 紧凑返回主题、工作区、待办与最近提交 |
| `kb_upsert_event` | 新建/更新最终记录 | 默认 `mode="append"` 安全追加；支持 `summary` + `journal_note` 单事务合写 |
| `kb_append_journal` | 追加每日执行过程 | 自动标 `HH:MM · <agent> @ <workspace>` 并同步工作区索引 |
| `kb_manage_topic` | 创建/更新主题分类 | 自动维护多级主题树与 `INDEX.md` 双向登记 |
| `kb_check` | 全仓只读结构校验 | 核查 Frontmatter、双向引用、主题无环、Todo/Done 互斥 |

---

## 仓库目录结构

```text
Meridian/
├── .claude-plugin/marketplace.json   # Claude Code 插件市场声明
├── server/                           # Rust 高性能 MCP 网关 (Axum + Tokio + Rusqlite FTS5)
├── kb-template/                      # 知识库仓库初始化模板（含 GitLab CI 校验器）
├── plugins/
│   ├── antigravity/                  # Antigravity 自包含插件（Hook + 2 Skills）
│   ├── claude-code/                  # Claude Code 自包含插件（Hooks + 2 Skills）
│   └── codex/                        # Codex CLI 精简规则片段
├── deploy/                           # Systemd、Dockerfile、Docker Compose、服务端一键脚本
├── scripts/install-client.sh         # 三端一键客户端安装脚本
└── docs/                             # 架构设计与详细部署运维文档
```

---

## 环境变量说明（客户端 Hook 可选）

`meridian_hook.py` 默认自动读取客户端已有 `kb` MCP 配置，零重复配置；也支持通过环境变量自定义：

- `MERIDIAN_MCP_NAME`：MCP server 名称（默认 `kb`）
- `MERIDIAN_MCP_URL` / `MERIDIAN_MCP_TOKEN`：手动指定端点与 Token（覆盖配置文件）
- `MERIDIAN_MAX_BRIEF_CHARS`：自动注入简报字符上限（默认 `1200`）
- `MERIDIAN_HTTP_TIMEOUT`：Hook 请求超时秒数（默认 `1.5`）
- `MERIDIAN_USE_PROXY`：设为 `1` 时跟随系统 HTTP 代理（默认绕过本地代理直连局域网 / Tailscale）

## 致谢与渊源（Acknowledgments）

本项目的设计思想**基于并衍生优化自 [`EricFeng9/whoami`](https://github.com/EricFeng9/whoami)**（其提出的纯 Markdown + Git 单一事实源、扁平 `events/`、双向 `indexes/` 与 `todo`/`done` 互斥校验等范式极具启发）。在此基础上，Meridian 面向多智能体协同与低 Token 高性能场景进行了独立重写与架构演进：

- **从单机规则驱动 → 私有 GitLab + 纯 Rust MCP 网关**：多端（Antigravity / Claude Code / Codex）共享同一份服务端与索引，客户端零私钥落盘。
- **多 Agent 归因与工作区自动汇集**：引入独立 Bearer Token 身份归因、`indexes/workspaces/<workspace>.md` 自动汇集与 `mode="append"` / `expected_revision` 并发护栏。
- **性能与 Token 效率升级**：内置 SQLite WAL 零锁读池 + SWR 后台刷新、按 `##` 小节多词 FTS5 + BM25 排序、L0/L1/L2 渐进读取、`kb_brief` 一键简报与客户端 `SessionStart` 自动预热薄插件。
- **独立实现声明**：本仓库所有服务端、校验器、脚本与文档代码均为从零独立编写实现，未直接拷贝上游代码，以 MIT 协议开源。

## License

[MIT](LICENSE)
