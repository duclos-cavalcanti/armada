---
description: >-
  Set up a new fleet project: grill the operator on what fleet.toml needs (forge, tracker,
  checkout, merge policy), then create projects/<name>/ with its fleet.toml, its tickets/ folder
  (filesystem tracker), its review/ and impl/ folders, and its checkout, and run preflight until it's green.
  Run from the armada repo root. The repeatable way to add a project.
argument-hint: "[name]"
---

# Skill: fleet-new-project

You are adding a project to the fleet. A project is a folder, `projects/<name>/`: its
`fleet.toml`, its checkout, its ticket worktrees in `impl/`, its lookouts' review worktrees in `review/`,
and its runtime state in `.fleet/` (fleetd creates that). Your job: ask what you need, write the
folder, prove it with preflight.

Run from the **armada repo root** (there's no project yet, so `fleetc` can't help). The
tracked showcase `projects/armada-test/fleet.toml` is the worked example of every field.

## Step 1 — Grill the operator

Ask in small groups and confirm each answer before moving on; never guess a value. Validate
as you go.

1. **Name** — the folder name (`projects/<name>`): lowercase, `[a-z0-9-]`. It must not exist yet.
2. **Forge** — where the code lives:
   - `github`: `owner/repo`. Check it: `gh repo view <owner/repo>` (and `gh auth status`).
   - `gitlab`: the numeric project id. Check it: `glab api projects/<id>` (and `glab auth status`).
   - Does the repo exist yet? If not, ask whether to create it (`gh repo create … --private`,
     with CI and branch protection like `armada-test`) or stop until they've made it.
   - For GitHub: does the repo allow auto-merge, and does the default branch require a CI
     check? (`gh api repos/<owner/repo>` → `allow_auto_merge`; preflight warns on both.)
3. **Tracker** — where tickets live:
   - `filesystem`: the ticket key prefix (`[A-Z][A-Z0-9]*`, e.g. `PRAC`), the folder (default
     `tickets`), and who claims tickets (default: `git config user.name`).
   - `jira`: the Jira project key (the prefix), an optional claim label, and `jira init` done
     (`jira me` answers).
4. **Checkout** — the folder name for the clone (default: the repo's default branch, e.g.
   `main`), and the clone URL (`git@github.com:<owner/repo>.git`, or the GitLab SSH URL). Does
   the repo share build caches across worktrees (`worktree.symlinkDirectories` in its
   `.claude/settings.json`, e.g. `target/`)? Then every ticket's builds pile up in the checkout's:
   ask for the command that prunes them (a Rust repo: `cargo sweep --time 7 .`), as
   `[project] prune`. fleetd runs it there once a day.
5. **Merge policy** — `auto_merge`: should the sailor arm auto-merge (true), or land each MR
   to clean and wait for the operator to merge (false)?
6. **Review** — does the project have its own review skill, in the checkout's
   `.claude/skills/` (e.g. `mr-review`)? If so, `review_skill = "<name>"`: every lookout runs it
   on every MR, ours and allies'. If not, leave it out: the kit's `/fleet-review` runs. Anything
   every review must refuse outright, as the design forbids it? Once fleetd is up, put it in the
   project's memory: `fleetc memory set --file -`, one `[[refused]]` each (`id`, a slug; `what`;
   `why`; `ruling`, who made it and when). Every lookout checks each MR against it, and requests
   changes on an ally's MR that builds one (its merge waits on you). The memory also holds the
   standing rulings, how every cog answers a situation that keeps coming back (`[[ruling]]`:
   `id`, `when`, `then`, `why`, `ruling`), so it isn't escalated again; they grow from your
   rulings. `fleetc memory` prints it all, in the format it's set in.
7. **Grooming** — does it have its own grooming skill there too (e.g. `groom-ticket`)? If so,
   `groom_skill = "<name>"`: a boatswain or an admiral runs it on each ticket it grooms. And a
   read-only readiness check (e.g. `assess-ticket`)? If so, `assess_skill = "<name>"`: captains run
   it on every ticket before dispatch, and grooming holds tickets to it. And a read-only
   critical-path analysis of an epic (e.g. `assess-epic`)? If so, `path_skill = "<name>"`: grooming
   a convoy's critical path runs it on the convoy's epic. And its own ticket-filing skill (e.g.
   `create-jira-ticket`)? If so, `create_skill = "<name>"`: `/fleet-commission` files through it.
   Leave out what it lacks:
   `/fleet-ready-done` stands in.
8. **The tender** — every fleet has one: the standing convoy for the fixes the whole fleet waits on
   (a red that fails the same job on every MR). Its epic is filed in Step 2.
9. **Anything else** — keep the default cadences and `dry_run = false` unless they say
   otherwise.

Read the answers back as the fleet.toml you'll write, and get a yes before Step 2.

## Step 2 — Create the folder

```bash
NAME=<name>
mkdir -p "projects/$NAME"
# the lookouts' review worktrees: fleetd berths each at review/<iid>, a detached checkout of the
# MR's head, and strikes it when the lookout stands down
mkdir -p "projects/$NAME/review"
# the ticket worktrees: /fleet-berth cuts each at impl/<leaf>, a branch off the checkout
mkdir -p "projects/$NAME/impl"
# filesystem tracker only:
mkdir -p "projects/$NAME/tickets"
git clone "<clone-url>" "projects/$NAME/<checkout>"
git -C "projects/$NAME/<checkout>" symbolic-ref --short refs/remotes/origin/HEAD   # the default branch is known
```

Write `projects/$NAME/fleet.toml` in the showcase's shape — a short header saying what the
project is, then:

```toml
poll_secs          = 5
sync_secs          = 300
reconcile_secs     = 60
captain_sleep_secs = 900
navigator_sleep_secs = 3600            # a navigated convoy's rest between navigator passes (convoy open --navigation on)
boatswains         = 3
lookouts           = 3
self_lookouts      = -1                # lookouts on our own MRs, apart from the allies': -1 = no cap
workers            = -1                # workers at once (critical paths seated first): -1 = no cap
sailors            = -1                # sailors at once, as workers
priority           = []                # convoys (by number) seated first, in order, with every ticket their goal waits on
review_rounds      = 5
trial_rounds       = 5                 # red pipelines a worker repairs on its MR before it escalates
review_settle_secs = 300               # how long an MR holds still before the fleet acts: its threads before a sailor answers, an ally's head before a lookout reviews
max_rulings        = 6                 # the operator's rulings a ticket may need, since last weighed, before it's anchored + escalated
refloat_secs       = 300               # a cog aground on an API error, its pane this quiet, gets `Please continue.` (each next try ×3)
refloats           = 3                 # refloats per aground run before the health check names it; 0 = never
# review_skill     = "<name>"          # the project's own review skill; unset = /fleet-review
# groom_skill      = "<name>"          # the project's own grooming skill; unset = /fleet-ready-done
# assess_skill     = "<name>"          # its read-only readiness check, run before dispatch; unset = /fleet-ready-done
# path_skill       = "<name>"          # its read-only critical-path analysis of an epic; unset = /fleet-groom-convoy's rules
# create_skill     = "<name>"          # its ticket-filing skill, run by /fleet-commission; unset = /fleet-ready-done's draft
dry_run            = false
tender             = "<PREFIX-N>"      # the standing convoy for fleet-wide fixes: required, opened by fleetd at boot, seated first

[project]
path = "<checkout>"            # relative to this folder
# prune = "<command>"          # prunes the build caches its worktrees share, once a day (e.g. cargo sweep --time 7 .)

[forge]
kind       = "<github|gitlab>"
project    = "<owner/repo or id>"
auto_merge = <true|false>

[tracker]
kind    = "<filesystem|jira>"
project = "<PREFIX>"
# filesystem: path = "tickets", user = "…"  ·  jira: claim_label = "…"
```

File the tender's epic once the tracker is set up, and write its key as `tender`: titled
`Tender: fleet-wide CI and bug fixes`, its body saying each ticket in it fixes one fleet-wide red,
titled after the failing job and the error (filesystem tracker: a `tickets/<PREFIX-N>.md` with
`type: epic`; Jira: `fleetc ticket new --type epic`). Preflight refuses to start without it.

`projects/` is gitignored (only the showcase is tracked), so the new project stays local;
whether to version it is the operator's call.

## Step 3 — Guard the checkout, then preflight until green

The kit's ref guard keeps a lookout (or a test that borrowed the checkout's `.git`) from moving the
branches every worktree shares. Link it into the new checkout first: preflight's `health` check
refuses to start fleetd without it.

```bash
FLEET_PROJECT=$NAME ./install.sh --hooks
make preflight FLEET_PROJECT=$NAME
```

Every line must be ✓. For a ✗, fix it with the operator (a CLI to log into, a repo setting, a
clone that didn't land) and re-run. Then tell them how to start it:

```bash
make run FLEET_PROJECT=$NAME        # in a tmux pane
```

And remind them: if the harness profile's auto-mode context doesn't yet name this repo as
trusted infrastructure, add it to their profile (`harness/profiles/<name>.json`) and re-apply
it themselves (`harness/apply.sh …`) — the cogs' pushes and PRs may be blocked otherwise.

## Boundaries

You create the project folder and nothing else: no tickets (that's `/fleet-commission`), no
dispatch, no changes to the armada repo or to the harness profile. Never overwrite an existing
`projects/<name>`.
