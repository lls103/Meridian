## 共享个人知识库（Meridian / kb MCP）

- 涉及个人背景、长期偏好、历史决策、项目进展、待办或跨会话记忆时，优先调用 `kb` MCP 核对原文：启动项目或跨 Agent 接力优先调 `kb_brief(workspace)` 获取极简 L0/L1 简报；精确查证用 `kb_search`（支持多词及 `workspace`/`agent` 过滤）；读长文档优先用 `kb_read` 的 `view="outline"|"tail"|"section"` 或 `ids` 批量读取以节省 Token。
- 经授权调用 `kb_upsert_event`（最终记录）或 `kb_append_journal`（执行过程）时，**始终传入当前工作区目录名作为 `workspace` 参数**，并按需通过 `sources` / `source_refs` 标明数据来源（Agent 身份由服务端自动归因）；需同时落结论与日志时可直接给 `kb_upsert_event` 传 `journal_note` 单次提交合写；更新已有记录默认用 `mode="append"` 安全追加，整篇重整才先 `kb_read` 再用 `mode="replace"` + `expected_revision`。
- 每次写入后告知写入路径与结果（若返回 `mr_created` 则给出 MR 链接请用户确认）。
