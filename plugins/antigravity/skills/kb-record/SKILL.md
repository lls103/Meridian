---
name: kb-record
description: 将当前对话的核心决策、根因修复与项目进展以低 Token 规范沉淀到共享知识库（kb MCP），支持查重、脱敏、单事务合写（event + journal_note）与长文档蒸馏。当用户说“把这次对话记到知识库”“沉淀记忆”“整理/蒸馏知识库记录”时使用。
---

# 知识库沉淀与蒸馏（kb-record）

将高价值结论与执行过程写入共享 GitLab 知识库（`kb-mcp-rs`），避免原始对话流水污染上下文。

## 一、标准沉淀流程（4 步）

1. **查重定位**：先调用 `kb_brief(workspace="<当前工作区目录名>")` 或 `kb_search(query="...", workspace="<当前工作区目录名>")`，确认是追加到已有 `events/<id>.md` 还是新建记录。
2. **结构化提炼与脱敏**：
   - **保留**：最终架构/方案决策、问题根因与修法、关键路径/服务配置、明确要求跟踪的待办、数据来源（URL / 文件路径 / Commit）。
   - **过滤**：寒暄、试错中间输出、冗长日志、**任何明文密码/Token/私钥/身份证号**。
   - 提炼一句 ≤120 字的 L0 `summary`。
3. **单事务合写**：调用 `kb_upsert_event`：
   - 必传 `workspace`（当前项目目录名）与 `indexes`（从已有主题选，如 `infra`、`projects`、`research`）；
   - 更新已有记录默认 `mode="append"`；
   - 如需同步记录当天执行过程，直接传 `journal_note` 在**同一次 Git Commit** 内合写 `events/` 与 `journal/`；
   - 仅在用户明确要求跟踪事项时设置 `status`。
4. **回报结果**：向用户列出写入的 `path`、`journal_path`、commit 短哈希；若返回 `status="mr_created"`，给出 `mr_url` 与原因请用户确认。

## 二、长文档蒸馏流程（防止上下文膨胀）

当 `kb_read(..., view="outline")` 显示某篇 `events/<id>.md` 超过 **8 个追加小节** 或 **`total_chars > 8000`** 时，经用户确认可执行蒸馏：
1. 先调 `kb_read(id_or_path="<id>", view="full")` 获取全文与最新 `revision`；
2. 将零散的历史追加合并为清晰结构：顶部写「当前有效结论与基线状态」，淘汰已被推翻的过时结论（历史演进已安全保存在 Git 历史中）；
3. 用 `kb_upsert_event(..., mode="replace", expected_revision="<rev>")` 原地更新并保留完整 `sources`、`workspaces`、`contributors`；
4. 运行 `kb_check` 确认 `finding_count == 0`。
