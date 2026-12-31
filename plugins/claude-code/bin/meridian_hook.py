#!/usr/bin/env python3
"""Meridian lightweight SessionStart / PreCompact hook driver.

Supports both Antigravity and Claude Code hook contracts:
- Zero third-party dependencies (Python 3 stdlib only).
- Automatically reuses client MCP configuration (~/.gemini/config/mcp_config.json or ~/.claude.json),
  with optional env overrides: MERIDIAN_MCP_URL, MERIDIAN_MCP_TOKEN, MERIDIAN_MCP_NAME (default 'kb').
- Bypasses system HTTP proxies by default for direct LAN/Tailscale access (set MERIDIAN_USE_PROXY=1 to keep proxy).
- Strict timeout (1.5s default) and fail-open guarantee: never blocks or breaks session startup.
"""
from __future__ import annotations

import getpass
import json
import os
import sys
import urllib.request
from pathlib import Path
from typing import Any

MAX_BRIEF_CHARS = int(os.environ.get("MERIDIAN_MAX_BRIEF_CHARS", "1200"))
HTTP_TIMEOUT_S = float(os.environ.get("MERIDIAN_HTTP_TIMEOUT", "1.5"))
MCP_SERVER_NAME = os.environ.get("MERIDIAN_MCP_NAME", "kb").strip() or "kb"
SKIP_WORKSPACES = {
    "",
    "/",
    "~",
    "Users",
    "home",
    "root",
    "Desktop",
    "Downloads",
    "Documents",
    "tmp",
    getpass.getuser(),
}


def _read_stdin_json() -> dict[str, Any]:
    try:
        raw = sys.stdin.read()
        if not raw.strip():
            return {}
        data = json.loads(raw)
        return data if isinstance(data, dict) else {}
    except Exception:
        return {}


def _extract_workspace(payload: dict[str, Any]) -> str:
    candidates: list[str] = []
    ws_paths = payload.get("workspacePaths")
    if isinstance(ws_paths, list):
        for p in ws_paths:
            if isinstance(p, str) and p.strip():
                candidates.append(p.strip())
    for key in ("cwd", "project_dir"):
        val = payload.get(key)
        if isinstance(val, str) and val.strip():
            candidates.append(val.strip())

    home = str(Path.home().resolve())
    for raw in candidates:
        cleaned = raw.rstrip("/\\")
        if not cleaned or cleaned == home:
            continue
        name = Path(cleaned).name.strip()
        if name and name not in SKIP_WORKSPACES:
            return name
    return ""


def _load_mcp_endpoint(client: str) -> tuple[str, str]:
    env_url = os.environ.get("MERIDIAN_MCP_URL", "").strip()
    env_tok = os.environ.get("MERIDIAN_MCP_TOKEN", "").strip()
    if env_url and env_tok:
        auth = env_tok if env_tok.lower().startswith("bearer ") else f"Bearer {env_tok}"
        return env_url, auth

    try:
        if client == "claude":
            cfg_path = Path.home() / ".claude.json"
            data = json.loads(cfg_path.read_text(encoding="utf-8"))
            srv = (data.get("mcpServers") or {}).get(MCP_SERVER_NAME) or {}
            url = str(srv.get("url") or "").strip()
            auth = str((srv.get("headers") or {}).get("Authorization") or "").strip()
            return url, auth

        cfg_path = Path.home() / ".gemini" / "config" / "mcp_config.json"
        data = json.loads(cfg_path.read_text(encoding="utf-8"))
        srv = (data.get("mcpServers") or {}).get(MCP_SERVER_NAME) or {}
        url = str(srv.get("serverUrl") or srv.get("url") or "").strip()
        auth = str((srv.get("headers") or {}).get("Authorization") or "").strip()
        return url, auth
    except Exception:
        return "", ""


def _fetch_kb_brief(client: str, workspace: str) -> str:
    url, auth = _load_mcp_endpoint(client)
    if not url or not auth or not workspace:
        return ""

    body = json.dumps(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "kb_brief",
                "arguments": {
                    "workspace": workspace,
                    "max_chars": MAX_BRIEF_CHARS,
                    "format": "compact",
                },
            },
        }
    ).encode("utf-8")

    req = urllib.request.Request(
        url,
        data=body,
        headers={
            "Content-Type": "application/json",
            "Authorization": auth,
        },
        method="POST",
    )
    use_proxy = os.environ.get("MERIDIAN_USE_PROXY", "").strip() == "1"
    opener = urllib.request.build_opener() if use_proxy else urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=HTTP_TIMEOUT_S) as resp:
            if resp.status != 200:
                return ""
            data = json.loads(resp.read().decode("utf-8"))
    except Exception:
        return ""

    result = data.get("result") or {}
    if result.get("isError"):
        return ""
    content = result.get("content") or []
    if not content or not isinstance(content, list):
        return ""
    text = str((content[0] or {}).get("text") or "").strip()
    if not text:
        return ""

    if "## Events (0)" in text and "## Active Todos" not in text and "## Recent Cross-Agent Activity" not in text:
        return ""
    return text


def _emit(obj: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def main() -> int:
    mode = sys.argv[1] if len(sys.argv) > 1 else "agy-session-start"
    payload = _read_stdin_json()

    if mode == "agy-session-start":
        ws = _extract_workspace(payload)
        brief = _fetch_kb_brief("agy", ws)
        if not brief:
            _emit({})
            return 0
        msg = (
            f"[Meridian auto-brief for workspace '{ws}']\n"
            f"{brief}\n"
            "(Use kb_read with view='outline'|'tail'|'section' if deeper details are needed.)"
        )
        _emit({"injectSteps": [{"systemMessage": {"systemMessage": msg}}]})
        return 0

    if mode == "claude-session-start":
        ws = _extract_workspace(payload)
        brief = _fetch_kb_brief("claude", ws)
        if not brief:
            _emit({})
            return 0
        msg = (
            f"[Meridian auto-brief for workspace '{ws}']\n"
            f"{brief}\n"
            "(Use kb_read with view='outline'|'tail'|'section' if deeper details are needed.)"
        )
        _emit(
            {
                "hookSpecificOutput": {
                    "hookEventName": "SessionStart",
                    "additionalContext": msg,
                }
            }
        )
        return 0

    if mode == "claude-pre-compact":
        ws = _extract_workspace(payload)
        ws_hint = f" (workspace='{ws}')" if ws else ""
        _emit(
            {
                "systemMessage": (
                    f"[Meridian] 上下文即将压缩：若本轮产生了值得长期复用的架构决策、根因修复或阶段结论，"
                    f"可在压缩后或收尾时征得用户同意后调用 kb_upsert_event{ws_hint}（可附 journal_note 单次合写）沉淀至共享知识库。"
                )
            }
        )
        return 0

    _emit({})
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception:
        _emit({})
        raise SystemExit(0)
