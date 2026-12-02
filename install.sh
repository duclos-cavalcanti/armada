#!/usr/bin/env bash
#
# install.sh — install this kit into a harness provider's config tree (or tear it down).
#
# The repo ROOT is the source of truth: agents/ and skills/ live at the top level,
# harness-neutral, and are COPIED into whichever provider you name (claude default; pi,
# gpt, … → ~/.<harness>): an edit in the repo reaches the fleet only on the next install, the
# deploy. For the CLAUDE harness only, it additionally stows (links) the loose Claude config
# (.claude/*) into ~/.claude and writes its settings.json there, the deployment's profile
# (harness/profile.json) merged over the repo's. The fleet's state isn't installed: each
# project keeps its own, in projects/<name>/.fleet/ (fleetd creates it on first run).
#
# Usage:
#   ./install.sh                     install for the default harness (claude)
#   ./install.sh -H|--harness pi     install agents/ + skills/ for a named harness
#   ./install.sh --home <dir>        override the harness home dir
#   ./install.sh -u|--uninstall      uninstall — the mirror of install
#   ./install.sh --fleetc            build fleetc and put it on PATH (a claude install does this too)
#   ./install.sh -h|--help           this help
#
# LAYOUT (repo root = source of truth):
#   agents/<name>.md   → <harness-home>/agents/<name>.md  (copied, per file; the dir is shared
#                        with the operator's own agents)
#   skills/<name>/     → <harness-home>/skills/<name>/    (copied, per skill)
#   skills/local/<name>/ → the same: the operator's own skills
#   <harness-home>/.armada-manifest names every path copied: uninstall, and the next install,
#   remove exactly those. A path there that isn't the kit's is never replaced.
#   CLAUDE HARNESS ONLY, additionally:
#   .claude/*          → ~/.claude/   (loose config: CLAUDE.md, keybindings.json, scripts/;
#                        agent-memory/ + settings.local.json are never stowed —
#                        project-/machine-scoped)
#   .claude/settings.json + harness/profile.json → ~/.claude/settings.json (written)
#
# HARNESS RESOLUTION — <harness-home> defaults to ~/.<harness> (claude → ~/.claude).
# Override per-run with --home, or (claude) via $CLAUDE_HOME.
set -euo pipefail

# ---- Globals (set in main / resolve_harness) ----
# CLAUDE_HOME is read from the environment with a $HOME fallback inside resolve_harness
# — deliberately NOT pre-declared, so a `FOO=""` line can't clobber an override.
REPO=""
HARNESS="claude"
HOME_OVERRIDE=""
HARNESS_HOME=""
AGENTS_TARGET=""
SKILLS_TARGET=""
CLAUDE_TARGET=""
MANIFEST=""

# ---- Prerequisite gate ----
check_prereqs() {
    if [[ ! -d "$REPO/agents" || ! -d "$REPO/skills" ]]; then
        echo "error: expected agents/ and skills/ at repo root ($REPO)." >&2
        exit 1
    fi
    # The fleet's runtime prereqs gate only the claude install — another harness only needs the
    # agents/skills dirs above. The forge's and tracker's CLIs are each project's: preflight checks them.
    [[ "$HARNESS" == "claude" ]] || return 0
    local cmd missing=()
    for cmd in stow tmux jq git sqlite3 claude cargo; do
        command -v "$cmd" >/dev/null || missing+=("$cmd")
    done
    [[ ${#missing[@]} -eq 0 ]] && return 0
    echo "error: not on PATH: ${missing[*]}" >&2
    [[ "$(uname -s)" == Darwin ]] && echo "  install: brew bundle --file=\"$REPO/Brewfile\"" >&2
    exit 1
}

# ---- Harness resolution ----
# Maps a harness name to its config home. Extend the case for any provider whose
# layout diverges from the ~/.<harness>/{agents,skills} default.
resolve_harness() {
    case "$HARNESS" in
        claude) HARNESS_HOME="${CLAUDE_HOME:-$HOME/.claude}" ;;
        *)      HARNESS_HOME="$HOME/.$HARNESS" ;;
    esac
    [[ -n "$HOME_OVERRIDE" ]] && HARNESS_HOME="$HOME_OVERRIDE"
    mkdir -p "$HARNESS_HOME/agents" "$HARNESS_HOME/skills"
    # Canonicalize so stow computes correct relative links (resolves symlinked path
    # components like $HOME and macOS /var→/private/var).
    HARNESS_HOME="$(cd "$HARNESS_HOME" && pwd -P)"
    AGENTS_TARGET="$HARNESS_HOME/agents"
    SKILLS_TARGET="$HARNESS_HOME/skills"
    CLAUDE_TARGET="$HARNESS_HOME" # only used by the claude-only phase
    MANIFEST="$HARNESS_HOME/.armada-manifest"
}

# ---- agents/ + skills/ (harness-agnostic): copied, so a repo edit isn't live until installed ----
# Copy <src> to <harness-home>/<rel> and record it in the manifest; a path already there is
# someone else's (the operator's own agent or skill) and is never replaced.
place() {
    local dst="$HARNESS_HOME/$2"
    if [[ -e "$dst" || -L "$dst" ]]; then
        echo "error: $dst exists and isn't the kit's; not replacing it" >&2
        return 1
    fi
    cp -R "$1" "$dst"
    echo "$2" >>"$MANIFEST"
    echo "installed $2"
}
# The kit's agents and skills, then the operator's own skills (skills/local/).
copy_kit() {
    local src dir
    for src in "$REPO"/agents/*.md; do
        [[ -f "$src" ]] && place "$src" "agents/${src##*/}"
    done
    for dir in "$REPO/skills" "$REPO/skills/local"; do
        for src in "$dir"/*/; do
            [[ -f "$src/SKILL.md" ]] || continue
            src="${src%/}"
            place "$src" "skills/${src##*/}"
        done
    done
}
# Remove what the manifest names — only agents/<x> and skills/<x> — then the manifest.
remove_kit() {
    local rel
    [[ -f "$MANIFEST" ]] || return 0
    while IFS= read -r rel; do
        case "$rel" in
            agents/?*|skills/?*) rm -rf "${HARNESS_HOME:?}/$rel" ;;
            '') ;;
            *) echo "warning: skipping $rel in $MANIFEST: not an agent or a skill" >&2 ;;
        esac
    done <"$MANIFEST"
    rm -f "$MANIFEST"
}
# The links an older, stowed install left: any agent or skill symlink into this repo.
unlink_stowed() {
    local link target
    for link in "$AGENTS_TARGET"/* "$SKILLS_TARGET"/*; do
        [[ -L "$link" ]] || continue
        target="$(readlink "$link")"
        case "$(cd "$(dirname "$link")" && cd "$(dirname "$target")" 2>/dev/null && pwd -P)" in
            "$REPO" | "$REPO"/*) rm "$link" && echo "unlinked ${link#"$HARNESS_HOME"/}" ;;
        esac
    done
}

# ---- claude-only: the loose .claude/ root config → ~/.claude ----
# agents/skills live top-level now (own phases above); agent-memory/ (project-scoped)
# + settings.local.json (per-machine) never leave the repo; settings.json is written, not linked.
stow_claude_global() {
    stow --dir "$REPO" --target "$CLAUDE_TARGET" \
        --restow --no-folding --verbose \
        --ignore='^agent-memory$' --ignore='^settings(\.local)?\.json$' --ignore='^\.stow-manifest' \
        .claude
}
unstow_claude_global() {
    stow --dir "$REPO" --target "$CLAUDE_TARGET" \
        --delete --no-folding --verbose \
        --ignore='^agent-memory$' --ignore='^settings(\.local)?\.json$' --ignore='^\.stow-manifest' \
        .claude
}

# The repo's settings.json with the deployment's profile merged over it: objects merge deeply,
# arrays concatenate without duplicates. No profile, the repo's alone.
# shellcheck disable=SC2016 # jq program, not shell expansion
MERGE='
def merge($a; $b):
  if ($a | type) == "object" and ($b | type) == "object" then
    reduce ($b | keys_unsorted[]) as $k ($a; .[$k] = merge($a[$k]; $b[$k]))
  elif ($a | type) == "array" and ($b | type) == "array" then
    reduce ($a + $b)[] as $x ([]; if any(.[]; . == $x) then . else . + [$x] end)
  elif $b == null then $a
  else $b end;
merge(.[0]; .[1])'
write_settings() {
    local dst="$CLAUDE_TARGET/settings.json" profile="$REPO/harness/profile.json"
    [[ -f "$profile" ]] || profile=/dev/null
    rm -f "$dst"
    jq -s "$MERGE" "$REPO/.claude/settings.json" "$profile" >"$dst"
    echo "wrote settings.json (+ ${profile#"$REPO"/})"
}

# ---- fleetc: the fleet's client, onto PATH ----
install_fleetc() {
    cargo install -q --path "$REPO/crates/fleetc" --force --target-dir "$REPO/target"
}

# ---- Direction drivers ----
install() {
    check_prereqs
    resolve_harness
    echo "installing agents/ + skills/ → $HARNESS_HOME (harness: $HARNESS)"
    remove_kit
    unlink_stowed
    copy_kit
    if [[ "$HARNESS" == "claude" ]]; then
        stow_claude_global
        write_settings
        install_fleetc
    fi
}

uninstall() {
    resolve_harness
    echo "uninstalling agents/ + skills/ from $HARNESS_HOME (harness: $HARNESS)"
    if [[ "$HARNESS" == "claude" ]]; then
        cargo uninstall fleetc || true
        unstow_claude_global
        rm -f "$CLAUDE_TARGET/settings.json"
    fi
    remove_kit
    unlink_stowed
}

usage() { sed -n '11,17p' "${BASH_SOURCE[0]}" | sed 's/^#[[:space:]]*//;s/^#//'; }

main() {
    local mode=install
    while [[ $# -gt 0 ]]; do
        case "$1" in
            install)            mode=install ;;
            -u|--uninstall)     mode=uninstall ;;
            --fleetc)           mode=install_fleetc ;;
            -H|--harness)       HARNESS="${2:?--harness needs a value}"; shift ;;
            --home)             HOME_OVERRIDE="${2:?--home needs a value}"; shift ;;
            -h|--help)          usage; exit 0 ;;
            *) echo "install.sh: unknown argument '$1'" >&2; usage >&2; exit 2 ;;
        esac
        shift
    done

    REPO="$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)"
    REPO="$(cd "$REPO" && pwd -P)"

    "$mode"
}

main "$@"
