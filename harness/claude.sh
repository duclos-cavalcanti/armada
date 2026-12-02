#!/usr/bin/env bash
# claude.sh — a Claude session at the repo root, with the Excalidraw+ MCP server when its key is at
# hand: $EXCALIDRAW_API_KEY, else the macOS Keychain (read into this process only, never your shell).
# Never a cog's: not a .mcp.json, which Claude Code reads from every parent folder, so each cog
# under projects/ would open on its approval prompt.
#
#   harness/claude.sh [claude args…]                          e.g. --agent shipwright
#   AWS_PROFILE=<profile> harness/claude.sh --bedrock [claude args…]
#
# --bedrock runs it on Amazon Bedrock: the region comes from the AWS profile.
set -euo pipefail

main() {
    local mcp
    local key="${EXCALIDRAW_API_KEY:-}"
    if [[ "${1:-}" == --bedrock ]]; then
        shift
        export CLAUDE_CODE_USE_BEDROCK=1
    fi
    cd "$(dirname "$0")/.."
    if [[ -z $key ]] && command -v security >/dev/null; then
        key="$(security find-generic-password -a "$USER" -s EXCALIDRAW_API_KEY -w 2>/dev/null || true)"
    fi
    if [[ -n $key ]]; then
        # shellcheck disable=SC2016 # expanded by Claude Code, so the key stays out of argv
        mcp='{"mcpServers":{"excalidraw":{"type":"http","url":"https://api.excalidraw.com/api/v1/mcp","headers":{"Authorization":"Bearer ${EXCALIDRAW_API_KEY}"}}}}'
        EXCALIDRAW_API_KEY="$key" exec claude --mcp-config="$mcp" "$@"
    fi
    exec claude "$@"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi
