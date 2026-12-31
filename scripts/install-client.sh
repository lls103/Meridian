#!/usr/bin/env bash
# Meridian one-command client installer for Antigravity, Claude Code, and Codex CLI.
# Usage:
#   ./scripts/install-client.sh --antigravity --url http://<HOST>:8765/mcp --token <TOKEN>
#   ./scripts/install-client.sh --claude      --url http://<HOST>:8765/mcp --token <TOKEN>
#   ./scripts/install-client.sh --codex       --url http://<HOST>:8765/mcp --token <TOKEN>
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

TARGET_AGY=0
TARGET_CLAUDE=0
TARGET_CODEX=0
MCP_URL=""
MCP_TOKEN=""
MCP_NAME="kb"
SKIP_HEALTH=0

usage() {
  cat <<'EOF'
Meridian Client Installer (Antigravity / Claude Code / Codex CLI)

Options:
  --antigravity          Install Antigravity plugin + MCP config + always-on rule
  --claude               Install Claude Code plugin + user MCP config + CLAUDE.md rule
  --codex                Configure Codex CLI MCP + AGENTS.md rule
  --url <URL>            Meridian MCP endpoint (e.g. http://100.x.y.z:8765/mcp)
  --token <TOKEN>        Agent Bearer token (without 'Bearer ' prefix)
  --name <NAME>          MCP server name (default: kb)
  --skip-health-check    Skip connectivity check
  -h, --help             Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --antigravity) TARGET_AGY=1; shift ;;
    --claude) TARGET_CLAUDE=1; shift ;;
    --codex) TARGET_CODEX=1; shift ;;
    --url) MCP_URL="${2:-}"; shift 2 ;;
    --token) MCP_TOKEN="${2:-}"; shift 2 ;;
    --name) MCP_NAME="${2:-kb}"; shift 2 ;;
    --skip-health-check) SKIP_HEALTH=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1"; usage; exit 1 ;;
  esac
done

if [ "$TARGET_AGY$TARGET_CLAUDE$TARGET_CODEX" = "000" ]; then
  echo "Error: specify at least one target (--antigravity, --claude, or --codex)."
  usage
  exit 1
fi

if [ -z "$MCP_URL" ] || [ -z "$MCP_TOKEN" ]; then
  echo "Error: --url and --token are required."
  usage
  exit 1
fi

command -v python3 >/dev/null 2>&1 || { echo "Error: python3 is required."; exit 1; }

if [ "$SKIP_HEALTH" -eq 0 ]; then
  HEALTH_URL="${MCP_URL%/mcp}/health"
  echo "==> Checking Meridian server health at $HEALTH_URL ..."
  if ! curl -fsS --noproxy '*' --max-time 3 "$HEALTH_URL" >/dev/null; then
    echo "Warning: Could not reach $HEALTH_URL (continuing installation; verify network/Tailscale later)."
  else
    echo "    Server is healthy."
  fi
fi

RULE_SNIPPET="$(cat "$REPO_ROOT/plugins/codex/AGENTS.snippet.md")"

install_antigravity() {
  echo "==> Installing Meridian for Antigravity..."
  local cfg_dir="$HOME/.gemini/config"
  local plugin_dst="$cfg_dir/plugins/meridian"
  mkdir -p "$cfg_dir/rules" "$cfg_dir/plugins"

  # 1. Copy self-contained Antigravity plugin
  rm -rf "$plugin_dst"
  cp -R "$REPO_ROOT/plugins/antigravity" "$plugin_dst"
  chmod +x "$plugin_dst/bin/meridian_hook.py"

  # 2. Merge MCP server entry into ~/.gemini/config/mcp_config.json safely
  python3 - "$cfg_dir/mcp_config.json" "$MCP_NAME" "$MCP_URL" "$MCP_TOKEN" <<'PY'
import json, sys
from pathlib import Path

path = Path(sys.argv[1])
name, url, tok = sys.argv[2], sys.argv[3], sys.argv[4]
data = json.loads(path.read_text("utf-8")) if path.is_file() else {}
servers = data.setdefault("mcpServers", {})
servers[name] = {
    "serverUrl": url,
    "headers": {"Authorization": f"Bearer {tok}"}
}
path.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
PY

  # 3. Install concise always-on rule
  cat > "$cfg_dir/rules/meridian-kb.md" <<EOF
---
trigger: always_on
---
$RULE_SNIPPET
EOF
  echo "    Installed Antigravity plugin at $plugin_dst and MCP '$MCP_NAME'."
}

install_claude() {
  echo "==> Installing Meridian for Claude Code..."
  local mp_dst="$HOME/.claude/local-plugins/meridian-marketplace"
  mkdir -p "$HOME/.claude/local-plugins"

  # 1. Copy self-contained marketplace + Claude Code plugin
  rm -rf "$mp_dst"
  mkdir -p "$mp_dst/.claude-plugin" "$mp_dst/plugins"
  cp "$REPO_ROOT/.claude-plugin/marketplace.json" "$mp_dst/.claude-plugin/marketplace.json"
  cp -R "$REPO_ROOT/plugins/claude-code" "$mp_dst/plugins/claude-code"
  chmod +x "$mp_dst/plugins/claude-code/bin/meridian_hook.py"

  # 2. Register HTTP MCP + Plugin via claude CLI if available
  if command -v claude >/dev/null 2>&1; then
    claude mcp remove "$MCP_NAME" -s user >/dev/null 2>&1 || true
    claude mcp add --transport http --scope user "$MCP_NAME" "$MCP_URL" \
      --header "Authorization: Bearer $MCP_TOKEN"
    claude plugin marketplace remove meridian >/dev/null 2>&1 || true
    claude plugin marketplace add "$mp_dst"
    claude plugin install meridian@meridian --scope user
  else
    echo "    Note: 'claude' CLI not found in PATH; plugin files staged at $mp_dst."
  fi

  # 3. Append rule section to ~/.claude/CLAUDE.md idempotently
  local claude_md="$HOME/.claude/CLAUDE.md"
  touch "$claude_md"
  if ! grep -q "共享个人知识库（Meridian / kb MCP）" "$claude_md"; then
    printf "\n%s\n" "$RULE_SNIPPET" >> "$claude_md"
  fi
  echo "    Installed Claude Code plugin 'meridian@meridian' and MCP '$MCP_NAME'."
}

install_codex() {
  echo "==> Installing Meridian for Codex CLI..."
  mkdir -p "$HOME/.codex"
  local cfg="$HOME/.codex/config.toml"
  touch "$cfg"

  if grep -q "^\[mcp_servers\.${MCP_NAME}\]" "$cfg"; then
    echo "    [mcp_servers.${MCP_NAME}] already exists in $cfg; skipping overwrite."
  else
    cat >> "$cfg" <<EOF

[mcp_servers.${MCP_NAME}]
url = "${MCP_URL}"
http_headers = { Authorization = "Bearer ${MCP_TOKEN}" }
EOF
  fi

  local agents_md="$HOME/.codex/AGENTS.md"
  touch "$agents_md"
  if ! grep -q "共享个人知识库（Meridian / kb MCP）" "$agents_md"; then
    printf "\n%s\n" "$RULE_SNIPPET" >> "$agents_md"
  fi
  echo "    Configured Codex CLI MCP '$MCP_NAME' and AGENTS.md."
}

[ "$TARGET_AGY" -eq 1 ] && install_antigravity
[ "$TARGET_CLAUDE" -eq 1 ] && install_claude
[ "$TARGET_CODEX" -eq 1 ] && install_codex

echo ""
echo "==> Meridian client setup finished!"
