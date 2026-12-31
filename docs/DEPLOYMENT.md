# Meridian 完整部署与运维指南

本文档覆盖从零搭建私有 GitLab 知识库、部署 Rust 服务端、配置 GitLab CI Runner 到三端客户端接入与排障的完整步骤。

---

## 一、GitLab 仓库与 Token 准备

1. **创建群组与私有仓库**：
   - 在你的私有 GitLab 新建群组（如 `agent-memory`）与私有项目 `personal`。
2. **创建访问令牌（Access Token）**：
   - 推荐在群组或项目设置 → **Access Tokens** 创建 Token，权限勾选：
     - Role：**Owner** 或 **Maintainer**（需有权限向受保护的 `main` 分支推送初始与日常提交）
     - Scopes：`api`、`write_repository`
   - 妥善记录生成的 `glpat-...` 令牌，仅配置在服务端 `server/.env`（`chmod 600`），**切勿分发到客户端机器**。
3. **推送初始化模板**：
   ```bash
   mkdir -p /tmp/my-kb && cp -R kb-template/. /tmp/my-kb/
   cd /tmp/my-kb
   git init -b main
   git add -A && git commit -m "chore(kb): initialize knowledge base"
   git remote add origin http://<YOUR_GITLAB_HOST>/<GROUP>/personal.git
   git push -u origin main
   ```

---

## 二、服务端部署（Ubuntu / Linux 示例）

### 方式 1：Systemd 裸机部署（推荐）

```bash
sudo mkdir -p /opt/apps/meridian && sudo chown -R "$USER:$USER" /opt/apps/meridian
git clone https://github.com/lls103/Meridian.git /opt/apps/meridian
cd /opt/apps/meridian
./deploy/install-server.sh
```

> **国内网络加速提示**：如果服务器下载 Rust 工具链或 crates.io 较慢，可提前设置镜像变量：
> ```bash
> export RUSTUP_DIST_SERVER="https://rsproxy.cn"
> export RUSTUP_UPDATE_ROOT="https://rsproxy.cn/rustup"
> ```

编辑配置与凭据：
- `/opt/apps/meridian/server/repos.yaml`：确认 `git_url`、`gitlab_api_base`、`gitlab_project_path`（与 GitLab 同机部署建议填 `http://127.0.0.1/...`，省去外网绕行）。
- `/opt/apps/meridian/server/.env`：填入 `KB_GITLAB_TOKEN_PERSONAL`，并记下自动生成的 `KB_AGENT_TOKEN_*`。

安装并启动 Systemd 服务：

```bash
sudo cp /opt/apps/meridian/deploy/meridian.service /etc/systemd/system/meridian.service
# 按实际用户名与路径检查 User / WorkingDirectory / ExecStart
sudo systemctl daemon-reload
sudo systemctl enable --now meridian
sudo systemctl status meridian
```

### 方式 2：Docker Compose 部署

```bash
cp server/repos.example.yaml server/repos.yaml
cp server/.env.example server/.env
# 编辑 repos.yaml 与 .env
docker compose -f deploy/docker-compose.yml up -d --build
docker compose -f deploy/docker-compose.yml logs -f
```

---

## 三、可选：配置 GitLab CI Runner 自动校验

`kb-template/.gitlab-ci.yml` 内置了 `check_kb` 流水线作业，每次推 `main` 或提 MR 时自动运行零依赖脚本 `tools/check_indexes.py` 校验仓库结构。

在 GitLab 群组或项目设置 → **CI/CD → Runners** 注册一个 Shell 或 Docker Runner（具备 Python 3 即可）后，所有 MR 与主干提交将自动获得绿勾校验。

---

## 四、可选：启用 GitLab Webhook 零轮询即时刷新

默认情况下，Meridian 通过 MCP 写入的改动会**毫秒级立即更新 SQLite 索引**；人工在 GitLab 网页直接编辑的改动则通过 `sync_ttl_seconds`（默认 30 秒）的 SWR 后台刷新自动同步。

如果希望人工编辑也立即生效：
1. 在 GitLab 管理员设置 → **Settings → Network → Outbound requests** 勾选允许本地网络 Webhook（仅当同机部署时）。
2. 在知识库项目 → **Settings → Webhooks** 添加：
   - URL：`http://127.0.0.1:8765/webhook/gitlab`
   - Secret token：与 `server/.env` 中 `KB_WEBHOOK_SECRET` 一致
   - Trigger：勾选 `Push events`

---

## 五、三端客户端接入

在你的开发机上克隆仓库并按需执行一键安装脚本：

```bash
git clone https://github.com/lls103/Meridian.git
cd Meridian

# Antigravity
./scripts/install-client.sh --antigravity --url http://<SERVER_HOST>:8765/mcp --token <AG_TOKEN>

# Claude Code
./scripts/install-client.sh --claude --url http://<SERVER_HOST>:8765/mcp --token <CC_TOKEN>

# Codex CLI
./scripts/install-client.sh --codex --url http://<SERVER_HOST>:8765/mcp --token <CDX_TOKEN>
```

---

## 六、常见排障

1. **本机开了代理导致连不上局域网 / Tailscale 地址**：
   - `meridian_hook.py` 默认绕过系统 HTTP 代理直连。
   - 若客户端或 `curl` 连不上 `100.x.y.z:8765`，请在系统代理规则或 `NO_PROXY` 中放行 `100.64.0.0/10` 与局域网网段 `192.168.0.0/16`。
2. **`401 Unauthorized`**：
   - 检查客户端 `Authorization: Bearer <TOKEN>` 是否与服务端 `.env` 中 `KB_AGENT_TOKEN_<NAME>` 一致，且该 Agent 名称在 `repos.yaml` 的 `agents:` 映射中已授权。
3. **写操作返回 `status: "mr_created"`**：
   - 说明命中了敏感凭据规则（`mr_reasons: ["sensitive:..."]`）或并发推送冲突。打开返回的 `mr_url` 在 GitLab 中审核脱敏后再合并。
4. **重建本地 SQLite 派生索引**：
   - SQLite 文件位于 `server/data/index/*.db`，属于完全可再生的派生缓存，删除后重启服务会自动从 Git 仓库毫秒级重建。
