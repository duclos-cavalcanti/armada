//! fleet domain — the pure shape of the ledger (PLAN §3.1).
//!
//! Entities + enums only. No sqlite, no tmux, no http — those live behind ports
//! in other crates. Timestamps are RFC3339 UTC strings for now (tighten to a
//! typed time later); the ledger stores them as TEXT either way.
//!
//! Discipline: FACTS are stored; status is DERIVED at read time. So `Session`
//! has no `state` (derived), a `Ship`'s mergeability is derived from a fresh
//! `ShipSnapshot`, and liveness is derived from a background activity poll.

use serde::{Deserialize, Serialize};

/// RFC3339 UTC. Alias so we can tighten to a typed time later without churn.
pub type Timestamp = String;

pub mod ports;

// ── identifiers ───────────────────────────────────────────────────────────────
// Synthetic integer PKs = `Id`; the ticket's natural string key = `TicketKey`.

macro_rules! id_newtype {
    ($(#[$m:meta])* $name:ident, $inner:ty) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub $inner);
    };
}
id_newtype!(/// `PROJ-1234` — the work order's natural key: `<PREFIX>-<n>`, the one shape
            /// every tracker mints (Jira natively; others map onto it).
            TicketKey, String);

impl TicketKey {
    /// Parse a `<PREFIX>-<n>` key — an uppercase-led `[A-Z][A-Z0-9]*` prefix, a dash, digits.
    /// Used wherever a key enters (client input, ledger reads): never silently coerced.
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(key_shaped(s), "{s:?} is not a ticket key (expected <PREFIX>-<n>, e.g. PROJ-123)");
        Ok(Self(s.to_string()))
    }

    /// The first `<prefix>-<n>` key in free text (a branch name, an MR title), on a word
    /// boundary. Takes the tracker's prefix: the generic shape would also match `UTF-8`.
    pub fn find_in(text: &str, prefix: &str) -> Option<Self> {
        let needle = format!("{prefix}-");
        text.match_indices(&needle).find_map(|(i, _)| {
            let bounded = text[..i].chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric());
            let digits: String = text[i + needle.len()..].chars().take_while(char::is_ascii_digit).collect();
            (bounded && !digits.is_empty()).then(|| Self(format!("{needle}{digits}")))
        })
    }
}
id_newtype!(/// The convoy a ticket belongs to — the grouping a captain commands (Jira: the
            /// epic's key). NOT a ticket, but it shares the ticket key shape `<PREFIX>-<n>`, so
            /// every identifier in the fleet has one strict format.
            ConvoyKey, String);
impl ConvoyKey {
    /// Parse a convoy key — the same `<PREFIX>-<n>` shape as a ticket key.
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(key_shaped(s), "{s:?} is not a convoy key (expected <PREFIX>-<n>, e.g. PROJ-100)");
        Ok(Self(s.to_string()))
    }
}

/// `<PREFIX>-<n>`: a key prefix, a dash, digits.
fn key_shaped(s: &str) -> bool {
    s.split_once('-')
        .is_some_and(|(prefix, num)| is_key_prefix(prefix) && !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()))
}

/// A key prefix: uppercase-led `[A-Z][A-Z0-9]*` (a Jira project key; a tracker's configured prefix).
pub fn is_key_prefix(p: &str) -> bool {
    p.starts_with(|c: char| c.is_ascii_uppercase()) && p.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

id_newtype!(SessionId, i64);
id_newtype!(ShipId, i64);
id_newtype!(ProposalId, i64);
id_newtype!(CaseId, i64);
id_newtype!(AmendmentId, i64);
id_newtype!(/// Monotonic event cursor (`GET /events?since=`).
            Seq, i64);

// ── enums ─────────────────────────────────────────────────────────────────────

/// The crew roles that run in a session (inspector retired; human→hand; captain
/// commands a convoy of sailors). A boatswain session is one fleetd convenes on a ticket its
/// captain held as not Ready, to groom it; an admiral session is one it convened before rulings
/// moved to the captain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrewKind { Worker, Sailor, Hand, Captain, Lookout, Admiral, Boatswain, Navigator }

/// One named check of the fleet's health check, as `health_checked` records it (`payload.checks`):
/// its group and name, what it checks, and how it stands. A `Fail` holds the lookouts; a `Warn`
/// only lights the dashboard; `Unset` is a check with nothing to check (no skill named, say).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthCheck {
    pub group: String,
    pub name: String,
    /// What it checks, in a few words.
    pub about: String,
    pub status: HealthStatus,
    /// Why it isn't `ok`, and the fix; `None` when it is.
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus { Ok, Warn, Fail, Unset }

// Per-cog self-reported state (ex `<cog>-status` schemas). Each cog reports its own
// vocabulary; `fleetc status` parses the report into the matching enum BEFORE the
// write (the enum IS the lint — a worker can't report a sailor state). Stored as the
// string form; reconcile reads it back and reacts.

/// A worker's lifecycle while it builds the ship. `trials`: it pushed, and its MR's pipeline runs
/// the tests — it waits until the pipeline ends: green, fleetd puts the MR up for `review`; red,
/// fleetd wakes it to repair it. `review`: a lookout reviews its head — it waits until fleetd wakes
/// it with the review. `waiting`: done, but a blocker hasn't merged — it can't conclude until
/// fleetd wakes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState { Started, Implementing, Trials, Review, Waiting, Concluded, Escalated, Anchored }

/// What a sailor reports: its sweep is done (`sleeping`), or it holds for the operator (`escalated`,
/// `anchored`). Working, it reports nothing — fleetd sees the MR itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SailorState { Sleeping, Escalated, Anchored }

/// A hand's lifecycle (ad-hoc, operator-driven). `concluded` yields its MR to a sailor; `done`
/// closes a ticket whose work needed no MR (fleetd moves it to Done).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandState { Awaiting, Implementing, Concluded, Done, Anchored }

/// The lookout's pass over one MR, ours or an ally's: `reviewed` (done, stand it down) or
/// `escalated` (wait for the operator in its pane).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LookoutState { Reviewed, Escalated }

/// The captain's pass over its convoy: `done` (frontier worked, stand it down) or `escalated` (a
/// delivered convoy it can't close, open proposals still bound for it: wait for the operator in its pane).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptainState { Done, Escalated }

/// An admiral fleetd convened on a confirmed escalation, before rulings moved to the captain: kept to
/// read the ledger's past reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmiralState { Escalated }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoatswainState { Done, Escalated }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavigatorState { Done, Escalated }

/// A crew member's self-reported state, typed per cog. The `reports` table stores the
/// string (`as_str`); readers widen it back with the session's `kind` via `parse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CogState {
    Worker(WorkerState),
    Sailor(SailorState),
    Hand(HandState),
    Captain(CaptainState),
    Lookout(LookoutState),
    Admiral(AdmiralState),
    Boatswain(BoatswainState),
    Navigator(NavigatorState),
}

/// A ticket's workflow status — a cached mirror of the tracker (re-synced,
/// never trusted past `synced_at`). The tracker adapter maps the vendor onto this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketStatus { Todo, Blocked, InProgress, InQa, Done, Cancelled }

/// A ship's lifecycle (cached from the forge). `Merged` = shipped into port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShipState { Draft, Open, Merged, Closed }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineStatus { Running, Success, Failed, Canceled, Manual }

/// Derived at read time from a background activity poll + the event log — NEVER
/// stored (a stored liveness rots the instant a cog dies).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Liveness { Active, Quiet, Idle, Dead }

/// What entity an event concerns (polymorphic; no FK).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind { Session, Ticket, Ship, Escalation, Ticker, Convoy, Lookout }

/// The mutation an event records — a FACT, emitted by the mutating code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    SessionStarted, SessionEnded,
    StatusReported,
    Dispatched,
    TicketCreated, TicketSynced, TicketBlocked, TicketUnblocked,
    TicketHeld, TicketReleased, TicketDecommissioned, TicketRecalled, TicketAmended,
    TicketNotReady, // a captain's Ready check failed the ticket it holds: a boatswain grooms it
    ShipOpened, ShipSynced, ShipMerged, ShipClosed,
    ShipRoundsReset, // retired with the sailor's round cap: kept to read the ledger's past events
    EscalationInspected, EscalationRuled, EscalationRecommended,
    ConvoyOpened, ConvoyClosed, ConvoyPlanned, ConvoyGoalSet, ConvoyDelegated,
    ConvoyNavigated, // retired with the navigation flag: kept to read the ledger's past events
    SessionAnchored, SessionWeighed,
    ConvoyAnchored, ConvoyWeighed,
    LookoutAnchored, LookoutWeighed,
    ProposalSettled,
    TickRan,
    HealthChecked,
    CogRefloated, // fleetd nudged a cog its last turn's API error left aground
}

pub const CONVOY_MOVED_BY: [EventKind; 7] = [
    EventKind::TicketHeld,
    EventKind::TicketReleased,
    EventKind::TicketAmended,
    EventKind::TicketBlocked,
    EventKind::TicketUnblocked,
    EventKind::TicketRecalled,
    EventKind::TicketDecommissioned,
];

// ── entities (facts) ───────────────────────────────────────────────────────────

/// A running crew member (PLAN §3.1 `sessions`). Lifecycle = `created_at` +
/// `ended_at` (None = live). Everything else about the cog is derived or an event.
/// A worker/sailor binds to a `ticket`; a captain commands a `convoy` and carries no
/// ticket; a hand/standing singleton may have neither. The DB CHECKs enforce which.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub kind: CrewKind,
    pub ticket: Option<TicketKey>,
    pub convoy: Option<ConvoyKey>,
    pub worktree_path: String,
    pub tmux_session: String,
    pub harness_session_id: Option<String>,
    pub created_at: Timestamp,
    pub ended_at: Option<Timestamp>,
    /// The operator anchor (ex "park"): set = this cog must stop & hold; `heal` never respawns
    /// an anchored session. Cleared by weighing anchor. NULL = under way.
    pub anchored_at: Option<Timestamp>,
    /// The allied ship a lookout reviews; `None` for every other cog.
    pub ship: Option<ShipId>,
}

impl Session {
    /// Claude Code's transcript folder for this session: `~/.claude/projects/<cwd>`, where `<cwd>`
    /// is the worktree's real path (symlinks resolved) with every non-alphanumeric char → `-`.
    pub fn transcript_dir(&self) -> Option<std::path::PathBuf> {
        let home = std::env::var_os("HOME")?;
        let cwd = std::fs::canonicalize(&self.worktree_path)
            .unwrap_or_else(|_| std::path::PathBuf::from(&self.worktree_path));
        let encoded: String =
            cwd.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        Some(std::path::Path::new(&home).join(".claude/projects").join(encoded))
    }

    /// The transcript of the stored harness id — `None` for a pre-capture session (no stored id).
    pub fn transcript(&self) -> Option<std::path::PathBuf> {
        Some(self.transcript_dir()?.join(format!("{}.jsonl", self.harness_session_id.as_ref()?)))
    }
}

/// A crew member's latest self-report (PLAN §3.1 `reports`). Written via `fleetc
/// status` — the per-cog enum validates it at the write boundary — stored verbatim
/// (latest wins). reconcile reacts to `state`; full history lives in the event log
/// as `StatusReported`. `Deserialize` is omitted: constructed from rows + CLI args,
/// never parsed from JSON (the `cog` needed to widen `state` isn't in the payload).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub session: SessionId,
    pub state: CogState,
    pub last_action: Option<String>,
    pub reported_at: Timestamp,
}

/// The work order (PLAN §3.1 `tickets` = the board). Identity + edges + a cached
/// tracker mirror. Dispatch policy (auto_impl) lives on the `Order`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ticket {
    pub key: TicketKey,
    /// The one convoy the fleet drives it in: the one it was added to, else its epic's.
    pub convoy: Option<ConvoyKey>,
    pub held: bool,
    pub created_at: Timestamp,
    /// The domain holds a vector; the ledger encodes it as the `ticket_blocks` table.
    pub blocked_by: Vec<TicketKey>,
    // cached tracker mirror (observation + when):
    pub title: Option<String>,
    pub assignee: Option<String>,
    pub status: Option<TicketStatus>,
    pub synced_at: Option<Timestamp>,
}

/// A convoy (PLAN §8 2026-10-16) — the operator-curated grouping a captain commands.
/// Existence is an operator fact (`open` → active); completion is the captain's judgment
/// (`close` → `ended_at` set, which reconcile reads to reap the captain). Loosely coupled
/// to `Ticket.convoy`: the row drives captain staffing, the ticket field groups the work.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Convoy {
    pub key: ConvoyKey,
    /// Its short number (`#2`), in the order convoys were opened and never reused: a name to say
    /// in place of its epic key (fleetc takes `2` or `#2` wherever a convoy goes).
    #[serde(default)]
    pub no: i64,
    pub title: Option<String>,
    pub created_at: Timestamp,
    pub ended_at: Option<Timestamp>,    // None = active
    pub anchored_at: Option<Timestamp>, // Some = operator-anchored (captain held off relaunch)
    /// The ticket whose Done proves the convoy's outcome (`convoy open --goal`). Its critical path
    /// is the goal and every ticket of the convoy it waits on ([`upstream`]); `None`: no path.
    #[serde(default)]
    pub goal: Option<TicketKey>,
    /// Standing (`convoy open --standing`): fleet-wide work, never delivered. Its captain never closes
    /// it, and fleetd wakes none while it holds no open ticket.
    #[serde(default)]
    pub standing: bool,
    /// Delegated (`convoy open --delegation on`): the operator delegated the rulings on its confirmed
    /// escalations to its captain.
    #[serde(default)]
    pub delegation: bool,
}

/// The goal and every ticket it waits on, through the `board`'s blocker edges, whatever their
/// convoy: a convoy's own tickets among them are its critical path.
pub fn upstream(goal: &TicketKey, board: &[Ticket]) -> std::collections::HashSet<TicketKey> {
    let mut seen = std::collections::HashSet::from([goal.clone()]);
    let mut todo = vec![goal.clone()];
    while let Some(key) = todo.pop() {
        for b in board.iter().filter(|t| t.key == key).flat_map(|t| &t.blocked_by) {
            if seen.insert(b.clone()) {
                todo.push(b.clone());
            }
        }
    }
    seen
}

/// The `convoys`' critical paths: each goal and every ticket of its convoy it waits on.
pub fn critical_paths(convoys: &[Convoy], board: &[Ticket]) -> std::collections::HashSet<TicketKey> {
    convoys
        .iter()
        .filter_map(|c| c.goal.as_ref().map(|g| (c, upstream(g, board))))
        .flat_map(|(c, path)| board.iter().filter(move |t| t.convoy.as_ref() == Some(&c.key) && path.contains(&t.key)))
        .map(|t| t.key.clone())
        .collect()
}

/// A cog's work-packet — the composed read `fleetc packet` serves: the dispatch order, the
/// ship + its latest snapshot, the cached ticket, `open_blockers` — the ticket's blockers not
/// yet Done/Cancelled, which gate the merge (`ticket.blocked_by` lists every edge, landed ones
/// too) — and `approved_at`. A sailor reads this once at boot to decide its sweep without
/// re-assembling state from glab/jira. Each piece is optional.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Packet {
    pub order: Option<Order>,
    pub ship: Option<Ship>,
    pub snapshot: Option<ShipSnapshot>,
    pub ticket: Option<Ticket>,
    #[serde(default)]
    pub open_blockers: Vec<TicketKey>,
    /// When a sync first saw the ship fully approved. A push that resets its approvals keeps it:
    /// an MR approved once stays approved for how hard its review findings are pushed back.
    #[serde(default)]
    pub approved_at: Option<String>,
}

/// fleetd's dispatch verdict for a frontier (To Do) ticket — the absorbed `classify.py`. `None` on
/// a `ConvoyTicketView` means the ticket is past the frontier (not To Do → no dispatch decision).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Classification {
    Clean,   // every blocker terminal → dispatch, fork master
    Stacked, // one in-flight parent (an open MR to fork from), one level deep → dispatch stacked (#8)
    Blocked, // a dependency isn't ready (non-terminal, not a single forkable parent) → wait
    Hold,    // held off the frontier (the captain's groom-gate, or the operator)
    Ally,
}

/// A captain's convoy-scoped view — the composed read `fleetc context --convoy` serves. Each ticket
/// carries its `classification` (fleetd's dispatch verdict — the absorbed candidate+classify) +
/// `dispatched` (an order exists) so the captain dispatches `Clean && !dispatched`, holds what fails
/// its groom-gate, and closes the convoy when every ticket is terminal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConvoyView {
    pub convoy: ConvoyKey,
    /// The convoy's plan — what ties its tickets together (`convoy open --plan`); `None`: no plan.
    #[serde(default)]
    pub plan: Option<String>,
    /// The ticket whose Done proves the outcome; `None`: no goal, so no critical path.
    #[serde(default)]
    pub goal: Option<TicketKey>,
    /// Never delivered: the captain doesn't close it (`Convoy::standing`).
    #[serde(default)]
    pub standing: bool,
    #[serde(default)]
    pub delegation: bool,
    pub tickets: Vec<ConvoyTicketView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConvoyTicketView {
    pub key: TicketKey,
    pub status: Option<TicketStatus>,
    pub classification: Option<Classification>,
    pub dispatched: bool,
    pub live_cog: Option<CrewKind>,
    pub ship_state: Option<ShipState>,
    /// For a STACKED ticket: the ref to fork it off — its in-flight parent's branch (`origin/<branch>`).
    pub fork_from: Option<String>,
    /// The blockers not yet Done/Cancelled — what the ticket (and its ship) waits on.
    pub waiting_on: Vec<TicketKey>,
    /// Why it's held, when it is (the hold's reason; `""` when none was given).
    pub held: Option<String>,
    /// The operator works it by hand (`convoy add --hand`): dispatch it to a hand, not a worker.
    #[serde(default)]
    pub hand: bool,
    /// Its worker or sailor escalated, and no verdict judges that escalation yet: /fleet-inspect it.
    #[serde(default)]
    pub inspect: bool,
    #[serde(default)]
    pub confirmed: bool,
    /// On the convoy's critical path: the goal, or a ticket it waits on.
    #[serde(default)]
    pub critical: bool,
    #[serde(default)]
    pub ally: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approvals { pub current: i64, pub required: i64 }

impl Approvals {
    /// Fully approved: at least one approval, and all that are required.
    pub fn met(&self) -> bool {
        self.current > 0 && self.current >= self.required
    }
}

/// An MR — one of our ships or an ally's (the armada). Stable facts only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ship {
    pub id: ShipId,
    pub ticket: Option<TicketKey>, // None for allied ships
    pub iid: i64,                  // the forge's MR number
    pub url: String,
    pub target: String,
    /// The MR's head (source) branch — what a stacked child forks off.
    pub source: String,
    pub pilot: String,             // author — ours vs allied differentiator
    pub created_at: Timestamp,
    pub ended_at: Option<Timestamp>,
    /// The ship-snapshot fingerprint the last sailor was dispatched against (the cold-loop
    /// change-detector). `None` = never dispatched → the first sweep always fires.
    pub swept: Option<String>,
    /// The `head_sha` the last lookout reviewed (the review cold-loop change-detector).
    /// `None` = never reviewed → the first review always fires.
    pub reviewed: Option<String>,
    /// Red pipelines its worker was woken on (trial rounds): at `trial_rounds`, it escalates.
    pub trials: u64,
    /// Sailor sweeps launched on it — a review round each. At 10 its sailor escalates.
    #[serde(default)]
    pub rounds: i64,
}

/// The churny forge mirror (1:1 with a `Ship`). Re-synced; stale past `synced_at`.
/// Points one-way at the ship; `Ship` knows nothing about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShipSnapshot {
    pub ship: ShipId,
    pub title: String,
    pub state: ShipState,
    pub head_sha: String,
    pub has_conflicts: bool,
    pub open_threads: i64,
    /// Every review thread, resolved or not (`open_threads` of them still open).
    #[serde(default)]
    pub total_threads: i64,
    #[serde(default)]
    pub notes: i64,
    pub approvals: Approvals,
    pub armed: bool,
    pub on_merge_train: bool,
    pub pipeline: Option<PipelineStatus>,
    /// The MRs declared as blocking it that haven't merged (`sync_blocks` keeps them in step).
    #[serde(default)]
    pub blocked_by: Vec<i64>,
    /// GitLab's authoritative merge-readiness (`detailed_merge_status`): `mergeable`,
    /// `conflict`, `need_rebase`, `ci_must_pass`, `discussions_not_resolved`, `not_approved`, …
    /// An OPEN, GitLab-evolving vocabulary (unlike the closed `state`/`pipeline` sets), so it's a
    /// pass-through String, not a CHECK'd enum — the sailor matches the handful it acts on. The
    /// single "why can't this merge" signal that drives the land decision. `None` = not synced.
    pub merge_status: Option<String>,
    pub synced_at: Timestamp,
}

/// Read-layer view-model — the ONLY place `Ship` + snapshot couple. Never a table. `fleetc ship`
/// returns it, with the ref `git fetch origin <fetch_ref>` gets the MR's head by (any author's MR).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShipView {
    pub ship: Ship,
    pub snapshot: Option<ShipSnapshot>,
    pub fetch_ref: String,
    /// The fleet dispatched its ticket (an order): one of our MRs, not an ally's.
    #[serde(default)]
    pub ours: bool,
}

/// `fleetc crossings` — what a lookout's crossing check holds an MR against: the paths it changes,
/// and each of our open tickets beside it (in an active convoy, or carried by one of our MRs), with
/// the ticket's text and what its own MR, if any, shares with this one. Read-layer, never a table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Crossings {
    pub iid: i64,
    pub title: String,
    pub paths: Vec<String>,
    pub tickets: Vec<Crossing>,
}

/// One of our open tickets, beside the MR under review.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Crossing {
    pub key: TicketKey,
    pub title: String,
    pub status: Option<TicketStatus>,
    pub convoy: Option<ConvoyKey>,
    /// Its open MR, if any.
    pub iid: Option<i64>,
    pub branch: Option<String>,
    /// The paths both MRs change.
    pub shared_paths: Vec<String>,
    /// The folders both MRs change files in (a file's folder, to three levels), beyond the shared
    /// paths: the same crate or module, touched apart.
    pub shared_folders: Vec<String>,
    /// The ticket's text as the tracker holds it (its goal and acceptance criteria). Left out of a
    /// brief answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// A ship as the **forge** reports it (a `Forge` port DTO) — facts + mirror fields
/// together, *before* we assign our internal `ShipId`. The sync splits it into a
/// `Ship` (facts) + a `ShipSnapshot` (mirror), assigning/looking up the id by `iid`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForgeShip {
    pub iid: i64,
    pub url: String,
    pub target: String,
    pub source: String,
    pub pilot: String,
    pub ticket: Option<TicketKey>,
    pub title: String,
    pub state: ShipState,
    pub head_sha: String,
    pub has_conflicts: bool,
    pub open_threads: i64,
    /// Every review thread, resolved or not (`open_threads` of them still open).
    #[serde(default)]
    pub total_threads: i64,
    #[serde(default)]
    pub notes: i64,
    pub approvals: Approvals,
    pub armed: bool,
    pub on_merge_train: bool,
    pub pipeline: Option<PipelineStatus>,
    /// The MRs declared as blocking it that haven't merged (`sync_blocks` keeps them in step).
    #[serde(default)]
    pub blocked_by: Vec<i64>,
    /// GitLab's `detailed_merge_status` — the merge-readiness signal (see `ShipSnapshot::merge_status`).
    pub merge_status: Option<String>,
}

/// An MR's review surface, computed fresh from the discussions endpoint (a `Forge` port
/// DTO). Two complementary filters over the same fetch: `open_threads` = the merge-blocking
/// count (notes resolvable AND not resolved AND not system); `floating_notes` = the
/// non-resolvable, non-system notes the count excludes (a reviewer HOLD / summary that gates
/// approval, not merge). Replaces the bash `mr-open-threads` + `mr-floating-notes` pair.
/// A new MR as the fleet asks the forge to open it (`Forge::open_mr`). The forge adapter maps it
/// onto its own CLI; squash is the fleet's policy (set here on GitLab, at merge on GitHub).
#[derive(Debug, Clone, PartialEq)]
pub struct MrDraft {
    pub source: String,
    pub target: String,
    pub title: String,
    pub description: String,
    pub draft: bool,
}

/// An MR's CI, as `fleetc ci` reports it: the overall status and each failed job with the tail of
/// its log — what fleet-repair classifies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CiReport {
    pub status: Option<PipelineStatus>,
    pub failed: Vec<FailedJob>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FailedJob {
    pub name: String,
    pub url: String,
    /// What diagnoses the job: its log's failure lines, then its tail (ANSI colour stripped).
    pub log_excerpt: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewState {
    pub open_threads: i64,
    /// Every review thread, resolved or not (`open_threads` of them still open).
    #[serde(default)]
    pub total_threads: i64,
    /// The threads fleet-parley answers: each open (unresolved, merge-blocking) one, and each
    /// resolved one with a reply since the pilot's last note (`resolved`, its `tail` the reply).
    #[serde(default)]
    pub threads: Vec<ReviewThread>,
    pub floating_notes: Vec<ReviewNote>,
    #[serde(default)]
    pub notes: i64,
}

impl ReviewState {
    pub fn replied_since(mut self, since: Option<&str>) -> Self {
        for t in self.threads.iter_mut().filter(|t| t.resolved) {
            t.tail.retain(|n| since.is_none_or(|s| n.created_at.as_str() > s));
        }
        self.threads.retain(|t| !t.resolved || !t.tail.is_empty());
        self
    }
}

/// One review thread: where it points and what its opening comment says.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewThread {
    /// The forge's thread id (GitLab discussion id, GitHub review-thread node id) — what
    /// `fleetc reply --thread` takes.
    pub id: String,
    pub path: Option<String>,
    pub line: Option<i64>,
    pub author: Option<String>,
    pub body: String,
    #[serde(default)]
    pub resolved: bool,
    #[serde(default)]
    pub tail: Vec<ReviewNote>,
}

pub fn unanswered(mut notes: Vec<ReviewNote>, pilot: &str) -> Vec<ReviewNote> {
    notes.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    let answered = notes.iter().rposition(|n| n.author.as_deref() == Some(pilot)).map_or(0, |i| i + 1);
    notes.split_off(answered)
}

/// One review note — content only; detection here, judgment at the caller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewNote {
    pub id: i64,
    pub author: Option<String>,
    pub created_at: String,
    pub body: String,
}

/// A ticket as the **tracker** reports it (a `Tracker` port DTO) — the Jira-sourced
/// fields only. The sync upserts these into `tickets` while PRESERVING our own
/// `held` + `created_at` (those are the factory's, not the tracker's).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackerTicket {
    pub key: TicketKey,
    pub title: String,
    pub status: TicketStatus,
    pub assignee: Option<String>,
    pub convoy: Option<ConvoyKey>,
    pub blocked_by: Vec<TicketKey>,
    #[serde(default)]
    pub labels: Vec<String>,
}

impl TrackerTicket {
    pub fn has(&self, label: TicketLabel) -> bool {
        self.labels.iter().any(|l| l == label.as_str())
    }
}

/// A tracker label the line reads — one meaning, whatever the tracker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketLabel {
    /// Filed for a proposal, until the operator accepts it.
    Proposed,
    /// A question for the product owner: a hand works it, never a worker.
    ProductOwner,
}

impl TicketLabel {
    pub fn as_str(self) -> &'static str {
        match self {
            TicketLabel::Proposed => "fleet-proposed",
            TicketLabel::ProductOwner => "product-owner",
        }
    }
}

/// A link between two tickets, as `fleetc ticket block|relate` writes it. `BlockedBy` gates the line
/// (dispatch, merge); `Relates` only points one at the other, both ways, and the fleet never acts on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketLink {
    BlockedBy,
    Relates,
    /// "`key` duplicates `other`".
    Duplicates,
    /// A link type of the tracker's own, by its name (Jira: "Work item split", "Documentation"):
    /// "`key` <its outward verb> `other`". The fleet never acts on it.
    Named(String),
}

/// One of a ticket's links of a type the fleet doesn't act on, as the ticket reads it: "split to",
/// "is documented by", … and the ticket at its other end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedLink {
    pub verb: String,
    pub other: TicketKey,
}

/// A ticket's full text, as `fleetc ticket <KEY>` shows it: the board facts plus its type
/// (`story`, `bug`, `task`, `epic`, …) and its description.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TicketDetail {
    pub ticket: TrackerTicket,
    pub kind: String,
    pub description: String,
    /// The tickets it relates to (`TicketLink::Relates`): shown, never acted on.
    #[serde(default)]
    pub related: Vec<TicketKey>,
    /// The tickets it duplicates (`TicketLink::Duplicates`).
    #[serde(default)]
    pub duplicates: Vec<TicketKey>,
    /// Its links of the tracker's own types (`TicketLink::Named`).
    #[serde(default)]
    pub links: Vec<NamedLink>,
    /// Its components, story points, priority, fix versions and open sprints, where the tracker
    /// keeps them.
    #[serde(default)]
    pub components: Vec<String>,
    #[serde(default)]
    pub points: Option<u32>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub fix_versions: Vec<String>,
    #[serde(default)]
    pub sprints: Vec<String>,
    /// The fleet's hold on it, from the ledger (not the tracker): the reason, `""` when none was
    /// given; `None` when it isn't held.
    #[serde(default)]
    pub held: Option<String>,
    /// Where a person opens it: a URL (Jira) or a file path (the filesystem tracker).
    #[serde(default)]
    pub location: String,
}

/// A new ticket, as `fleetc ticket new` asks the tracker to create it. It starts in To Do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TicketDraft {
    pub title: String,
    pub kind: String,
    pub description: String,
    pub convoy: Option<ConvoyKey>,
    pub blocked_by: Vec<TicketKey>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub components: Vec<String>,
    #[serde(default)]
    pub points: Option<u32>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub fix_versions: Vec<String>,
}

/// A ticket's fields as `fleetc ticket edit` sets them, apart from its description: each one left
/// out stays as it is. `components` and `fix_versions` replace the whole set; `labels` are added.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TicketFields {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub components: Option<Vec<String>>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub points: Option<u32>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub fix_versions: Option<Vec<String>>,
}

impl TicketFields {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AmendmentOutcome {
    Applied,
    Refused,
    Replaced,
}

impl AmendmentOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            AmendmentOutcome::Applied => "applied",
            AmendmentOutcome::Refused => "refused",
            AmendmentOutcome::Replaced => "replaced",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [AmendmentOutcome::Applied, AmendmentOutcome::Refused, AmendmentOutcome::Replaced].into_iter().find(|o| o.as_str() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Amendment {
    pub id: AmendmentId,
    pub from_ticket: TicketKey,
    pub ticket: TicketKey,
    pub edit: String,
    pub threads: Vec<String>,
    pub base: String,
    pub created_at: Timestamp,
    pub referred: Option<String>,
    pub ended_at: Option<Timestamp>,
    pub outcome: Option<AmendmentOutcome>,
    pub reason: Option<String>,
}

/// Work a cog found mid-ticket that isn't its own, held for the operator (or the admiral) to accept
/// or drop. A new ticket is filed when proposed, labelled `fleet-proposed` and outside any convoy, and
/// held as an existing one; accept makes it official, drop cancels it. Open while `ended_at` is
/// `None`; `accepted_as` names the ticket it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Proposal {
    pub id: ProposalId,
    /// The ticket the proposing cog was working (a new ticket's default convoy).
    pub from_ticket: Option<TicketKey>,
    pub proposed: Proposed,
    pub created_at: Timestamp,
    pub ended_at: Option<Timestamp>,
    pub accepted_as: Option<TicketKey>,
}

/// What a proposal asks for: a new ticket, drafted to file; or an existing one to take on, and why.
/// Either way it carries the convoy it lands in on accept — the proposing ticket's, unless named.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Proposed {
    New(TicketDraft),
    Existing { ticket: TicketKey, why: String, convoy: Option<ConvoyKey> },
}

impl Proposed {
    /// The convoy it lands in on accept: a new ticket is filed into it, an existing one joins it.
    pub fn convoy(&self) -> Option<&ConvoyKey> {
        match self {
            Proposed::New(d) => d.convoy.as_ref(),
            Proposed::Existing { convoy, .. } => convoy.as_ref(),
        }
    }
    fn convoy_mut(&mut self) -> &mut Option<ConvoyKey> {
        match self {
            Proposed::New(d) => &mut d.convoy,
            Proposed::Existing { convoy, .. } => convoy,
        }
    }
    /// Land it in `convoy` when given (the accepter's pick), else keep its own.
    pub fn override_convoy(&mut self, convoy: Option<ConvoyKey>) {
        if convoy.is_some() {
            *self.convoy_mut() = convoy;
        }
    }
}

/// A verdict on a cog's escalation (/fleet-inspect): CONFIRM — it stands, the operator's to
/// rule; REFUTE — its way out was in reach, and was sent to the cog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Confirm,
    Refute,
}

/// One inspection of a cog's escalation: the case it judged (and the report that stood then), the
/// verdict, and the verdict's text (/fleet-inspect's template). The latest per case counts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Inspection {
    pub session: SessionId,
    /// The case it judged. `None` only for a verdict older than cases that no case took in.
    pub case: Option<CaseId>,
    pub reported_at: Timestamp,
    pub verdict: Verdict,
    pub body: String,
    pub inspected_at: Timestamp,
}

impl Inspection {
    /// This verdict judges that case: the escalation as it stands, not an earlier one.
    pub fn judges(&self, c: &Case) -> bool {
        self.case.as_ref() == Some(&c.id)
    }

    /// The verdict's headline, the template's first line without its label.
    pub fn headline(&self) -> &str {
        self.line("**Verdict:**").unwrap_or(self.verdict.as_str())
    }

    /// The verdict's recommendation: a REFUTE's way out, a CONFIRM's "operator's ruling".
    pub fn recommendation(&self) -> Option<&str> {
        self.line("- **Recommendation:**")
    }

    /// A CONFIRM's prepared part: the in-lane steps that go to the cog with the ruling. `None` when
    /// the verdict has none ("none", or no such line). Its continuation lines (indented) included.
    pub fn prepared(&self) -> Option<String> {
        let mut lines = self.body.lines().skip_while(|l| !l.trim_start().starts_with("- **Prepared:**"));
        let first = lines.next()?.trim_start().strip_prefix("- **Prepared:**")?.trim();
        let rest = lines.take_while(|l| l.starts_with(char::is_whitespace) && !l.trim().is_empty());
        let text = std::iter::once(first).chain(rest.map(str::trim)).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n");
        (!text.is_empty() && !text.eq_ignore_ascii_case("none")).then_some(text)
    }

    fn line(&self, label: &str) -> Option<&str> {
        self.body.lines().find_map(|l| l.trim_start().strip_prefix(label.trim_start())).map(str::trim)
    }
}

/// An escalation, start to finish: a worker's or sailor's escalation (raised), the lookout's
/// verdict on it (inspected), and the operator's ruling (ruled). Until it's answered (a REFUTE's
/// way out, or a ruling), another escalation from its cog joins it, whatever its wording, so it
/// isn't judged twice; once answered, another escalation is a new case. It settles when its cog
/// reports anything else. A ruling made with no escalation behind it is a case with no cog, settled at
/// once. The cases of a convoy are its precedent: a cog reads them before it escalates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Case {
    pub id: CaseId,
    pub ticket: TicketKey,
    /// The ticket's convoy (the one it was added to, else its epic's), read now: whose cases it is
    /// among. A case follows its ticket into another convoy.
    pub convoy: Option<ConvoyKey>,
    /// The escalated cog's session and kind; `None` for a ruling with no escalation.
    pub session: Option<SessionId>,
    pub cog: Option<CrewKind>,
    /// What the cog escalated (its report's `last_action`), or the ruling's question.
    pub question: String,
    pub raised_at: Timestamp,
    /// The reports that raised it: one sent while it awaited its answer counts here.
    pub reports: i64,
    pub ruling: Option<Ruling>,
    pub recommendation: Option<Recommendation>,
    pub settled_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recommendation {
    pub body: String,
    pub recommended_at: Timestamp,
}

/// The answer to a case: the question in general terms, so a later case can cite it, the answer,
/// and who ruled.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ruling {
    pub question: String,
    pub answer: String,
    pub ruled_at: Timestamp,
    #[serde(default)]
    pub by: Ruler,
}

/// A review finding's severity, as the lookout posts it (`fleetc review-post --thread --severity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity { MustFix, ShouldFix, Nit, Held }

/// How a sailor settled one review thread (`fleetc reply --disposition`): the contract's six buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition { Fixed, AlreadySatisfied, Refuted, Declined, Blocked, Deferred }

/// One outcome a cog recorded on an MR's thread: a lookout's finding, or a sailor's disposition of
/// another reviewer's. `reviewer` is the thread's opener (`None` for our own finding).
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub session: SessionId,
    pub iid: i64,
    pub thread: String,
    pub bucket: OutcomeBucket,
    pub reviewer: Option<String>,
    pub at: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeBucket {
    Finding(Severity),
    Disposition(Disposition),
}

macro_rules! snake {
    ($t:ty { $($v:ident => $s:literal),+ $(,)? }) => {
        impl $t {
            pub const ALL: &'static [$t] = &[$(<$t>::$v),+];
            pub fn as_str(&self) -> &'static str {
                match self { $(<$t>::$v => $s),+ }
            }
            pub fn parse(s: &str) -> Option<Self> {
                match s { $($s => Some(<$t>::$v),)+ _ => None }
            }
        }
    };
}
snake!(Severity { MustFix => "must_fix", ShouldFix => "should_fix", Nit => "nit", Held => "held" });
snake!(Disposition { Fixed => "fixed", AlreadySatisfied => "already_satisfied", Refuted => "refuted", Declined => "declined", Blocked => "blocked", Deferred => "deferred" });

impl Disposition {
    /// The contract's reply prefix: `fixed`, `rejected-with-reason:` (the three noise buckets), or
    /// `deferred-to-ticket:`; a blocked thread stays open with its question, unprefixed.
    pub fn prefix(&self) -> Option<&'static str> {
        match self {
            Disposition::Fixed => Some("fixed"),
            Disposition::AlreadySatisfied | Disposition::Refuted | Disposition::Declined => Some("rejected-with-reason:"),
            Disposition::Deferred => Some("deferred-to-ticket:"),
            Disposition::Blocked => None,
        }
    }
}

/// Who ruled: the operator, or a delegated convoy's captain on its own judgment (its admiral, before).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ruler {
    #[default]
    Operator,
    Admiral,
    Captain,
}

/// The project's memory: the operator's standing decisions, kept in the ledger. Written only through
/// `fleetc memory set`, in this shape as TOML (`[[refused]]`, `[[ruling]]`); read through fleetc.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Memory {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<Refused>,
    #[serde(default, rename = "ruling", skip_serializing_if = "Vec::is_empty")]
    pub rulings: Vec<StandingRuling>,
}

/// What no MR may build, ours or an ally's: every lookout refuses a match.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refused {
    pub id: String,
    pub what: String,
    pub why: String,
    pub ruling: String,
}

/// How every cog answers a situation that keeps coming back: `fleetc escalations` shows it before any
/// case, so none is escalated again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandingRuling {
    pub id: String,
    pub when: String,
    pub then: String,
    pub why: String,
    pub ruling: String,
}

impl Memory {
    /// Each entry whole: an `id` of lowercase letters, digits and dashes, used once across both
    /// lists, and every field said.
    pub fn validate(&self) -> anyhow::Result<()> {
        let mut ids = std::collections::HashSet::new();
        let refused = self.refused.iter().map(|r| (&r.id, vec![("what", &r.what), ("why", &r.why), ("ruling", &r.ruling)]));
        let rulings = self.rulings.iter().map(|r| (&r.id, vec![("when", &r.when), ("then", &r.then), ("why", &r.why), ("ruling", &r.ruling)]));
        for (id, fields) in refused.chain(rulings) {
            anyhow::ensure!(
                !id.is_empty() && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "id {id:?}: lowercase letters, digits and dashes only"
            );
            anyhow::ensure!(ids.insert(id), "id {id:?} is used twice");
            for (field, text) in fields {
                anyhow::ensure!(!text.trim().is_empty(), "{id}: its {field} is empty");
            }
        }
        Ok(())
    }
}

impl Case {
    /// Where the case stands, given its latest verdict: `open` (not inspected yet), `refuted` (its
    /// way out went to the cog), `confirmed` (awaiting a ruling), `ruled`, `unruled` (its cog moved
    /// on with no ruling recorded), or `withdrawn` (its cog moved on before an inspection).
    pub fn outcome(&self, verdict: Option<Verdict>) -> &'static str {
        match (self.ruling.is_some(), verdict, self.settled_at.is_some()) {
            (true, _, _) => "ruled",
            (false, Some(Verdict::Refute), _) => "refuted",
            (false, Some(Verdict::Confirm), false) => "confirmed",
            (false, Some(Verdict::Confirm), true) => "unruled",
            (false, None, false) => "open",
            (false, None, true) => "withdrawn",
        }
    }
}

/// The CDC change-log entry (PLAN §3.1 `events`). Appended in the same txn as the
/// mutation it records. `TickRan` events carry the version-span in `payload`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub seq: Seq,
    pub created_at: Timestamp,
    pub kind: EventKind,
    pub entity_kind: EntityKind,
    pub entity_ref: String, // stringified id/key (polymorphic)
    pub payload: serde_json::Value,
}

/// A dispatch order — the queue (operational intent). Its builder is due until a cog starts on
/// the ticket (`builder_due`); `auto_impl` defaults true.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Order {
    pub ticket: TicketKey,
    pub auto_impl: bool,   // true = worker · false = hand
    pub fork_from: String,
    pub ac_summary: String,
    pub park_at: Option<String>,
    /// Worktree the crew runs in. Materialised by the producer at dispatch (like the
    /// captain's /fleet-berth); reconcile reads it at spawn and never creates it.
    pub worktree_path: Option<String>,
    pub created_at: Timestamp,
}

impl Order {
    /// A builder is due: no cog among the ticket's `sessions` started since the order was
    /// dispatched (or re-dispatched by `fleetc rework`) — so the ticket waits for one, whatever
    /// MR it already has.
    pub fn builder_due(&self, sessions: &[Session]) -> bool {
        let at = |t: &str| time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok();
        let ordered = at(&self.created_at);
        sessions.iter().all(|s| match (at(&s.created_at), ordered) {
            (Some(started), Some(ordered)) => started < ordered,
            _ => s.created_at < self.created_at, // unparseable (test fixtures): compare as text
        })
    }
}

// ── SQL string mapping for the CHECK-constrained enums ──────────────────────────
// Pure string forms (match the serde snake_case). The `ledger` adapter uses these
// to map enum ↔ TEXT; `domain` stays free of any sqlite dependency.

impl Ruler {
    pub fn as_str(&self) -> &'static str {
        match self {
            Ruler::Operator => "operator",
            Ruler::Admiral => "admiral",
            Ruler::Captain => "captain",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "operator" => Some(Self::Operator),
            "admiral" => Some(Self::Admiral),
            "captain" => Some(Self::Captain),
            _ => None,
        }
    }
}

impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Confirm => "confirm",
            Verdict::Refute => "refute",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "confirm" => Some(Self::Confirm),
            "refute" => Some(Self::Refute),
            _ => None,
        }
    }
}

impl CrewKind {
    pub const ALL: [CrewKind; 8] = [
        CrewKind::Worker,
        CrewKind::Sailor,
        CrewKind::Hand,
        CrewKind::Captain,
        CrewKind::Lookout,
        CrewKind::Admiral,
        CrewKind::Boatswain,
        CrewKind::Navigator,
    ];
    pub fn as_str(&self) -> &'static str {
        match self {
            CrewKind::Worker => "worker",
            CrewKind::Sailor => "sailor",
            CrewKind::Hand => "hand",
            CrewKind::Captain => "captain",
            CrewKind::Lookout => "lookout",
            CrewKind::Admiral => "admiral",
            CrewKind::Boatswain => "boatswain",
            CrewKind::Navigator => "navigator",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "worker" => Some(Self::Worker),
            "sailor" => Some(Self::Sailor),
            "hand" => Some(Self::Hand),
            "captain" => Some(Self::Captain),
            "lookout" => Some(Self::Lookout),
            "admiral" => Some(Self::Admiral),
            "boatswain" => Some(Self::Boatswain),
            "navigator" => Some(Self::Navigator),
            _ => None,
        }
    }
}

impl WorkerState {
    pub fn as_str(&self) -> &'static str {
        match self {
            WorkerState::Started => "started",
            WorkerState::Implementing => "implementing",
            WorkerState::Trials => "trials",
            WorkerState::Review => "review",
            WorkerState::Waiting => "waiting",
            WorkerState::Concluded => "concluded",
            WorkerState::Escalated => "escalated",
            WorkerState::Anchored => "anchored",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "started" => Some(Self::Started),
            "implementing" => Some(Self::Implementing),
            "trials" => Some(Self::Trials),
            "review" => Some(Self::Review),
            "waiting" => Some(Self::Waiting),
            "concluded" => Some(Self::Concluded),
            "escalated" => Some(Self::Escalated),
            "anchored" => Some(Self::Anchored),
            _ => None,
        }
    }
}

impl SailorState {
    pub fn as_str(&self) -> &'static str {
        match self {
            SailorState::Sleeping => "sleeping",
            SailorState::Escalated => "escalated",
            SailorState::Anchored => "anchored",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "sleeping" => Some(Self::Sleeping),
            "escalated" => Some(Self::Escalated),
            "anchored" => Some(Self::Anchored),
            _ => None,
        }
    }
}

impl HandState {
    pub fn as_str(&self) -> &'static str {
        match self {
            HandState::Awaiting => "awaiting",
            HandState::Implementing => "implementing",
            HandState::Concluded => "concluded",
            HandState::Done => "done",
            HandState::Anchored => "anchored",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "awaiting" => Some(Self::Awaiting),
            "implementing" => Some(Self::Implementing),
            "concluded" => Some(Self::Concluded),
            "done" => Some(Self::Done),
            "anchored" => Some(Self::Anchored),
            _ => None,
        }
    }
}

impl LookoutState {
    pub fn as_str(&self) -> &'static str {
        match self {
            LookoutState::Reviewed => "reviewed",
            LookoutState::Escalated => "escalated",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "reviewed" => Some(Self::Reviewed),
            "escalated" => Some(Self::Escalated),
            _ => None,
        }
    }
}

impl CaptainState {
    pub fn as_str(&self) -> &'static str {
        match self {
            CaptainState::Done => "done",
            CaptainState::Escalated => "escalated",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "done" => Some(Self::Done),
            "escalated" => Some(Self::Escalated),
            _ => None,
        }
    }
}

impl AdmiralState {
    pub fn as_str(&self) -> &'static str {
        match self {
            AdmiralState::Escalated => "escalated",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "escalated" => Some(Self::Escalated),
            _ => None,
        }
    }
}

impl BoatswainState {
    pub fn as_str(&self) -> &'static str {
        match self {
            BoatswainState::Done => "done",
            BoatswainState::Escalated => "escalated",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "done" => Some(Self::Done),
            "escalated" => Some(Self::Escalated),
            _ => None,
        }
    }
}

impl NavigatorState {
    pub fn as_str(&self) -> &'static str {
        match self {
            NavigatorState::Done => "done",
            NavigatorState::Escalated => "escalated",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "done" => Some(Self::Done),
            "escalated" => Some(Self::Escalated),
            _ => None,
        }
    }
}

impl CogState {
    /// Which cog this state belongs to (the enum variant carries it).
    pub fn cog(&self) -> CrewKind {
        match self {
            CogState::Worker(_) => CrewKind::Worker,
            CogState::Sailor(_) => CrewKind::Sailor,
            CogState::Hand(_) => CrewKind::Hand,
            CogState::Captain(_) => CrewKind::Captain,
            CogState::Lookout(_) => CrewKind::Lookout,
            CogState::Admiral(_) => CrewKind::Admiral,
            CogState::Boatswain(_) => CrewKind::Boatswain,
            CogState::Navigator(_) => CrewKind::Navigator,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            CogState::Worker(s) => s.as_str(),
            CogState::Sailor(s) => s.as_str(),
            CogState::Hand(s) => s.as_str(),
            CogState::Captain(s) => s.as_str(),
            CogState::Lookout(s) => s.as_str(),
            CogState::Admiral(s) => s.as_str(),
            CogState::Boatswain(s) => s.as_str(),
            CogState::Navigator(s) => s.as_str(),
        }
    }
    /// Widen a stored string back to a typed state, given the session's cog. The cog
    /// selects the vocabulary — the same string can be valid for one cog, not another.
    pub fn parse(cog: CrewKind, s: &str) -> Option<Self> {
        match cog {
            CrewKind::Worker => WorkerState::parse(s).map(CogState::Worker),
            CrewKind::Sailor => SailorState::parse(s).map(CogState::Sailor),
            CrewKind::Hand => HandState::parse(s).map(CogState::Hand),
            CrewKind::Captain => CaptainState::parse(s).map(CogState::Captain),
            CrewKind::Lookout => LookoutState::parse(s).map(CogState::Lookout),
            CrewKind::Admiral => AdmiralState::parse(s).map(CogState::Admiral),
            CrewKind::Boatswain => BoatswainState::parse(s).map(CogState::Boatswain),
            CrewKind::Navigator => NavigatorState::parse(s).map(CogState::Navigator),
        }
    }
    /// The states a cog may report, in the order a cog meets them.
    pub fn names(cog: CrewKind) -> Vec<&'static str> {
        const ALL: [&str; 12] =
            ["started", "awaiting", "implementing", "trials", "review", "waiting", "concluded", "reviewed", "sleeping", "done", "escalated", "anchored"];
        ALL.into_iter().filter(|s| Self::parse(cog, s).is_some()).collect()
    }
    /// A builder's happy terminal — MR open + reviewed, ready to hand to a sailor.
    pub fn is_concluded(&self) -> bool {
        matches!(self, CogState::Worker(WorkerState::Concluded) | CogState::Hand(HandState::Concluded))
    }
    /// A cold cog's clean finish — a sailor swept (`sleeping`), a captain `done`, the lookout
    /// `reviewed` — now idling. The self-reported counterpart to a Dead process: reconcile stands it
    /// down (graceful reap) so its trigger re-launches on the next change. `claude --agent` does not self-exit,
    /// so this report — not a dead tmux — is what signals the clean finish.
    pub fn is_done(&self) -> bool {
        matches!(
            self,
            CogState::Sailor(SailorState::Sleeping)
                | CogState::Captain(CaptainState::Done)
                | CogState::Navigator(NavigatorState::Done)
                | CogState::Boatswain(BoatswainState::Done)
                | CogState::Lookout(LookoutState::Reviewed)
        )
    }
    /// The cog escalated: it stopped for a ruling it can't make.
    pub fn is_escalated(&self) -> bool {
        matches!(
            self,
            CogState::Worker(WorkerState::Escalated)
                | CogState::Sailor(SailorState::Escalated)
                | CogState::Captain(CaptainState::Escalated)
                | CogState::Lookout(LookoutState::Escalated)
                | CogState::Admiral(AdmiralState::Escalated)
                | CogState::Boatswain(BoatswainState::Escalated)
                | CogState::Navigator(NavigatorState::Escalated)
        )
    }
    /// A DELIBERATE non-terminal hold (a wait on blockers, a pipeline or a review, an anchor).
    /// reconcile must not heal or stand down a cog reporting this even when its liveness is Dead —
    /// it stopped on purpose. An escalation isn't one: a dead escalated cog is healed in place.
    pub fn is_paused(&self) -> bool {
        matches!(
            self,
            CogState::Worker(WorkerState::Trials | WorkerState::Review | WorkerState::Waiting | WorkerState::Anchored)
                | CogState::Sailor(SailorState::Anchored)
                | CogState::Hand(HandState::Anchored)
        )
    }
}

/// Serialize as the bare string (`"concluded"`) for the context/event JSON — the
/// cog is already implied by the session the report hangs off.
impl Serialize for CogState {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> std::result::Result<S::Ok, S::Error> {
        ser.serialize_str(self.as_str())
    }
}

impl TicketStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TicketStatus::Todo => "todo",
            TicketStatus::Blocked => "blocked",
            TicketStatus::InProgress => "in_progress",
            TicketStatus::InQa => "in_qa",
            TicketStatus::Done => "done",
            TicketStatus::Cancelled => "cancelled",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "todo" => Some(Self::Todo),
            "blocked" => Some(Self::Blocked),
            "in_progress" => Some(Self::InProgress),
            "in_qa" => Some(Self::InQa),
            "done" => Some(Self::Done),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

impl ShipState {
    pub fn as_str(&self) -> &'static str {
        match self {
            ShipState::Draft => "draft",
            ShipState::Open => "open",
            ShipState::Merged => "merged",
            ShipState::Closed => "closed",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "draft" => Some(Self::Draft),
            "open" => Some(Self::Open),
            "merged" => Some(Self::Merged),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }
}

impl PipelineStatus {
    /// It has stopped: passed, failed, canceled, or held on a manual job.
    pub fn finished(&self) -> bool {
        *self != PipelineStatus::Running
    }
    /// It passed: every job that runs on its own went green (`manual`: only manual ones are left).
    pub fn passed(&self) -> bool {
        matches!(self, PipelineStatus::Success | PipelineStatus::Manual)
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            PipelineStatus::Running => "running",
            PipelineStatus::Success => "success",
            PipelineStatus::Failed => "failed",
            PipelineStatus::Canceled => "canceled",
            PipelineStatus::Manual => "manual",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "running" => Some(Self::Running),
            "success" => Some(Self::Success),
            "failed" => Some(Self::Failed),
            "canceled" => Some(Self::Canceled),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}

impl EntityKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            EntityKind::Session => "session",
            EntityKind::Ticket => "ticket",
            EntityKind::Ship => "ship",
            EntityKind::Escalation => "escalation",
            EntityKind::Ticker => "ticker",
            EntityKind::Convoy => "convoy",
            EntityKind::Lookout => "lookout",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "session" => Some(Self::Session),
            "ticket" => Some(Self::Ticket),
            "ship" => Some(Self::Ship),
            "escalation" => Some(Self::Escalation),
            "ticker" => Some(Self::Ticker),
            "convoy" => Some(Self::Convoy),
            "lookout" => Some(Self::Lookout),
            _ => None,
        }
    }
}

/// Default liveness thresholds (seconds). The *defaults*; the running values are
/// injected from config (fleetd), so they change without a recompile.
pub const GROOM_ROUNDS: u64 = 2;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct LinePolicy {
    pub captain_sleep_secs: u64,
    pub navigator_sleep_secs: u64,
    pub review_settle_secs: u64,
    pub boatswains: i64,
    pub lookouts: i64,
    pub self_lookouts: i64,
    pub workers: i64,
    pub sailors: i64,
    pub priority: Vec<i64>,
    pub review_rounds: u64,
    pub trial_rounds: u64,
    pub max_rulings: u64,
}

impl Default for LinePolicy {
    fn default() -> Self {
        Self {
            captain_sleep_secs: 900,
            navigator_sleep_secs: 3600,
            review_settle_secs: 300,
            boatswains: 10,
            lookouts: 3,
            self_lookouts: -1,
            workers: -1,
            sailors: -1,
            priority: Vec::new(),
            review_rounds: 5,
            trial_rounds: 5,
            max_rulings: 6,
        }
    }
}

pub fn after(a: &str, b: &str) -> bool {
    let at = |t: &str| time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok();
    match (at(a), at(b)) {
        (Some(a), Some(b)) => a > b,
        _ => a > b,
    }
}

const DEPENDENCY_LOCKS: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "Pipfile.lock",
    "go.sum",
    "composer.lock",
    "Gemfile.lock",
    "flake.lock",
];

pub fn review_irrelevant(changed: &[String]) -> bool {
    changed.iter().all(|p| {
        let base = p.rsplit(['/', '\\']).next().unwrap_or(p);
        DEPENDENCY_LOCKS.contains(&base)
    })
}

pub const LIVENESS_ACTIVE_SECS: i64 = 120;
pub const LIVENESS_QUIET_SECS: i64 = 1800;

/// Liveness thresholds — read-time policy, injected from config. `Default` = the
/// built-in constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LivenessThresholds {
    pub active_secs: i64,
    pub quiet_secs: i64,
}

impl Default for LivenessThresholds {
    fn default() -> Self {
        Self { active_secs: LIVENESS_ACTIVE_SECS, quiet_secs: LIVENESS_QUIET_SECS }
    }
}

impl Liveness {
    /// Derive liveness from whether the session's host process is alive and how many
    /// seconds since its last observed activity, against injected thresholds. Read-time
    /// only — never stored.
    pub fn classify(alive: bool, age_secs: Option<i64>, t: &LivenessThresholds) -> Liveness {
        if !alive {
            return Liveness::Dead;
        }
        match age_secs {
            Some(a) if a < t.active_secs => Liveness::Active,
            Some(a) if a < t.quiet_secs => Liveness::Quiet,
            _ => Liveness::Idle,
        }
    }
}

impl EventKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            EventKind::SessionStarted => "session_started",
            EventKind::SessionEnded => "session_ended",
            EventKind::StatusReported => "status_reported",
            EventKind::Dispatched => "dispatched",
            EventKind::TicketCreated => "ticket_created",
            EventKind::TicketSynced => "ticket_synced",
            EventKind::TicketBlocked => "ticket_blocked",
            EventKind::TicketUnblocked => "ticket_unblocked",
            EventKind::TicketHeld => "ticket_held",
            EventKind::TicketReleased => "ticket_released",
            EventKind::TicketDecommissioned => "ticket_decommissioned",
            EventKind::TicketRecalled => "ticket_recalled",
            EventKind::TicketAmended => "ticket_amended",
            EventKind::TicketNotReady => "ticket_not_ready",
            EventKind::ShipOpened => "ship_opened",
            EventKind::ShipSynced => "ship_synced",
            EventKind::ShipMerged => "ship_merged",
            EventKind::ShipClosed => "ship_closed",
            EventKind::ShipRoundsReset => "ship_rounds_reset",
            EventKind::EscalationInspected => "escalation_inspected",
            EventKind::EscalationRuled => "escalation_ruled",
            EventKind::EscalationRecommended => "escalation_recommended",
            EventKind::ConvoyOpened => "convoy_opened",
            EventKind::ConvoyClosed => "convoy_closed",
            EventKind::ConvoyPlanned => "convoy_planned",
            EventKind::ConvoyGoalSet => "convoy_goal_set",
            EventKind::ConvoyDelegated => "convoy_delegated",
            EventKind::ConvoyNavigated => "convoy_navigated",
            EventKind::SessionAnchored => "session_anchored",
            EventKind::SessionWeighed => "session_weighed",
            EventKind::ConvoyAnchored => "convoy_anchored",
            EventKind::ConvoyWeighed => "convoy_weighed",
            EventKind::LookoutAnchored => "lookout_anchored",
            EventKind::LookoutWeighed => "lookout_weighed",
            EventKind::ProposalSettled => "proposal_settled",
            EventKind::TickRan => "tick_ran",
            EventKind::HealthChecked => "health_checked",
            EventKind::CogRefloated => "cog_refloated",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "session_started" => Some(Self::SessionStarted),
            "session_ended" => Some(Self::SessionEnded),
            "status_reported" => Some(Self::StatusReported),
            "dispatched" => Some(Self::Dispatched),
            "ticket_created" => Some(Self::TicketCreated),
            "ticket_synced" => Some(Self::TicketSynced),
            "ticket_blocked" => Some(Self::TicketBlocked),
            "ticket_unblocked" => Some(Self::TicketUnblocked),
            "ticket_held" => Some(Self::TicketHeld),
            "ticket_released" => Some(Self::TicketReleased),
            "ticket_decommissioned" => Some(Self::TicketDecommissioned),
            "ticket_recalled" => Some(Self::TicketRecalled),
            "ticket_amended" => Some(Self::TicketAmended),
            "ticket_not_ready" => Some(Self::TicketNotReady),
            "ship_opened" => Some(Self::ShipOpened),
            "ship_synced" => Some(Self::ShipSynced),
            "ship_merged" => Some(Self::ShipMerged),
            "ship_closed" => Some(Self::ShipClosed),
            "ship_rounds_reset" => Some(Self::ShipRoundsReset),
            "escalation_inspected" => Some(Self::EscalationInspected),
            "escalation_ruled" => Some(Self::EscalationRuled),
            "escalation_recommended" => Some(Self::EscalationRecommended),
            "convoy_opened" => Some(Self::ConvoyOpened),
            "convoy_closed" => Some(Self::ConvoyClosed),
            "convoy_planned" => Some(Self::ConvoyPlanned),
            "convoy_goal_set" => Some(Self::ConvoyGoalSet),
            "convoy_delegated" => Some(Self::ConvoyDelegated),
            "convoy_navigated" => Some(Self::ConvoyNavigated),
            "session_anchored" => Some(Self::SessionAnchored),
            "session_weighed" => Some(Self::SessionWeighed),
            "convoy_anchored" => Some(Self::ConvoyAnchored),
            "convoy_weighed" => Some(Self::ConvoyWeighed),
            "lookout_anchored" => Some(Self::LookoutAnchored),
            "lookout_weighed" => Some(Self::LookoutWeighed),
            "proposal_settled" => Some(Self::ProposalSettled),
            "tick_ran" => Some(Self::TickRan),
            "health_checked" => Some(Self::HealthChecked),
            "cog_refloated" => Some(Self::CogRefloated),
            _ => None,
        }
    }
}

#[cfg(test)]
mod liveness_tests {
    use super::*;

    #[test]
    fn classify_respects_injected_thresholds() {
        let t = LivenessThresholds { active_secs: 10, quiet_secs: 60 };
        assert_eq!(Liveness::classify(false, None, &t), Liveness::Dead);
        assert_eq!(Liveness::classify(true, Some(5), &t), Liveness::Active);
        assert_eq!(Liveness::classify(true, Some(30), &t), Liveness::Quiet);
        assert_eq!(Liveness::classify(true, Some(120), &t), Liveness::Idle);
        assert_eq!(Liveness::classify(true, None, &t), Liveness::Idle);
    }

    #[test]
    fn review_irrelevant_skips_only_lock_or_empty_diffs() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(review_irrelevant(&v(&[])), "an empty diff is a no-op");
        assert!(review_irrelevant(&v(&["Cargo.lock"])));
        assert!(review_irrelevant(&v(&["sub/crate/Cargo.lock", "pnpm-lock.yaml"])));
        assert!(!review_irrelevant(&v(&["src/main.rs"])));
        assert!(!review_irrelevant(&v(&["Cargo.lock", "src/main.rs"])), "one real file is enough to review");
    }

    #[test]
    fn ticket_key_parse_accepts_only_the_prefix_dash_number_shape() {
        for ok in ["PROJ-1", "PROJ-6127", "T-12", "AB2-7"] {
            assert!(TicketKey::parse(ok).is_ok(), "{ok}");
        }
        for bad in ["proj-1", "PROJ-", "-1", "PROJ1", "PROJ-1a", "2AB-1", "PROJ-1-2", "", "--flag"] {
            assert!(TicketKey::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn convoy_key_shares_the_ticket_key_shape() {
        assert!(ConvoyKey::parse("PROJ-100").is_ok());
        assert!(ConvoyKey::parse("forge-work").is_err());
    }

    #[test]
    fn ticket_key_find_in_scans_for_the_prefix_on_a_word_boundary() {
        let k = |s: &str| TicketKey::find_in(s, "PROJ").map(|t| t.0);
        assert_eq!(k("feature/PROJ-12-add-forge").as_deref(), Some("PROJ-12"));
        assert_eq!(k("Bump SHA-256 (PROJ-7)").as_deref(), Some("PROJ-7"));
        assert_eq!(k("XPROJ-3 then PROJ-4").as_deref(), Some("PROJ-4"), "word boundary");
        assert_eq!(k("PROJ-x"), None);
        assert_eq!(k("Fix UTF-8 decoding"), None, "other prefixes never match");
    }

    #[test]
    fn transcript_encodes_every_non_alphanumeric_char_of_the_cwd() {
        // A non-existent worktree → canonicalize falls back to the raw path.
        let s = Session {
            id: SessionId(1),
            kind: CrewKind::Hand,
            ticket: None,
            convoy: None,
            worktree_path: "/wt/feature-PROJ-1.Some_Thing x".into(),
            tmux_session: "hand".into(),
            harness_session_id: Some("abc-123".into()),
            created_at: "t".into(),
            ended_at: None,
            anchored_at: None,
            ship: None,
        };
        let home = std::env::var("HOME").unwrap();
        let want = format!("{home}/.claude/projects/-wt-feature-PROJ-1-Some-Thing-x/abc-123.jsonl");
        assert_eq!(s.transcript().unwrap().to_string_lossy(), want);
        assert_eq!(Session { harness_session_id: None, ..s }.transcript(), None, "pre-capture: no id");
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;

    #[test]
    fn a_builder_is_due_until_a_cog_starts_after_the_order() {
        let order = |at: &str| Order {
            ticket: TicketKey("PROJ-1".into()),
            auto_impl: true,
            fork_from: "origin/main".into(),
            ac_summary: "s".into(),
            park_at: None,
            worktree_path: Some("/wt".into()),
            created_at: at.into(),
        };
        let session = |at: &str| Session {
            id: SessionId(1),
            kind: CrewKind::Sailor,
            ticket: Some(TicketKey("PROJ-1".into())),
            convoy: None,
            worktree_path: "/wt".into(),
            tmux_session: "sailor-PROJ-1".into(),
            harness_session_id: None,
            created_at: at.into(),
            ended_at: None,
            anchored_at: None,
            ship: None,
        };
        let sailed = [session("2026-10-28T10:00:00.5Z")];
        assert!(order("2026-10-28T10:00:00Z").builder_due(&[]), "dispatched, nothing launched yet");
        assert!(!order("2026-10-28T10:00:00Z").builder_due(&sailed), "a cog started after it");
        // Reworked: re-dated past every session. Compared as times — as text, ".5Z" sorts after ".52Z".
        assert!(order("2026-10-28T10:00:00.52Z").builder_due(&sailed));
    }
}

#[cfg(test)]
mod inspection_tests {
    use super::*;

    fn verdict(body: &str) -> Inspection {
        Inspection {
            session: SessionId(1),
            case: Some(CaseId(1)),
            reported_at: "t".into(),
            verdict: Verdict::Confirm,
            body: body.into(),
            inspected_at: "t".into(),
        }
    }

    #[test]
    fn a_confirm_carries_its_prepared_part_and_none_reads_as_none() {
        let v = verdict("**Verdict:** CONFIRM — rule on X\n- **Recommendation:** operator's ruling\n- **Prepared:** answer threads 4 and 7\n  as the canon says (§5)\n- **Other:** x");
        assert_eq!(v.headline(), "CONFIRM — rule on X");
        assert_eq!(v.prepared().as_deref(), Some("answer threads 4 and 7\nas the canon says (§5)"), "with its indented continuation");
        assert_eq!(verdict("- **Prepared:** none").prepared(), None);
        assert_eq!(verdict("**Verdict:** CONFIRM — no prepared line").prepared(), None);
    }
}

#[cfg(test)]
mod upstream_tests {
    use super::*;

    fn ticket(key: &str, convoy: &str, blocked_by: &[&str]) -> Ticket {
        Ticket {
            key: TicketKey(key.into()),
            convoy: Some(ConvoyKey(convoy.into())),
            held: false,
            created_at: "t".into(),
            blocked_by: blocked_by.iter().map(|k| TicketKey((*k).into())).collect(),
            title: None,
            assignee: None,
            status: None,
            synced_at: None,
        }
    }

    #[test]
    fn the_goal_reaches_back_through_every_blocker_and_nothing_after_it() {
        // P-1 → P-2 → P-4 (the goal) ← P-3, which waits on Q-1 (another convoy) ← P-5; P-6 follows the goal.
        let board = [
            ticket("P-1", "C-1", &[]),
            ticket("P-2", "C-1", &["P-1"]),
            ticket("P-3", "C-1", &["Q-1"]),
            ticket("P-4", "C-1", &["P-2", "P-3"]),
            ticket("Q-1", "C-2", &["P-5"]),
            ticket("P-5", "C-1", &[]),
            ticket("P-6", "C-1", &["P-4"]),
            ticket("P-7", "C-1", &[]),
        ];
        let mut path: Vec<String> = upstream(&TicketKey("P-4".into()), &board).into_iter().map(|k| k.0).collect();
        path.sort();
        assert_eq!(path, ["P-1", "P-2", "P-3", "P-4", "P-5", "Q-1"], "through another convoy, never past the goal");
    }
}

#[cfg(test)]
mod memory_tests {
    use super::*;

    fn refused(id: &str) -> Refused {
        Refused { id: id.into(), what: "a batch create".into(), why: "one at a time".into(), ruling: "operator".into() }
    }

    #[test]
    fn a_memory_is_valid_only_when_each_entry_is_whole() {
        let ruling = StandingRuling { id: "rev-race".into(), when: "master took the revs".into(), then: "re-stamp".into(), why: "bookkeeping".into(), ruling: "operator".into() };
        let ok = Memory { refused: vec![refused("batch-create")], rulings: vec![ruling.clone()] };
        assert!(ok.validate().is_ok());
        assert!(Memory::default().validate().is_ok(), "an empty memory");
        let twice = Memory { refused: vec![refused("rev-race")], rulings: vec![ruling.clone()] };
        assert!(twice.validate().is_err(), "an id twice, across both lists");
        assert!(Memory { refused: vec![refused("Batch create")], rulings: vec![] }.validate().is_err(), "not a slug");
        let blank = StandingRuling { then: " ".into(), ..ruling };
        assert!(Memory { refused: vec![], rulings: vec![blank] }.validate().is_err(), "an empty then");
    }
}

#[cfg(test)]
mod cog_state_tests {
    use super::*;

    #[test]
    fn an_admiral_reports_only_that_the_ruling_is_the_operators() {
        let s = CogState::parse(CrewKind::Admiral, "escalated").expect("an admiral's escalated");
        assert_eq!((s.cog(), s.as_str()), (CrewKind::Admiral, "escalated"));
        assert!(s.is_escalated() && !s.is_done() && !s.is_paused());
        assert_eq!(CogState::parse(CrewKind::Admiral, "sleeping"), None, "a sailor's word, not an admiral's");
    }

    #[test]
    fn a_boatswain_finishes_done_and_every_cog_names_its_states() {
        let done = CogState::parse(CrewKind::Boatswain, "done").expect("a boatswain's done");
        assert!(done.is_done() && !done.is_escalated());
        assert_eq!(CogState::names(CrewKind::Boatswain), ["done", "escalated"]);
        assert_eq!(CogState::names(CrewKind::Worker), ["started", "implementing", "trials", "review", "waiting", "concluded", "escalated", "anchored"]);
        assert_eq!(CogState::names(CrewKind::Hand), ["awaiting", "implementing", "concluded", "done", "anchored"]);
        assert_eq!(CogState::names(CrewKind::Lookout), ["reviewed", "escalated"]);
        assert_eq!(CogState::names(CrewKind::Sailor), ["sleeping", "escalated", "anchored"]);
    }
}

#[cfg(test)]
mod review_state_tests {
    use super::*;

    fn note(at: &str, body: &str) -> ReviewNote {
        ReviewNote { id: 0, author: Some("rev".into()), created_at: at.into(), body: body.into() }
    }

    fn thread(id: &str, resolved: bool, tail: Vec<ReviewNote>) -> ReviewThread {
        ReviewThread { id: id.into(), path: None, line: None, author: None, body: String::new(), resolved, tail }
    }

    #[test]
    fn a_resolved_thread_shows_only_the_replies_since_the_last_sweep_began() {
        let state = ReviewState {
            open_threads: 1,
            total_threads: 3,
            threads: vec![
                thread("judged", true, vec![note("2026-11-28T10:00:00.000Z", "Discharged")]),
                thread("replied", true, vec![note("2026-11-28T10:00:00.000Z", "Discharged"), note("2026-11-29T09:00:00.000Z", "must-fix")]),
                thread("open", false, vec![note("2026-11-28T10:00:00.000Z", "why?")]),
            ],
            floating_notes: vec![],
            notes: 4,
        };
        let r = state.clone().replied_since(Some("2026-11-29T08:00:00.000000Z"));
        assert_eq!(r.threads.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["replied", "open"], "an open thread always");
        assert_eq!(r.threads[0].tail.iter().map(|n| n.body.as_str()).collect::<Vec<_>>(), ["must-fix"]);
        assert_eq!(r.threads[1].tail.len(), 1, "an open thread's tail is whole");
        assert_eq!(state.replied_since(None).threads.len(), 3, "no sweep before: every reply");
    }
}
