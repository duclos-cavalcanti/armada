//! The fleet view model — a read-only snapshot of the ledger for the dashboard.
//!
//! Reloaded every refresh tick. The ledger is the single source of truth; this is
//! just a frozen read built from the typed repos, so the dashboard mirrors no schema
//! (that was the bash kit's `types.rs`). Opens the ledger READ-ONLY — a concurrent
//! reader beside fleetd's single writer (SQLite WAL), exactly like `fleetc plan`.
//!
//! The Fleet tab reads the line top-down: every dispatched order (the tickets the fleet is
//! working, each with its phase) → the live builders (worker / hand) → the ships being landed
//! (sailor). A ticket in phase 2 or 3 sits in exactly one of those two — the partition is here.
//!
//! Liveness note: the `Active/Quiet/Dead` freshness classification isn't in the
//! ledger (fleetd derives it in-memory from tmux probes). The proxy here is report
//! AGE — `now − reported_at` — which catches a stalled cog without re-probing tmux.

use domain::ports::{
    Ledger, ConvoyRepo, EventLog, InspectionRepo, OrderRepo, ProposalRepo, ReportRepo, SessionRepo, ShipRepo, TicketRepo,
};
use domain::{
    Convoy, ConvoyKey, CrewKind, Event, Order, Proposal, Report, Session, Ship, ShipSnapshot, Ticket, TicketKey,
    TicketStatus, Verdict,
};
use ledger::SqliteLedger;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// One cog, projected for a pane: its session, its latest self-report (for the
/// reporting kinds — worker/sailor/hand; `None` for the report-less captain/lookout),
/// the age of that report in seconds, and fleetd's live tmux-probe liveness
/// (`Active/Quiet/Idle/Dead`) when the daemon is reachable and the session is live
/// (`None` otherwise → fall back to report-age).
#[derive(Clone)]
pub struct CogRow {
    pub session: Session,
    pub state: Option<String>,
    pub age_secs: Option<i64>,
    pub liveness: Option<String>,
}

pub enum Charted<'a> {
    Chart(&'a Convoy),
    Boatswain { cog: &'a CogRow, branch: Option<Branch> },
}

pub struct Branch {
    pub convoy: i64,
    pub nth: usize,
    pub last: bool,
}

/// A ship paired with its latest snapshot (if the armada sync has populated one) and its sailor's
/// label (`sailor_label`). It's durable past the reap: the cold loop ends a swept sailor's session,
/// but its `reports` row survives, so a ship at rest still shows `sleeping` (= attended, idle).
pub struct ShipRow {
    pub ship: Ship,
    pub snapshot: Option<ShipSnapshot>,
    pub sailor: String,
    /// The fleet dispatched its ticket (an order): one of our MRs, not an ally's.
    pub ours: bool,
}

/// What a ship's sailor is doing: `unmanned` (no sailor has boarded), its last report, `sailing`
/// (aboard, nothing reported yet), or `·` (it ended without a word — crashed or sunk).
pub fn sailor_label(sailor: Option<&CogRow>) -> String {
    match sailor {
        None => "unmanned".into(),
        Some(s) => match (&s.state, s.session.ended_at.is_none()) {
            (Some(state), _) => state.clone(),
            (None, true) => "sailing".into(),
            (None, false) => "·".into(),
        },
    }
}

/// How far a dispatched ticket has got.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Its builder is due — none at work yet, and any MR it has waits (a rework).
    Waiting,
    /// A worker / hand is building it.
    Implementation,
    /// Its ship is being landed.
    Merge,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Waiting => "waiting",
            Phase::Implementation => "implementation",
            Phase::Merge => "merge",
        }
    }
}

/// A dispatched order — a ticket the fleet is working — with its phase and what it waits on.
pub struct OrderRow {
    pub order: Order,
    pub phase: Phase,
    /// The ticket's status, `None` when the ticket isn't on the board.
    pub status: Option<TicketStatus>,
    /// `Some(reason)` when the ticket is held (`""` when no reason was given).
    pub held: Option<String>,
    pub blockers: Vec<String>,
    pub age_secs: Option<i64>,
}

/// Phase 3 — a ship the fleet took on (its ticket has an order, or a sailor has sailed it)
/// being landed, with no builder at work on it.
/// `sailor` is its NEWEST sailor session — live or ended — so its last state survives
/// the cold-loop reap (`live` tells which).
pub struct LandingRow {
    pub ship: Ship,
    pub snapshot: Option<ShipSnapshot>,
    pub sailor: Option<CogRow>,
    pub live: bool,
    /// What it waits on before it can merge: a stacked parent's ticket (its target is
    /// another ship's source branch) and the ticket's open blockers.
    pub blocked_on: Vec<String>,
}

/// The whole dashboard read — one atomic snapshot of the ledger. `load_error` is set
/// (and the rest left empty) when the ledger can't be opened — the normal cold-start
/// state before fleetd has created it.
#[derive(Default)]
pub struct Fleet {
    pub ledger_path: PathBuf,
    pub load_error: Option<String>,
    /// Every dispatched order, with its phase.
    pub dispatched: Vec<OrderRow>,
    /// Phase 2: live builders — the workers, and the operator's hands.
    pub workers: Vec<CogRow>,
    pub hands: Vec<CogRow>,
    /// Phase 3: our ships being landed.
    pub landing: Vec<LandingRow>,
    /// The ticketless cogs: captains (by convoy) + the lookouts (by ship).
    pub crew: Vec<CogRow>,
    pub boatswains: Vec<CogRow>,
    pub groom_queue: Vec<(TicketKey, String)>,
    pub board: Vec<Ticket>,
    /// Why each held ticket is held (its key → the hold's reason, `""` when none was given).
    pub held_reasons: HashMap<String, String>,
    /// The moored tickets (`fleetc moor`): their MRs kept sailing, never armed.
    pub moored: HashSet<String>,
    pub armada: Vec<ShipRow>,
    pub convoys: Vec<Convoy>,
    /// The open convoys' critical paths: each goal and every ticket of its convoy it waits on.
    pub critical: HashSet<TicketKey>,
    /// Each open convoy's latest captain launch (its key → when), if it ever had one.
    pub captain_launched: HashMap<String, String>,
    /// Each charted convoy's last chart (its key → when) and whether it moved since: its next pass charts.
    pub charted: HashMap<String, (Option<String>, bool)>,
    /// Each convoy's inspection verdicts: `(refuted, confirmed)`.
    pub verdicts: HashMap<String, (i64, i64)>,
    /// Work cogs found mid-ticket, waiting on the operator to accept or drop it.
    pub proposals: Vec<Proposal>,
    /// Tickets anchored in an open convoy and never dispatched — a captain judged them not Ready, and
    /// they wait on the operator to fix and weigh them.
    pub held: Vec<Ticket>,
    /// The latest reconcile `TickRan` event — fleetd's last plan (applied/failed/planned).
    pub tick: Option<Event>,
    /// The latest health check (`payload.ok`, `payload.problems`, `payload.checks`): the `fleet:` light
    /// and the Health tab.
    pub health: Option<Event>,
    /// Every recorded change in health, newest first: the Health tab's history.
    pub health_history: Vec<Event>,
    /// When fleetd last synced, which re-runs the health check.
    pub last_sync: Option<String>,
    /// The tmux sessions up right now — whether `enter` on a cog has a pane to switch to.
    pub tmux_up: HashSet<String>,
    /// fleetd answers on its socket.
    pub fleetd_up: bool,
    /// The tail of fleetd's log, newest first.
    pub log: Vec<String>,
}

impl Fleet {
    /// Read the ledger into a fresh snapshot. Never panics: an unreachable ledger
    /// yields an empty snapshot carrying the error for the UI to surface.
    /// The daemon's side (is it up, its log) is read even when the ledger isn't — a fleetd
    /// that failed to boot says why in its log.
    pub fn load(project: &project::Project) -> Self {
        let ledger_path = PathBuf::from(project.ledger());
        // fleetd's live liveness (keyed by session id) — `None` when the daemon isn't up, in
        // which case the panes show report-age alone.
        let liveness = probe_liveness(&project.socket());
        let fleetd_up = liveness.is_some();
        let mut fleet = Self::try_load(&ledger_path, liveness.unwrap_or_default()).unwrap_or_else(|e| Fleet {
            ledger_path,
            load_error: Some(e.to_string()),
            ..Default::default()
        });
        fleet.fleetd_up = fleetd_up;
        fleet.log = log_tail(&project.log());
        fleet
    }

    fn try_load(ledger_path: &Path, liveness: HashMap<i64, String>) -> anyhow::Result<Self> {
        let db = SqliteLedger::open_readonly(&ledger_path.to_string_lossy())?;
        let now = chrono::Utc::now();
        let live = SessionRepo::live(&db)?;
        let captained: HashSet<ConvoyKey> =
            live.iter().filter(|s| s.kind == CrewKind::Captain).filter_map(|s| s.convoy.clone()).collect();
        let cog = |session: Session| -> anyhow::Result<CogRow> {
            let report = ReportRepo::latest(&db, &session.id)?;
            let (state, stamp) = match report {
                Some(r) => (Some(shown_state(&db, &session, &r, &captained)?), Some(r.reported_at)),
                None => (None, None),
            };
            // Age off the last report if the cog reports; else off session start (captain/lookout).
            let age_secs = age_secs(now, stamp.as_deref().unwrap_or(&session.created_at));
            let liveness = liveness.get(&session.id.0).cloned();
            Ok(CogRow { session, state, age_secs, liveness })
        };

        let (mut workers, mut hands, mut crew) = (Vec::new(), Vec::new(), Vec::new());
        let mut boatswains = Vec::new();
        for session in live {
            match session.kind {
                CrewKind::Worker => workers.push(cog(session)?),
                CrewKind::Hand => hands.push(cog(session)?),
                CrewKind::Captain | CrewKind::Lookout => crew.push(cog(session)?),
                CrewKind::Sailor | CrewKind::Admiral => {}
                CrewKind::Boatswain => boatswains.push(cog(session)?),
            }
        }
        let building: HashSet<&TicketKey> = workers.iter().chain(&hands).filter_map(|c| c.session.ticket.as_ref()).collect();

        let board = TicketRepo::board(&db)?;
        let tickets: HashMap<&str, &Ticket> = board.iter().map(|t| (t.key.0.as_str(), t)).collect();
        let mut held_reasons = HashMap::new();
        for t in board.iter().filter(|t| t.held) {
            held_reasons.insert(t.key.0.clone(), db.held_reason(&t.key)?.unwrap_or_default());
        }
        let mut moored = HashSet::new();
        for t in &board {
            if TicketRepo::is_moored(&db, &t.key)? {
                moored.insert(t.key.0.clone());
            }
        }

        let orders = OrderRepo::queue(&db)?;
        let ordered: HashSet<&TicketKey> = orders.iter().map(|o| &o.ticket).collect();
        // Back in the line for a builder (dispatched, or reworked): its MR waits, sailor-less.
        let mut due = HashSet::new();
        for o in &orders {
            if o.builder_due(&SessionRepo::for_ticket(&db, &o.ticket)?) {
                due.insert(&o.ticket);
            }
        }
        let ships = ShipRepo::armada(&db)?;
        let mut armada = Vec::new();
        let mut landing = Vec::new();
        for ship in &ships {
            let snapshot = ShipRepo::snapshot(&db, &ship.id)?;
            let sailor = match &ship.ticket {
                Some(t) if !due.contains(t) => last_sailor(&db, t)?.map(&cog).transpose()?,
                _ => None, // an ally, or a ticket waiting for its builder: no sailor this round
            };
            armada.push(ShipRow {
                ship: ship.clone(),
                snapshot: snapshot.clone(),
                sailor: sailor_label(sailor.as_ref()),
                ours: ship.ticket.as_ref().is_some_and(|t| ordered.contains(t)),
            });
            let Some(ticket) = &ship.ticket else { continue }; // an ally: not on our line
            if building.contains(ticket) || due.contains(ticket) {
                continue; // its builder is at work or due: it shows in phase 1 or 2
            }
            let live = sailor.as_ref().is_some_and(|s| s.session.ended_at.is_none());
            if !live && !ordered.contains(ticket) {
                continue; // a ticketed MR the fleet doesn't hold (a teammate's, or one it ceded): not on our line
            }
            let mut blocked_on: Vec<String> = ships
                .iter()
                .filter(|parent| parent.source == ship.target)
                .map(|parent| parent.ticket.as_ref().map_or_else(|| format!("!{}", parent.iid), |k| k.0.clone()))
                .collect();
            for b in tickets.get(ticket.0.as_str()).map(|t| open_blockers(t, &board)).unwrap_or_default() {
                if !blocked_on.contains(&b) {
                    blocked_on.push(b);
                }
            }
            landing.push(LandingRow { ship: ship.clone(), snapshot, sailor, live, blocked_on });
        }
        let sailing: HashSet<&TicketKey> = ships.iter().filter_map(|s| s.ticket.as_ref()).collect();

        let mut dispatched = Vec::new();
        for order in orders.iter().cloned() {
            let phase = if building.contains(&order.ticket) {
                Phase::Implementation
            } else if sailing.contains(&order.ticket) && !due.contains(&order.ticket) {
                Phase::Merge
            } else {
                Phase::Waiting
            };
            let ticket = tickets.get(order.ticket.0.as_str());
            dispatched.push(OrderRow {
                phase,
                status: ticket.and_then(|t| t.status),
                held: held_reasons.get(&order.ticket.0).cloned(),
                blockers: ticket.map(|t| open_blockers(t, &board)).unwrap_or_default(),
                age_secs: age_secs(now, &order.created_at),
                order,
            });
        }

        let convoys = ConvoyRepo::active(&db)?;
        let critical = domain::critical_paths(&convoys, &board);
        let (mut captain_launched, mut charted) = (HashMap::new(), HashMap::new());
        for c in &convoys {
            if let Some(at) = db.last_captain_launch(&c.key)? {
                captain_launched.insert(c.key.0.clone(), at);
            }
            if c.goal.is_some() && !c.standing {
                let last = db.last_chart(&c.key)?;
                let moved = match last.as_deref() {
                    Some(since) => db.convoy_changed_since(&c.key, since)?,
                    None => true,
                };
                charted.insert(c.key.0.clone(), (last, moved));
            }
        }
        // Held with no order, still open, in an open convoy: a captain's not-Ready ticket, or a
        // recalled one. Each stalls its convoy until the operator weighs it; a hold outside a
        // convoy stalls nothing (no captain dispatches it) and shows on the Board alone.
        let held = board
            .iter()
            .filter(|t| t.held && !ordered.contains(&t.key))
            .filter(|t| convoys.iter().any(|c| t.convoy.as_ref() == Some(&c.key)))
            .filter(|t| !matches!(t.status, Some(TicketStatus::Done) | Some(TicketStatus::Cancelled)))
            .cloned()
            .collect();

        Ok(Fleet {
            ledger_path: ledger_path.to_path_buf(),
            load_error: None,
            dispatched,
            workers,
            hands,
            landing,
            crew,
            boatswains,
            groom_queue: db.awaiting_boatswain()?,
            board,
            held_reasons,
            moored,
            armada,
            convoys,
            critical,
            captain_launched,
            charted,
            verdicts: db.verdicts()?.into_iter().map(|(c, r, k)| (c.0, (r, k))).collect(),
            held,
            // A ledger older than the proposals table has none — fleetd adds it on its next start.
            proposals: db.pending().unwrap_or_default(),
            tick: db.latest_tick()?,
            health: db.latest_health().unwrap_or_default(),
            health_history: db.events_of(domain::EventKind::HealthChecked).map(|mut e| { e.reverse(); e }).unwrap_or_default(),
            last_sync: db.last_sync().unwrap_or_default(),
            tmux_up: tmux_sessions(),
            ..Default::default()
        })
    }

    /// Is this cog's tmux session up (so `enter` lands on it)?
    pub fn is_up(&self, cog: &CogRow) -> bool {
        self.tmux_up.contains(&cog.session.tmux_session)
    }

    /// A ticket's open ship, if it has one.
    pub fn ship_of(&self, ticket: Option<&TicketKey>) -> Option<&ShipRow> {
        let ticket = ticket?;
        self.armada.iter().find(|r| r.ship.ticket.as_ref() == Some(ticket))
    }

    /// The number of the open convoy a ticket sails in; `None` outside every open convoy.
    pub fn convoy_of(&self, ticket: Option<&TicketKey>) -> Option<i64> {
        self.convoy_no(self.board.iter().find(|t| Some(&t.key) == ticket).and_then(|t| t.convoy.as_ref()))
    }

    /// On an open convoy's critical path.
    pub fn on_path(&self, ticket: Option<&TicketKey>) -> bool {
        ticket.is_some_and(|t| self.critical.contains(t))
    }

    pub fn keep_critical(&mut self) {
        let path = self.critical.clone();
        self.keep(|t| t.is_some_and(|t| path.contains(t)));
    }

    pub fn keep_under_way(&mut self) {
        let anchored: HashSet<ConvoyKey> = self.convoys.iter().filter(|c| c.anchored_at.is_some()).map(|c| c.key.clone()).collect();
        let moored: HashSet<TicketKey> =
            self.board.iter().filter(|t| t.convoy.as_ref().is_some_and(|c| anchored.contains(c))).map(|t| t.key.clone()).collect();
        self.convoys.retain(|c| c.anchored_at.is_none());
        self.proposals.retain(|p| !p.proposed.convoy().is_some_and(|c| anchored.contains(c)));
        self.keep(|t| !t.is_some_and(|t| moored.contains(t)));
    }

    fn keep(&mut self, on: impl Fn(Option<&TicketKey>) -> bool) {
        self.dispatched.retain(|o| on(Some(&o.order.ticket)));
        self.workers.retain(|c| on(c.session.ticket.as_ref()));
        self.hands.retain(|c| on(c.session.ticket.as_ref()));
        self.landing.retain(|r| on(r.ship.ticket.as_ref()));
        self.armada.retain(|r| on(r.ship.ticket.as_ref()));
        self.held.retain(|t| on(Some(&t.key)));
        self.boatswains.retain(|c| on(c.session.ticket.as_ref()));
        self.groom_queue.retain(|(t, _)| on(Some(t)));
        let ships: HashSet<_> = self.armada.iter().map(|r| &r.ship.id).collect();
        self.crew.retain(|c| c.session.kind != CrewKind::Lookout || c.session.ship.as_ref().is_some_and(|s| ships.contains(s)));
    }

    /// An open convoy's number; `None` for no convoy, or one no longer open.
    pub fn convoy_no(&self, convoy: Option<&ConvoyKey>) -> Option<i64> {
        self.convoys.iter().find(|c| Some(&c.key) == convoy).map(|c| c.no)
    }

    /// The live captain commanding a convoy, if one is.
    pub fn captain_of(&self, convoy: &domain::ConvoyKey) -> Option<&CogRow> {
        self.convoy_cog(CrewKind::Captain, convoy)
    }

    pub fn charted_convoys(&self) -> impl Iterator<Item = &Convoy> {
        self.convoys.iter().filter(|c| c.goal.is_some() && !c.standing)
    }

    pub fn path_of(&self, convoy: &domain::ConvoyKey) -> Vec<&Ticket> {
        self.board
            .iter()
            .filter(|t| t.convoy.as_ref() == Some(convoy) && self.critical.contains(&t.key) && t.status != Some(domain::TicketStatus::Cancelled))
            .collect()
    }

    fn convoy_cog(&self, kind: CrewKind, convoy: &domain::ConvoyKey) -> Option<&CogRow> {
        self.crew.iter().find(|c| c.session.kind == kind && c.session.convoy.as_ref() == Some(convoy))
    }

    pub fn chart(&self) -> Vec<Charted<'_>> {
        let convoy_of = |b: &CogRow| self.board.iter().find(|t| Some(&t.key) == b.session.ticket.as_ref()).and_then(|t| t.convoy.clone());
        let charted: Vec<&Convoy> = self.charted_convoys().collect();
        let mut rows = Vec::new();
        for c in &charted {
            rows.push(Charted::Chart(c));
            let crew: Vec<&CogRow> = self.boatswains.iter().filter(|b| convoy_of(b).as_ref() == Some(&c.key)).collect();
            let n = crew.len();
            rows.extend(crew.into_iter().enumerate().map(|(i, cog)| Charted::Boatswain { cog, branch: Some(Branch { convoy: c.no, nth: i + 1, last: i + 1 == n }) }));
        }
        let adrift = |b: &&CogRow| !charted.iter().any(|c| convoy_of(b).as_ref() == Some(&c.key));
        rows.extend(self.boatswains.iter().filter(adrift).map(|cog| Charted::Boatswain { cog, branch: None }));
        rows
    }

    pub fn boatswain_on(&self, ticket: &TicketKey) -> Option<&CogRow> {
        self.boatswains.iter().find(|c| c.session.ticket.as_ref() == Some(ticket))
    }

    /// The live lookouts.
    pub fn lookouts(&self) -> impl Iterator<Item = &CogRow> {
        self.crew.iter().filter(|c| c.session.kind == CrewKind::Lookout)
    }

    /// The ship a lookout is reviewing.
    pub fn ship_on(&self, lookout: &CogRow) -> Option<&ShipRow> {
        self.armada.iter().find(|r| lookout.session.ship.as_ref() == Some(&r.ship.id))
    }

    /// The live lookout reviewing a ship, if one is.
    pub fn lookout_on(&self, ship: &domain::ShipId) -> Option<&CogRow> {
        self.lookouts().find(|c| c.session.ship.as_ref() == Some(ship))
    }
}

/// A ticket's blockers that haven't landed: not Done/Cancelled on the board (a blocker
/// off the board counts as open — the board is all we know).
pub fn open_blockers(t: &Ticket, board: &[Ticket]) -> Vec<String> {
    t.blocked_by
        .iter()
        .filter(|b| {
            !board.iter().any(|o| {
                &o.key == *b && matches!(o.status, Some(TicketStatus::Done) | Some(TicketStatus::Cancelled))
            })
        })
        .map(|b| b.0.clone())
        .collect()
}

/// A cog's state as the operator reads it. A worker's or sailor's escalation reads by who holds it:
/// `flagged` (no captain has looked yet), `triage` (a captain is on it, or has sent its way out),
/// `escalated` (a captain confirmed it: the operator's), `ruled` (the operator's ruling went to the
/// cog). A verdict counts only for the case it judged. Any other cog's escalation (a captain's, a
/// lookout's) no captain inspects: it's the operator's.
fn shown_state(db: &impl Ledger, session: &Session, r: &Report, captained: &HashSet<ConvoyKey>) -> anyhow::Result<String> {
    if !r.state.is_escalated() || !matches!(session.kind, CrewKind::Worker | CrewKind::Sailor) {
        return Ok(r.state.as_str().to_string());
    }
    let case = db.open_case(&session.id)?;
    let verdict = match &case {
        Some(c) => db.verdict(&c.id)?.map(|i| i.verdict),
        None => None,
    };
    let label = match verdict {
        _ if case.as_ref().is_some_and(|c| c.ruling.is_some()) => "ruled",
        Some(Verdict::Confirm) if case.as_ref().is_some_and(|c| c.recommendation.is_some()) => "recommended",
        Some(Verdict::Confirm) => "escalated",
        Some(Verdict::Refute) => "triage",
        None => {
            let convoy = match &session.ticket {
                Some(t) => TicketRepo::get(db, t)?.and_then(|t| t.convoy),
                None => None,
            };
            if convoy.is_some_and(|c| captained.contains(&c)) { "triage" } else { "flagged" }
        }
    };
    Ok(label.to_string())
}


/// A ticket's NEWEST sailor session — live or ended — or `None` if no sailor has sailed it yet.
fn last_sailor(db: &impl Ledger, ticket: &TicketKey) -> anyhow::Result<Option<Session>> {
    Ok(SessionRepo::for_ticket(db, ticket)?
        .into_iter()
        .filter(|s| s.kind == CrewKind::Sailor)
        .max_by_key(|s| s.id.0))
}

/// Seconds between `now` and an RFC3339 timestamp; `None` if it doesn't parse.
fn age_secs(now: chrono::DateTime<chrono::Utc>, ts: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|t| (now - t.with_timezone(&chrono::Utc)).num_seconds())
}

/// The names of the tmux sessions up right now (empty when tmux isn't running).
fn tmux_sessions() -> HashSet<String> {
    std::process::Command::new("tmux")
        .args(["list-sessions", "-F", "#S"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// The last lines of fleetd's log, newest first — read off the file's last 64 KiB, so a long run's
/// log costs the same as a fresh one. Empty when there's no log yet.
fn log_tail(path: &Path) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 64 * 1024;
    let Ok(mut file) = std::fs::File::open(path) else { return vec![] };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut buf = Vec::new();
    if file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).and_then(|_| file.read_to_end(&mut buf)).is_err() {
        return vec![];
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    if len > TAIL && !lines.is_empty() {
        lines.remove(0); // the seek landed mid-line
    }
    lines.into_iter().rev().map(str::to_string).collect()
}

/// Overlay fleetd's live, tmux-probe-derived liveness (`Active/Quiet/Idle/Dead`) by
/// session id, read best-effort from the `/context` UDS endpoint. `None` when fleetd
/// isn't reachable — the whole dashboard still works off the ledger, just without the
/// real-time freshness. Liveness is deliberately NOT in the ledger (it'd be stale the
/// instant it's written); this is the one read that goes to the daemon, not the DB.
fn probe_liveness(socket: &str) -> Option<HashMap<i64, String>> {
    let Ok((200, body)) = wire::peek_json(socket, "/context") else { return None };
    let mut out = HashMap::new();
    if let Ok(serde_json::Value::Array(cogs)) = serde_json::from_str::<serde_json::Value>(&body) {
        for c in cogs {
            if let (Some(id), Some(live)) = (c["session"]["id"].as_i64(), c["liveness"].as_str()) {
                out.insert(id, live.to_string());
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convoy(key: &str, no: i64, anchored: bool) -> Convoy {
        Convoy {
            key: ConvoyKey(key.into()),
            no,
            title: None,
            created_at: "t".into(),
            ended_at: None,
            anchored_at: anchored.then(|| "t".into()),
            goal: None,
            standing: false,
            delegation: false,
        }
    }

    fn ticket(key: &str, convoy: Option<&str>) -> Ticket {
        Ticket {
            key: TicketKey(key.into()),
            convoy: convoy.map(|c| ConvoyKey(c.into())),
            held: true,
            created_at: "t".into(),
            blocked_by: vec![],
            title: None,
            assignee: None,
            status: Some(TicketStatus::Todo),
            synced_at: None,
        }
    }

    #[test]
    fn under_way_drops_the_anchored_convoys_and_their_tickets_only() {
        let board = vec![ticket("P-1", Some("C-1")), ticket("P-2", Some("C-2")), ticket("P-3", None)];
        let proposal = |id: i64, convoy: Option<&str>| Proposal {
            id: domain::ProposalId(id),
            from_ticket: None,
            proposed: domain::Proposed::Existing { ticket: TicketKey("P-9".into()), why: "w".into(), convoy: convoy.map(|c| ConvoyKey(c.into())) },
            created_at: "t".into(),
            ended_at: None,
            accepted_as: None,
        };
        let proposals = vec![proposal(1, Some("C-1")), proposal(2, Some("C-2")), proposal(3, None)];
        let mut f = Fleet { convoys: vec![convoy("C-1", 1, true), convoy("C-2", 2, false)], held: board.clone(), board, proposals, ..Default::default() };
        f.keep_under_way();
        assert_eq!(f.proposals.iter().map(|p| p.id.0).collect::<Vec<_>>(), [2, 3], "a proposal joining an anchored convoy is hidden");
        assert_eq!(f.convoys.iter().map(|c| c.no).collect::<Vec<_>>(), [2]);
        assert_eq!(f.held.iter().map(|t| t.key.0.as_str()).collect::<Vec<_>>(), ["P-2", "P-3"]);
    }

    #[test]
    fn a_boatswain_charts_under_its_tickets_convoy_and_alone_off_every_charted_one() {
        let boatswain = |id: i64, key: &str| CogRow {
            session: Session {
                id: domain::SessionId(id),
                kind: CrewKind::Boatswain,
                ticket: Some(TicketKey(key.into())),
                convoy: None,
                worktree_path: "/p".into(),
                tmux_session: format!("boatswain-{key}"),
                harness_session_id: None,
                created_at: "t".into(),
                ended_at: None,
                anchored_at: None,
                ship: None,
            },
            state: None,
            age_secs: None,
            liveness: None,
        };
        let goaled = Convoy { goal: Some(TicketKey("P-9".into())), ..convoy("C-2", 2, false) };
        let f = Fleet {
            convoys: vec![goaled, convoy("C-4", 4, false)],
            board: vec![ticket("P-1", Some("C-2")), ticket("P-2", Some("C-4")), ticket("P-3", Some("C-2"))],
            boatswains: vec![boatswain(1, "P-1"), boatswain(2, "P-2"), boatswain(3, "P-3")],
            ..Default::default()
        };
        let chart: Vec<String> = f
            .chart()
            .iter()
            .map(|row| match row {
                Charted::Chart(c) => c.key.0.clone(),
                Charted::Boatswain { cog, branch: Some(b) } => format!("{}.{}{} {}", b.convoy, b.nth, if b.last { "." } else { "" }, cog.session.ticket.as_ref().unwrap().0),
                Charted::Boatswain { cog, branch: None } => cog.session.ticket.as_ref().unwrap().0.clone(),
            })
            .collect();
        assert_eq!(chart, ["C-2", "2.1 P-1", "2.2. P-3", "P-2"]);
    }
}
