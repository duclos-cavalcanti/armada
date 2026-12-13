# Armada

A self-contained development armada — an always-on **fleet** — that turns 
tickets into merged code for a given project. Work is designed, produced,
and verified by a crew of agent **cogs**, coordinated by a daemon (`fleetd`) that
owns a SQLite **ledger** (the armada's state).

**`fleetc` is the interface to the running armada** — how you talk to, direct,
and query it: dispatch work, open convoys, anchor/weigh/sink cogs, and read its
plan, cogs, transcripts, and cost. `fleetd` owns the state and drives the line;
`fleetc` is the control surface.

Forward backlog: [`TODO.md`](TODO.md).

![Fleet overview — operator → fleetc → fleetd → crew → project, with the skills, external systems, ledger and dashboard](demos/fleet/scenes/fleet-overview.png)

---

## Getting started

### 1. Dependencies

On macOS, the `Brewfile` installs every prerequisite. `install.sh` checks the ones the fleet
runs on (stow, tmux, jq, git, sqlite3, claude, cargo) are on PATH, however they got there.

```bash
# 1. Install Homebrew (skip if present): https://brew.sh/
# 2. Install every Brewfile entry (idempotent):
brew bundle --file=./Brewfile

# 3. Set up a project — a folder projects/<name>/ holding its fleet.toml (forge, tracker,
#    cadences) and its checkout. `/fleet-new-project` (in Claude, from the repo root) asks
#    what it needs, writes the folder, and runs preflight; the generated fleet.toml carries a
#    worked comment on every field.

# 4. Third-party backends live in third-party/
#    Keep current: re-clone, or `git -C third-party/<repo> pull`.
```

Integrations are chosen in `fleet.toml` (`[forge]`, `[tracker]`); initialize each CLI once:

- **Forges:** GitLab — `glab auth login`. GitHub — `gh auth login`; enable "Allow auto-merge" and
  protect the default branch with your CI check. GitHub has no MR dependencies, so it doesn't stack.
- **Trackers:** Jira — `jira init` (its board is the one claimed tickets join the active
  sprint of). Filesystem — no setup: a folder of `<KEY>.md` ticket files with a YAML header
  (`[tracker] path`, default `tickets/` in the project folder).

### 2. Install

```bash
make install      # check the prerequisites, copy the agents + skills, stow the Claude config, put fleetc on PATH
make uninstall    # reverse it (assumes the fleet is stopped)
```

`make install` copies the agents and skills into `~/.claude`, so an edit in the repo reaches the
fleet only when you run it again: it's the deploy. fleetd's health check warns while a copy
differs from the repo. The loose Claude config is linked with
[stow](https://www.gnu.org/software/stow/).

Your deployment's own settings (auto-mode trust, permissions for *your* work or personal
systems) go in `harness/profile.json`, gitignored; start from `harness/profile.example.json`.
`make install` writes `~/.claude/settings.json` as `.claude/settings.json` with the profile merged
over it: objects merge deeply, arrays concatenate.

### 3. Run

```bash
make preflight FLEET_PROJECT=<name>   # check the setup (runtime state, checkout, CLI auth, tmux + claude); `make run` gates on it
make run FLEET_PROJECT=<name>         # restart project <name>'s fleetd, then open its dashboard
make restart FLEET_PROJECT=<name>     # rebuild fleetd + reinstall fleetc, (re)start fleetd in the background
make stop FLEET_PROJECT=<name>        # stop that project's fleet daemon
make dashboard FLEET_PROJECT=<name>   # build + run the TUI dashboard
make snapshot FLEET_PROJECT=<name>    # snapshot the project's ledger → projects/<name>/exports/<name>-<UTC stamp>.db
make import FILE=<snapshot> FLEET_PROJECT=<name>   # restore a ledger snapshot (the fleet must be stopped)
```

`export FLEET_PROJECT=<name>` once per shell and the `FLEET_PROJECT=` on each target can go.

`fleetd` self-ticks (poll / sync / reconcile cadences, set in `fleet.toml`);
`fleetc` is the control surface — run `fleetc` for its verbs.

**A project is a folder.** `projects/<name>/` holds the project's `fleet.toml`, its runtime state
in `.fleet/` (ledger, socket, telemetry, `fleetd.log`), its checkout, its ticket worktrees in
`impl/` and its lookouts' in `review/`. `fleetd`, `fleetc`, the dashboard and every cog find the
project as the nearest folder with a `fleet.toml`, starting from the current directory, or from
`-C <dir>` (`fleetc -C projects/<name> …`). Outside a project they refuse to run. One fleet runs
at a time. To switch, let the cogs finish (or `fleetc sink` them), `make stop`, then
`make run FLEET_PROJECT=<other>`. Each project's state stays in its folder, so you come back to it
exactly as you left it.

`.fleet/` is live SQLite; to keep or move a project's state, snapshot its ledger with
`make snapshot` (a consistent copy, safe beside a running fleet) and restore it with
`make import` (with the fleet stopped).

#### Dry-run

Start fleetd planning only: nothing is spawned, nothing transitioned.

```bash
FLEET_DRY_RUN=true make restart FLEET_PROJECT=<name>
fleetc settings set dry_run true      # make it stick in the ledger too
```

`dry_run` resolves the environment, then the ledger (`fleetc settings`), then `fleet.toml`: the
variable beats a live `dry_run=false` in the ledger, which beats the file. Reconcile then only plans
and logs: no spawn, heal, wake, handoff, reap, captain or lookout, so no tracker transitions and no
forge writes. Still live: the sync (it reads the tracker and forge into the ledger) and every
`fleetc` command you or a cog sends.

To go live, restart without the variable (the ledger keeps it dry), then
`fleetc settings set dry_run false`. While the variable is set, that command has no effect. Expect
a burst of queued actions on the first live tick.

### 4. Scenes (optional)

The scenes in `demos/<project>/scenes/` are Excalidraw files: open them at [excalidraw.com](https://excalidraw.com).
For Claude to render them, and to draw in your Excalidraw+ workspace:

```bash
npm install -g @excalidraw/cli               # (needs Node) `excalidraw render` a scene (or a Mermaid diagram) to PNG/SVG
export EXCALIDRAW_API_KEY=<key>              # Excalidraw+ → Account settings → MCP/API key (the CLI reads it too)
harness/claude.sh [--bedrock]                # a root session with the Excalidraw+ MCP; --bedrock: on Amazon Bedrock, through your AWS_PROFILE
```

Without the variable, `harness/claude.sh` reads the key from the macOS Keychain
(`security add-generic-password -a "$USER" -s EXCALIDRAW_API_KEY -w`); with neither, the session
runs without the server. It loads into that session only, never a cog's.

---

## Layout

```
armada/
├── crates/      the fleet — domain, ledger, wire, fleetd (daemon), fleetc (client)
├── apps/        the dashboard, a standalone TUI
├── agents/      the cogs + standing collaborators, copied to ~/.claude/agents/ by make install
├── skills/      the kit's skills, copied to ~/.claude/skills/ by make install; your own in
│                skills/local/<name>/, copied alike
├── .claude/     Claude config (CLAUDE.md, scripts), stowed to ~/.claude/; settings.json written there
├── harness/     claude.sh (a root session, with the Excalidraw+ MCP) + your profile.json (the
│                settings merged over .claude/settings.json)
├── demos/       one folder per project (fleet/ is the factory's own), each with scenes/: its
│                Excalidraw drawings, the live copies in Excalidraw+
├── Brewfile     the prerequisites, for macOS (brew bundle)
├── install.sh   install / --uninstall (checks the prerequisites, copies the kit, stows the config, installs fleetc)
├── fleet.sh     start, stop and watch a project's fleet (`make` wraps it)
├── Makefile     one-word wrappers (run `make` for the cheat sheet)
├── TODO.md      the forward backlog
├── KNOWN_ISSUES.md  accepted edge cases + workarounds
├── projects/    one folder per project: fleet.toml + .fleet/ state + checkout + impl/ (the ticket
│                worktrees) + review/ (the lookouts' review clones)
│                (gitignored, except each project's own .gitignore re-includes, e.g. its fleet.toml)
└── reports/     the skills' reports, one folder per project (convoy progress, fleet spend):
                 gitignored; each a self-contained HTML page
```

