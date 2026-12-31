#!/usr/bin/env bash
# Meridian Server one-command setup script (Linux / macOS)
# Builds the Rust release binary and scaffolds .env & repos.yaml if missing.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
SERVER_DIR="$REPO_ROOT/server"

echo "==> [Meridian] Checking prerequisites..."
command -v git >/dev/null 2>&1 || { echo "Error: git is required."; exit 1; }

if ! command -v cargo >/dev/null 2>&1; then
  echo "cargo not found. Installing rustup (minimal profile)..."
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
  # shellcheck disable=SC1091
  source "$HOME/.cargo/env"
fi

echo "==> [Meridian] Building Rust release binary..."
cd "$SERVER_DIR"
cargo build --release

if [ ! -f "$SERVER_DIR/repos.yaml" ]; then
  cp "$SERVER_DIR/repos.example.yaml" "$SERVER_DIR/repos.yaml"
  echo "==> Created $SERVER_DIR/repos.yaml (edit git_url & gitlab_project_path before starting)"
fi

if [ ! -f "$SERVER_DIR/.env" ]; then
  gen_tok() {
    if command -v openssl >/dev/null 2>&1; then
      openssl rand -hex 24
    else
      python3 -c 'import secrets; print(secrets.token_hex(24))'
    fi
  }
  AG_TOK="$(gen_tok)"
  CDX_TOK="$(gen_tok)"
  CC_TOK="$(gen_tok)"
  WH_SEC="$(gen_tok)"
  cat > "$SERVER_DIR/.env" <<EOF
KB_HOST=0.0.0.0
KB_PORT=8765
KB_SYNC_TTL_SECONDS=30
RUST_LOG=info

# Replace with your GitLab Access Token (scope: api + write_repository)
KB_GITLAB_TOKEN_PERSONAL=glpat-REPLACE_WITH_YOUR_GITLAB_TOKEN

# Auto-generated independent Bearer tokens per agent
KB_AGENT_TOKEN_ANTIGRAVITY=$AG_TOK
KB_AGENT_TOKEN_CODEX=$CDX_TOK
KB_AGENT_TOKEN_CLAUDE_CODE=$CC_TOK
KB_WEBHOOK_SECRET=$WH_SEC
EOF
  chmod 600 "$SERVER_DIR/.env"
  echo "==> Created $SERVER_DIR/.env (chmod 600) with random agent tokens."
fi

echo ""
echo "Done! Binary: $SERVER_DIR/target/release/kb-mcp-rs"
echo "Next steps:"
echo "  1. Edit $SERVER_DIR/repos.yaml and set KB_GITLAB_TOKEN_PERSONAL in $SERVER_DIR/.env"
echo "  2. Test run: set -a && source $SERVER_DIR/.env && set +a && $SERVER_DIR/target/release/kb-mcp-rs --config $SERVER_DIR/repos.yaml --transport http"
echo "  3. Or install systemd unit from $REPO_ROOT/deploy/meridian.service"
