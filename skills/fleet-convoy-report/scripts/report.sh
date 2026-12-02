#!/usr/bin/env bash
# report.sh — render a convoy's progress report: one self-contained HTML file.
#   usage: report.sh <project-dir> <convoy KEY|#N> [--path] [<out.html>]
# Reads only: `fleetc context` + the project's ledger and telemetry, read-only. Prints the report's
# path, then its summary (counts, grade, the critical path's and its forecast, the spend) as JSON.
# The critical path is drawn here, by Graphviz's dot. --path: the critical path alone (its forecast
# and drawing), a static page with no script, not the whole report.
set -euo pipefail

die() { echo "report.sh: $*" >&2; exit 1; }

main() {
  command -v dot >/dev/null || die "needs Graphviz's dot to draw the critical path: brew install graphviz"
  local view=report suffix='' args=() a
  for a in "$@"; do
    if [[ $a == --path ]]; then view=path suffix=_critical-path; else args+=("$a"); fi
  done
  [[ ${#args[@]} -ge 2 ]] || die "usage: report.sh <project-dir> <convoy KEY|#N> [--path] [<out.html>]"
  local proj=${args[0]} convoy=${args[1]} out=${args[2]:-}
  local here ledger ctx key first led url now spend data name tmp
  here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
  name=$(basename "$(cd "$proj" && pwd)")
  ledger="$proj/.fleet/ledger.db"
  [[ -f $ledger ]] || die "no ledger at $ledger (is $proj a fleet project?)"

  ctx=$(fleetc -C "$proj" context --convoy "$convoy")
  key=$(jq -r .convoy <<<"$ctx")
  led=$(sqlite3 -readonly "$ledger" ".parameter set :convoy \"'$key'\"" ".read $here/ledger.sql")
  # The tracker's link for one ticket, its key made a placeholder; none when the tracker gives none.
  first=$(jq -r '.tickets[0].key // empty' <<<"$ctx")
  url=$( { [[ -n $first ]] && fleetc -C "$proj" ticket "$first" --where 2>/dev/null; } \
         | sed "s/$first/{key}/" || true)
  now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  # The convoy's spend, as /fleet-cost-report attributes it (its by_convoy rows); [] with no telemetry.
  spend='[]'
  if [[ -f $proj/.fleet/telemetry.db ]]; then
    spend=$(sqlite3 -readonly "$proj/.fleet/telemetry.db" "ATTACH 'file:$ledger?mode=ro' AS l" \
              ".parameter set :since \"''\"" ".read $here/../../fleet-cost-report/scripts/cost.sql" \
            | jq --arg key "$key" '[.by_convoy[] | select(.convoy == $key) | {role, usd}]')
  fi

  # Through files, not argv: one argument (or environment string) is capped at 128 KiB on Linux.
  tmp=$(mktemp -d)
  trap "rm -rf '$tmp'" EXIT
  printf '%s' "$ctx" > "$tmp/ctx.json"
  printf '%s' "$led" > "$tmp/led.json"
  printf '%s' "$spend" > "$tmp/spend.json"
  data=$(jq -n --slurpfile ctx "$tmp/ctx.json" --slurpfile led "$tmp/led.json" --slurpfile spend "$tmp/spend.json" \
           --arg url "$url" --arg now "$now" --arg project "$name" -f "$here/summary.jq")
  # The critical path drawn: an inline SVG, its XML prolog dropped; empty without a goal.
  printf '%s' "$data" > "$tmp/data.json"
  jq -r -L "$here" --arg url "$url" 'include "draw"; .critical // empty | .graph | dot($url)' "$tmp/data.json" > "$tmp/dot"
  : > "$tmp/svg"
  if [[ -s $tmp/dot ]]; then dot -Tsvg "$tmp/dot" | sed -n '/<svg/,$p' > "$tmp/svg"; fi

  if [[ -z $out ]]; then
    # The repo's reports/, beside projects/: <convoy title>[_critical-path]_<UTC date>.html, the
    # title made a file name (lowercase, hyphenated).
    out="$(cd "$proj/../.." && pwd)/reports/$name/convoys"
    mkdir -p "$out"
    out="$out/$(jq -r '.convoy.title // .convoy.key' <<<"$data" | tr '[:upper:]' '[:lower:]' \
          | sed -E 's/[^a-z0-9]+/-/g; s/^-+|-+$//g')${suffix}_$(date -u +%Y-%m-%d).html"
  fi
  # Each __NAME__ line of the template takes the file $tmp/<name>.
  if [[ $view == path ]]; then
    jq -r '"<title>#\(.convoy.no) \(.convoy.title // .convoy.key | @html) · critical path</title>"' "$tmp/data.json" > "$tmp/title"
    jq -r -L "$here" --rawfile svg "$tmp/svg" 'include "draw"; page($svg)' "$tmp/data.json" > "$tmp/body"
  else
    # `</` escaped so no ticket text can close the data's <script>.
    jq --rawfile svg "$tmp/svg" 'if .critical then .critical.svg = $svg else . end' "$tmp/data.json" \
      | sed 's#</#<\\/#g' > "$tmp/data"
  fi
  awk -v dir="$tmp" '/^__[A-Z]+__$/ { f = dir "/" tolower(substr($0, 3, length($0) - 4)); while ((getline l < f) > 0) print l; next } { print }' \
    "$here/../$view.html" > "$out"
  echo "$out"
  jq '{convoy: .convoy | {key, no, title}, total, cancelled, grade, counts, critical: (.critical | if . then del(.graph, .svg, .forecast.chain) else . end), escalations, spend: {usd: (.spend.usd * 100 | round / 100)}}' <<<"$data"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then main "$@"; fi
