#!/usr/bin/env bash
# claude_with_bedrock.sh — a Claude session at the repo root on Bedrock, with harness/mcp.json's MCP
# servers (through claude_with_excalidraw.sh) where the Keychain holds their key.
#
#   harness/claude_with_bedrock.sh [claude args…]                       e.g. --agent shipwright
#   AWS_PROFILE=your-aws-profile harness/claude_with_bedrock.sh        on the host
#
# AWS_PROFILE, AWS_REGION, ANTHROPIC_MODEL and ANTHROPIC_SMALL_FAST_MODEL keep any value already set.
# Without a Keychain (`security`, macOS only) the session runs without the MCP servers.
set -euo pipefail

main() {
    local repo
    repo="$(cd "$(dirname "$0")/.." && pwd)"
    export CLAUDE_CODE_USE_BEDROCK=1
    export AWS_PROFILE="${AWS_PROFILE:-your-aws-profile}"
    export AWS_REGION="${AWS_REGION:-us-west-2}"
    export ANTHROPIC_MODEL="${ANTHROPIC_MODEL:-us.anthropic.claude-opus-5-5}"
    export ANTHROPIC_SMALL_FAST_MODEL="${ANTHROPIC_SMALL_FAST_MODEL:-us.anthropic.claude-sonnet-5}"
    if command -v security >/dev/null; then
        exec "$repo/harness/claude_with_excalidraw.sh" "$@"
    fi
    echo "no Keychain here: running without harness/mcp.json's MCP servers" >&2
    cd "$repo"
    exec claude "$@"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi
