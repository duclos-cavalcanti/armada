#!/usr/bin/env bash
# claude.sh — a Claude session at the repo root, with mcp.json's MCP servers when the Keychain
# holds their key (read into this process only, never your shell).
#
#   harness/claude.sh [claude args…]                          e.g. --agent shipwright
#   AWS_PROFILE=<profile> harness/claude.sh --bedrock [claude args…]
#
# --bedrock runs it on Amazon Bedrock: the region comes from the AWS profile.
set -euo pipefail

main() {
    local key
    if [[ "${1:-}" == --bedrock ]]; then
        shift
        export CLAUDE_CODE_USE_BEDROCK=1
    fi
    cd "$(dirname "$0")/.."
    if command -v security >/dev/null && key="$(security find-generic-password -a "$USER" -s EXCALIDRAW_API_KEY -w 2>/dev/null)"; then
        EXCALIDRAW_API_KEY="$key" exec claude --mcp-config harness/mcp.json "$@"
    fi
    exec claude "$@"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi
