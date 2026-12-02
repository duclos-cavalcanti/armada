---
description: Classify a broken CI run on the ticket's MR and attempt a good-faith fix (retry / lint / build / test / config); escalate if unclassifiable or out of scope. Forge-neutral — reads CI through `fleetc ci`.
argument-hint:
---

# Skill: fleet-repair

You are attempting a good-faith fix for broken CI on the ticket's MR. If CI is healthy
(passing or still running), the skill no-ops. If it failed, you read each failed job's
log, classify the failure, and either push a fix, re-run a transient failure, or
escalate.

**Preconditions** (the caller's): a clean working tree on the MR's branch, mirroring
origin.

**Ends with** a pushed fix (the next CI run is the caller's next look), a re-run, a no-op
when CI is healthy, or an escalation when the failure isn't classifiable or a fix would
exceed the ticket. Land CI green without widening scope; when unsure, escalate rather
than improvise.

## Step 0 — Read CI and gate

```bash
set -euo pipefail
CI=$(fleetc ci)          # your MR's CI: {status, failed: [{name, url, log_excerpt}]}
STATUS=$(printf '%s' "$CI" | jq -r '.status // "none"')
case "$STATUS" in
  failed|canceled) ;;                                    # fall through to the fix
  success|running|manual) echo "CI is $STATUS — nothing to fix"; exit 0 ;;
  none) echo "no CI yet"; exit 1 ;;
  *) echo "unexpected CI status: $STATUS"; exit 1 ;;
esac
printf '%s' "$CI" | jq -r '.failed[] | "== \(.name)  \(.url)\n\(.log_excerpt)\n"'
```

`fleetc ci` already descended into failed child pipelines (where the forge has them):
every failed job is listed, each with an excerpt of its log: the lines that read as a failure
(a job often runs on past its failure), then its tail. Not enough? Open the job's `url`.

## Step 1 — Gather context

- **The ticket** — `fleetc ticket`: the acceptance criteria bound what a
  fix may change.
- **The code** — the local tree, and the project's own conventions (`CLAUDE.md`, its
  `docs/`) for the area that failed.

## Step 2 — Classify and act

Read each failed job's log tail and name its root cause. **One fix attempt per
invocation**: the push starts a new CI run, and the caller's next look handles whatever
it produces.

**First, is it the substrate?** When `$FLEET_SUBSTRATE_SKILL` is set, the project names a skill
that knows its CI's shared dependencies (a test environment, a backend every MR deploys against).
Run `/$FLEET_SUBSTRATE_SKILL` on each failed job before the table below: it answers whether the
failure is the substrate's, not your code's, with its evidence. Yes for every failed job: the
**Substrate** row. Otherwise classify from the table, and never fix a job it called the
substrate's.

| Category | Cue in the log | Action |
|---|---|---|
| **Substrate** | The project's substrate skill says so | `fleetc retry-ci`. No commit, no proposal, no escalation. Refused (the job is past `ci_retries` on this head): post one note, `fleetc review-post --body "CI substrate: <job> failed <n>× on this head (<the skill's evidence>). Not a code fault; re-run once it recovers."`, and exit 0. |
| **Transient** | A runner died, a network or registry timeout, out of memory, a cache miss, a test known to be flaky | `fleetc retry-ci` (its own command). No commit. Refused (past `ci_retries` on this head): it isn't transient; a test that keeps failing is flaky: propose its fix (`/fleet-propose`) and exit 0. |
| **Lint / format** | A formatter or linter diff (`cargo fmt`, `clippy -D warnings`, `shellcheck`, …) | Run the formatter / fixer on the affected files, commit (`fix: <linter> auto-fix`), push. |
| **Build** | A compile or syntax error, a missing dependency, a broken import | Read the error, fix the broken file within the ticket's scope, commit, push. |
| **Test** | A unit / integration test failed | Decide which side is wrong: the *test* (a missing case, a stale expectation) or the *code* (an implementation gap). Fix that side, commit, push. **If the log and the ticket don't make it obvious which side is wrong, escalate rather than guess.** |
| **Config** | The CI configuration itself: syntax, a missing stage or job, a wrong dependency between jobs | Fix the config per the project's conventions, commit, push. |
| **Fleet-wide** | Not transient, and nothing in your diff explains it: an advisory on a crate you don't touch, a check on files you didn't change | **Fleet-wide** (below). Never fix it in your MR. |
| **Unknown / out of scope** | The log fits none of the above; the fix needs a design decision, touches files outside the ticket, or spans MRs | **Escalate** (below). |

## Fleet-wide

A red the whole fleet shares is fixed once, at its source, in the tender (the standing convoy for
fleet-wide fixes):

1. **Is it being fixed?** `fleetc ticket search --terms "<job>" "<the error's identifier>" --convoy tender`
   (e.g. `--terms audit RUSTSEC-2026-0592`). Found: `fleetc ticket block <your ticket> --by <KEY>`,
   and you're done — the blocker landing brings the next sweep.
2. **Is it fleet-wide?** `fleetc ci --job "<job>"`. `fleet_wide: false`: it's yours after all;
   classify it again from the table.
3. **Fleet-wide, no fix yet:** propose the fix (`/fleet-propose`), titled `<job>: <identifier> —
   <the fix>`; block your ticket on it (`fleetc ticket block <your ticket> --by <KEY>`); then
   exit non-zero, naming the job and the proposed key: the caller escalates, and its captain
   (or the operator) accepts it into the tender, drops it for a fix already filed, or sends it back.

## Failure handling

When the failure is unclassifiable, needs a design decision, or a fix would leave the
ticket's scope: report the failed job, its log excerpt, your classification attempt, and
why a fix exceeds scope, in your response. Then exit non-zero; the caller (a sailor, or a
worker on trials) escalates.
