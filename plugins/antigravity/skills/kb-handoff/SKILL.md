---
name: kb-handoff
description: 跨 Agent（Antigravity / Codex / Claude Code）项目接力与上下文对齐协议。当用户说“接手刚才另一个 Agent 的工作”“同步这个项目的最新进展”“跨 Agent 交接”时使用。
---

# 跨 Agent 项目接力（kb-handoff）

在 Antigravity、Codex、Claude Code 之间以极低 Token 成本无缝接续同一项目的工作现场。

## 接手阶段（拉取增量）

1. **一键拉简报**：若 `SessionStart` 尚未注入或需查看最新增量，调 `kb_brief(workspace="<当前目录名>", since="<可选YYYY-MM-DD>")`，1 次调用获取该项目所有 `events` 的 L0 摘要、活跃 Todo 与跨 Agent 最近改动。
2. **按需定向展开**：严禁无脑整篇 `kb_read` 全文。按 `kb_brief` 给出的路径和行号，只用：
   - `kb_read(ids=[...], view="tail", tail_n=2)` 批量拉最新进展；或
   - `kb_read(id_or_path="...", view="section", sections=["<关键词>"])` 精准取命中章节。
3. **一句话对齐**：向用户确认「已承接 `<agent>` 在 `<date>` 留下的最新状态与待办」，再继续开发。

## 交出阶段（留存交接锚点）

当一阶段工作告一段落、准备切到另一个 Agent 继续时，征得用户同意后调用 `kb_upsert_event`（`mode="append"` + `journal_note`）写清：
- 已完成的改动与关键文件路径；
- 验证结果（通过/失败/未跑）；
- 留给下一个 Agent 的明确下一步与避坑约束。
