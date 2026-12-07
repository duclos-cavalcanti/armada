# Armada known issues

Accepted edge cases: understood, not fixed, each with its workaround.

- **Some contract v2.2 fields stay `0`: we can't price them yet.**
  *Scenario:* the Grafana segment sends `cache_rebuild_cost_usd`, `failed_compaction_cost_usd` and
  `fast_mode_cost_usd` as `0`, and never `waste_reason = "loop"`. Claude Code's telemetry gives a
  request's total cost but not each model's cache write and read rates, carries no compaction
  `success`, and no fast-mode share; stuck tool loops aren't detected. `/darkfactories` under-counts
  those wastes for armada.
  *Workaround:* none needed for compliance: the fields are optional, and `0` is read as "measured,
  none". Compare armada's waste with the other factories' knowing these four are missing.
  *Fix if it bites:* price cache rebuilds from a per-model rate table in fleet.toml, read
  compaction outcomes once Claude Code emits them, and flag a session's repeated near-identical
  tool calls as `loop`.

- **Past sessions carry no findings, dispositions or noop sweeps.**
  *Scenario:* findings (`--severity`), dispositions (`--disposition`) and whether a sailor's ship had
  changed (`session_started.changed`) are recorded only from the build that added them (2026-12-04).
  Every lookout before reads as `clean`, every sailor sweep as `settled` and productive, and none
  as `noop` waste, in a segment or a `fleetd segments --csv` backfill.
  *Workaround:* read reviewer precision and noop waste only from 2026-12-04 on.
  *Fix if it bites:* none planned; the data was never kept.

- **A lookout's untagged finding counts as `should_fix`.**
  *Scenario:* a project's own review skill (e.g. `mr-review`) posts its threads with
  plain `fleetc review-post --thread`, no `--severity`. fleetd records each as `should_fix`, so the
  segment's `findings_*` blur must-fixes and nits into the middle bucket.
  *Workaround:* the lookout's prompt asks it to tag each finding; check `findings_must_fix` against
  the MR when it matters.
  *Fix if it bites:* add `--severity` to the project's review skill (the project's `.claude/skills`).

- **A teammate's own review comment counts as their bot's.**
  *Scenario:* `[grafana.reviewers]` maps each review bot by the GitLab user it posts as, and every
  bot posts as its owner (reviewbot1 as Casey, reviewbot2 as Morgan, reviewbot3 as Jack, our
  lookout as the operator). A thread its owner writes by hand is attributed to the bot in
  `reviewer_dispositions` and `feedback_source`.
  *Workaround:* accepted (operator, 2026-12-04): owners rarely hand-write review threads.
  *Fix if it bites:* match each bot by the signature it leaves in its threads (reviewbot1's
  `<!-- reviewbot1-watch -->`, reviewbot4's `<!-- mr-review-summary`, reviewbot2's
  `🐎 Reviewbot2 Scout`), keeping the user map as the fallback.

- **A blocker added after the sailor armed the MR doesn't stop the merge.**
  *Scenario:* the sailor arms PROJ-2's MR (auto-merge) while CI runs. You then add
  "PROJ-2 is blocked by PROJ-9". `fleetc arm` refuses new arms while blocked, but this
  arm already lives on the forge, so PROJ-2 merges as soon as CI goes green. GitHub has
  nothing to stop it. GitLab stops it only once PROJ-9 has an open MR, because that's
  when reconcile declares the `/blocks` dependency.
  *Workaround:* a late dependency is the operator's or captain's call. Run
  `fleetc anchor PROJ-2`: the anchor disarms the MR and marks it draft. `fleetc weigh` it
  once PROJ-9 lands, and a fresh sailor re-sweeps it.
  *Fix if it bites:* reconcile holds an armed MR on its own when a blocker appears. (An arm
  *after* the blocker lands is already refused: `fleetc arm` checks for open blockers.)

- **The Jira "is blocked by" link direction is unverified.**
  *Scenario:* `fleetc ticket block KEY --by BY` (and `fleetc ticket new --blocked-by`) on a Jira
  tracker runs `jira issue link BY KEY Blocks`, assuming Jira's convention that the first issue
  blocks the second. If it's reversed, the edge lands backwards and fleetd waits on the wrong
  ticket.
  *Workaround:* after the first block on a Jira project, check the edge in Jira's UI ("KEY is
  blocked by BY") before relying on it.
  *Fix:* verify against a live Jira; if reversed, swap the two keys in `JiraTracker::link`.
  `fleetc ticket unblock` reads the edge from the same side, so a reversed edge is one it can't
  find either: remove it in Jira's UI.

- **`fleetc recall`'s Jira steps are unverified.**
  *Scenario:* a recall returns the ticket with `jira issue move <KEY> "To Do"`, a REST unassign, and
  Jira Agile's `POST /rest/agile/1.0/backlog/issue` (out of the sprint). A workflow that doesn't allow
  To Do from where the ticket stands, or a board without the Agile API, fails that step.
  *Workaround:* the recall goes on (MR closed, cogs ended, worktree discarded, ticket anchored) and
  names the failed step; finish it in Jira by hand.
  *Fix:* verify against the live board on the first recall.

- **A `fleetc` call holding a shell variable goes to auto mode's classifier.**
  *Scenario:* Claude Code matches an allow rule only against a command it can check before it
  runs, so `Bash(fleetc *)` approves `fleetc arm` but not `fleetc arm "$FLEET_TICKET"`. That one
  goes to the classifier, which has blocked a sailor's arm as an "Unrequested Commit in a
  Connected App". The same holds for a compound command: every part must match a rule.
  *Prevention:* a cog's own ticket, MR and convoy are filled in by fleetc from `FLEET_TICKET` /
  `FLEET_SHIP` / `FLEET_CONVOY` when left out, and the agents and skills write their `fleetc`
  writes as standalone, variable-free commands. Keep new prose to that shape.
  *Workaround:* for a cog already stuck, answer it in its pane ("go, arm it"): your message is the
  explicit intent the classifier accepts.

- **Clients read the ledger directly, not through fleetd.**
  *Scenario:* fleetd is the single writer, but reads bypass it. The dashboard builds its view from
  the ledger (`apps/dashboard/src/source.rs`, with `GET /context` only for liveness); `fleetc` opens
  it read-only for `convoy list|plan`, `inspection`, `escalations`, the recall/decommission preview
  and `#N` resolution, and reads the telemetry DB for `cost`; `/fleet-convoy-report` and
  `/fleet-cost-report` query both with SQL. The original plan had the TUIs read through fleetd over
  `wire` (read parity: "`crew`/`dashboard` read from `fleetd`"); the code went direct, and the kit's
  conventions now say "reads may be direct (read-only)".
  *Cost:* every reader is coupled to the storage schema, and the meaning on top of it is re-derived
  per reader: a ticket's open blockers lives in `scheduler::waiting_on`, `reconcile::open_blockers`
  and the dashboard's `open_blockers`. Facts only fleetd holds in memory (a cog's liveness) can't
  be read from the ledger at all, and only a Rust client on the same host can use the `ledger`
  crate.
  *Workaround:* none needed today; when changing a derivation, change every copy.
  *To decide:* whether fleetd serves the views it can derive (as `GET /context?convoy=` does for a captain:
  e.g. `GET /fleet` for the dashboard) and clients only render them, with direct ledger reads kept
  for debugging (`fleetc ledger`). Then: which reads move first, whether the TUI migrates, and what
  of the telemetry DB fleetd serves. Parked with the browser-dashboard idea, which depends on it.

- **The single-writer rule is enforced at runtime, not compile time.**
  *Scenario:* `domain::ports::Ledger` is one trait spanning reads and writes; logic takes `&impl Ledger`
  and `SqliteLedger` implements it. Only fleetd opens the ledger writable (`open`); every reader opens
  it `open_readonly` (SQLite's `SQLITE_OPEN_READ_ONLY`). So a stray write on a reader's handle fails at
  execution time ("attempt to write a readonly database"), and the single-writer invariant holds across
  processes — but by convention + the connection flag, not by types. A write wrongly placed in fleetd's
  own read path (fleetd holds a writable handle) isn't caught at all.
  *Cost:* the invariant isn't visible in signatures; `fn plan(l: &impl Ledger)` could call `set_held`
  and only fail at run time (or silently succeed in fleetd).
  *To decide:* split the port into `LedgerRO` (reads) + `Ledger: LedgerRO` (reads + writes), with each
  repo trait halved into `*Read`/`*Write`. Then `open_readonly -> impl LedgerRO` makes a write in a
  read path a compile error, and read-only signatures (`&impl LedgerRO`) prove it. Deferred: ~13 extra
  repo-trait halves for one writer and one reader surface; the runtime guard covers the cross-process
  case today. Worth it if single-writer should be a type-level guarantee rather than a convention.

- **`fleetc`'s `import_restores_a_snapshot_and_drops_the_stale_wal` test is flaky.**
  *Scenario:* it builds a throwaway project under the temp dir and binds `.fleet/fleetd.sock`
  there. Two failures seen: (1) with a long `TMPDIR` (a sandboxed agent's), the socket path
  passes macOS's 104-byte limit and the bind fails every time ("path must be shorter than
  SUN_LEN"); (2) in some `cargo test --workspace` runs, `import_into` errors intermittently.
  It passes when rerun or run alone (`cargo test -p fleetc`); (2)'s cause isn't pinned down.
  *Workaround:* rerun, or run with `TMPDIR=/tmp`.
  *Fix if it bites:* root the test project under a short path (e.g. `/tmp/fi-<pid>`), and print
  `import_into`'s error in the assertion so (2) names itself.

- **Only joining a convoy and dispatching check that a ticket is ours.**
  *Scenario:* the fleet takes on only a ticket that's yours or nobody's. A teammate holds it while
  it's assigned to them or, unassigned, while their MR is open on it. `convoy open` (over its
  epic's open tickets), `convoy add`, `proposal accept --convoy` and `dispatch` refuse their ticket
  (`NOT-OURS`), and the captain's frontier skips it. Two paths don't check:
  - A teammate who takes a ticket in an open convoy's epic later: it stays in the convoy (never
    dispatched, but a blocker we don't control).
  - The other verbs that write to a ticket run on a teammate's all the same: `decommission` closes
    their MR and cancels the ticket, `recall` closes it and unassigns them, `rework` puts a worker on
    it, `anchor` / `weigh` (`--convoy` too) draft and ready it, and `ticket edit` / `comment` /
    `block` / `unblock` / `relate` rewrite their ticket.
  *Workaround:* before acting on a ticket outside your convoys, check who holds it
  (`fleetc ticket <KEY>`, and its MRs). Triage's pace check names a convoy ticket that's stuck.
  *Fix if it bites:* put `own` (scheduler.rs) in front of each of those verbs, on the ticket acted
  on (not a `--by` / `--to` one), and have sync flag a convoy ticket a teammate takes.

- **A sailor that never finishes its sweep is relaunched every tick.**
  *Scenario:* reconcile relaunches a sailor on an unchanged MR when the last sweep didn't end in
  `sleeping` (it crashed, was sunk, or never spawned), so a crash, a sink or a restart doesn't leave
  the MR unswept. A sailor that dies on every launch (a bad env, a broken worktree, a skill that
  crashes claude) never reports `sleeping`, so each tick (`reconcile_secs`) launches another, and
  each pays its spawn and first turns.
  *Workaround:* the dashboard's Merge pane shows the sailor relaunching on one ticket, and
  `fleetc -C projects/<p> cost` shows its spend climbing. `fleetc anchor <KEY>` stops the relaunches;
  fix the cause from the sailor's pane or transcript (`fleetc transcript --cog sailor`), then
  `fleetc weigh` it.
  *Fix if it bites:* cap the unfinished sweeps on one fingerprint (e.g. 3) and escalate the ticket
  past it, as `max_rulings` caps rulings.

- **A worker on trials waits for a pipeline that may never come.**
  *Scenario:* a worker reports `trials` and sleeps until the pipeline on its MR's head ends. Two
  cases never end it: (1) a project with no CI, whose MRs get no pipeline at all; (2) a pipeline
  that hangs in `running` (a stuck runner, a job waiting on a resource). Either way the worker
  sleeps on, and nothing reports it.
  *Workaround:* the dashboard shows the worker on `trials`. Check its MR's pipeline
  (`fleetc ci`): retry or cancel a stuck one on the forge (an ended pipeline wakes the worker), or
  `fleetc send` the worker on. A project with no CI can't run workers until it has a pipeline.
  *Fix if it bites:* a deadline on trials. Past it, reconcile wakes the worker to check the pipeline
  or escalate.

- **A lookout's review clone is trusted through Claude Code's undocumented state file.**
  *Scenario:* a lookout reviews in `review/<iid>`, a clone of its own (not a worktree), so nothing
  it does to its git reaches the checkout's. Claude Code keys workspace trust on a repository's main
  checkout: a worktree inherits the checkout's, a nested repository never inherits its parents'.
  So each clone prompts "Yes, I trust this folder", and the lookout reviews nothing until someone
  answers. There's no flag or setting to trust a folder; Claude Code names the way only in a
  warning: `projects["<path>"].hasTrustDialogAccepted` in `~/.claude.json`. fleetd writes that at
  berth (`claude::trust`, a temp file renamed over), and forgets the struck berths' entries. A
  Claude Code session that read the file earlier can save over the write; a release can rename the
  key. Either leaves the lookout at the prompt. Trusting the clone applies the MR's own
  `.claude/settings.json` (an ally's branch's too), as the worktree berths did; the clone can't
  push (`origin`'s push URL goes nowhere).
  *Workaround:* the health check's `lookout-trust` warns on a live lookout whose clone isn't
  trusted, by name: answer the prompt in its pane, or `fleetc sink` it for a fresh berth.
  *Fix:* when Claude Code ships a supported way to trust a folder non-interactively
  (anthropics/claude-code#79707), use it in `claude::trust`; or berth lookouts as worktrees again,
  with a guard on the checkout's refs.
