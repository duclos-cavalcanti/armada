//! fleetd — the fleet daemon (PLAN §2.1).
//!
//! This increment is the skeleton's **data path**: open the ledger, probe liveness
//! via the tmux `SessionHost`, and compute the `context` (every live session + its
//! derived liveness). The ~5s background poll loop and the UDS `/context` endpoint
//! are the next increment — this proves the read path end-to-end first.

mod claude;
mod collector;
mod config;
mod crossings;
mod filesystem;
mod git;
mod github;
mod gitlab;
mod grafana;
mod health;
mod jira;
mod logbook;
mod otlp;
mod preflight;
mod proc;
mod reconcile;
mod refloat;
mod scheduler;
mod server;
mod settings;
mod sync;
mod tmux;

use crate::proc::OutputWithin;
use anyhow::Result;
use domain::ports::{Ledger, ConvoyRepo, Forge, SessionHost, SessionRepo, Tracker};
use domain::{Liveness, LivenessThresholds, Session};
use ledger::SqliteLedger;
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tmux::TmuxHost;

/// A context row: a live session + its liveness, DERIVED from a fresh host probe
/// (never stored — the whole point of the #49/#51 discipline).
#[derive(Clone, Serialize)]
pub struct Cog {
    pub session: Session,
    pub liveness: Liveness,
}

/// The latest context, memoized by the poll and served by the UDS endpoint.
pub type Snapshot = Arc<Mutex<Vec<Cog>>>;

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Compute the live context: every non-ended session + its liveness, each derived
/// from a fresh probe of the host (tmux). This is the cheap read the foreman's
/// `context` surface needs — the per-query fan-out that the ~5s poll will later
/// memoize in memory.
pub fn context(
    ledger: &impl Ledger,
    host: &dyn SessionHost,
    thresholds: &LivenessThresholds,
) -> Result<Vec<Cog>> {
    let now = now_epoch();
    let mut cogs = Vec::new();
    for session in ledger.live()? {
        let alive = host.alive(&session.tmux_session)?;
        let age = host.last_activity(&session.tmux_session)?.map(|t| now - t);
        let liveness = Liveness::classify(alive, age, thresholds);
        cogs.push(Cog { session, liveness });
    }
    Ok(cogs)
}

/// An RFC3339 UTC timestamp (the ledger's `created_at`/`synced_at` convention).
fn now_rfc3339() -> String {
    use time::format_description::well_known::Rfc3339;
    time::OffsetDateTime::now_utc().format(&Rfc3339).unwrap_or_default()
}

/// `fleetd [-C <dir>] [sync | preflight]` — the project is the one enclosing the cwd (or `<dir>`).
fn main() -> Result<()> {
    let (dir, args) = project::parse_args(std::env::args().skip(1).collect())?;
    let project = project::Project::find(dir.as_deref())?;
    let load = || config::Config::load(&project);
    match args.first().map(String::as_str) {
        Some("sync") => {
            logbook::init(None)?;
            run_sync(&project, &load()?)
        }
        Some("preflight") => {
            let cfg = load()?;
            preflight::report(&checks(&project, &cfg, forge(&cfg).as_ref(), tracker(&cfg).as_ref(), &TmuxHost::new()))
        }
        Some("segments") => segments(&project, &load()?, &args[1..]),
        None => run_daemon(&project),
        Some(other) => anyhow::bail!("unknown command {other:?} — usage: fleetd [-C <dir>] [sync | preflight | segments [--since <RFC3339>] [--csv] | segments --otlp]"),
    }
}

fn segments(project: &project::Project, cfg: &config::Config, args: &[String]) -> Result<()> {
    let grafana = cfg.grafana.as_ref().ok_or_else(|| anyhow::anyhow!("fleet.toml has no [grafana] table"))?;
    let usage = "usage: fleetd segments [--since <RFC3339>] [--csv] | --otlp";
    let (mut since, mut csv) = ("", false);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--otlp" if args.len() == 1 => return grafana::dry_run(project, grafana),
            "--since" => since = it.next().ok_or_else(|| anyhow::anyhow!("{usage}"))?,
            "--csv" => csv = true,
            _ => anyhow::bail!("{usage}"),
        }
    }
    let work = ledger::telemetry::work_segments(&project.telemetry_db(), &project.ledger(), since)?;
    let segments = grafana::segments(work, grafana, time::OffsetDateTime::now_utc());
    if csv {
        print!("{}", grafana::csv(&segments)?);
        return Ok(());
    }
    for s in segments {
        println!("{}", serde_json::to_string(&s)?);
    }
    Ok(())
}

/// The deployment's forge + tracker, built from fleet.toml (`[forge] kind` picks the adapter;
/// `Config::load` already rejected a missing or unknown kind).
fn forge(cfg: &config::Config) -> Box<dyn Forge + Send + Sync> {
    let (project, prefix) = (&cfg.forge.project, cfg.ticket_prefix());
    match cfg.forge.kind {
        Some(config::ForgeKind::Github) => Box::new(github::GhForge::new(project, prefix)),
        Some(config::ForgeKind::Gitlab) | None => Box::new(gitlab::GlabForge::new(project, prefix)),
    }
}
fn tracker(cfg: &config::Config) -> Box<dyn Tracker + Send + Sync> {
    let t = &cfg.tracker;
    match t.kind {
        Some(config::TrackerKind::Filesystem) => {
            let dir = t.path.clone().unwrap_or_default(); // resolved by Config::load
            let user = t.user.clone().or_else(git_user).unwrap_or_else(|| "me".into());
            Box::new(filesystem::FsTracker::new(dir, &t.project, user))
        }
        Some(config::TrackerKind::Jira) | None => Box::new(jira::JiraTracker::new(&t.project, t.claim_label.clone(), t.points_field.clone())),
    }
}

/// `git config user.name` — the filesystem tracker's default "me".
fn git_user() -> Option<String> {
    let out = std::process::Command::new("git").args(["config", "user.name"]).output_within(crate::proc::GIT).ok()?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !name.is_empty()).then_some(name)
}

/// Every adapter's preflight + the project's runtime state + its checkout, as one checklist
/// (`fleetd preflight` prints it; the boot gate before ONLINE logs it).
fn checks(
    project: &project::Project,
    cfg: &config::Config,
    forge: &dyn Forge,
    tracker: &dyn Tracker,
    host: &dyn SessionHost,
) -> [(&'static str, Result<String>); 7] {
    [
        ("runtime", preflight::runtime(project)),
        ("project", git::GitWorktrees::new(&cfg.project.path).preflight()),
        ("health", health::preflight(cfg)),
        ("forge", forge.preflight()),
        ("tracker", tracker.preflight()),
        ("tender", preflight::tender(cfg.tender.as_deref(), tracker)),
        ("host", host.preflight()),
    ]
}

/// Open the tender, standing, if it isn't open: the fleet always has one (preflight checked it's an
/// epic). Re-opening keeps what's there.
fn open_tender(ledger: &impl Ledger, tracker: &dyn Tracker, cfg: &config::Config) -> Result<()> {
    let Some(key) = cfg.tender.as_deref().map(|k| domain::ConvoyKey(k.into())) else { return Ok(()) };
    if ConvoyRepo::active(ledger)?.iter().any(|c| c.key == key) {
        return Ok(());
    }
    let title = tracker.get(&domain::TicketKey(key.0.clone()))?.title;
    ConvoyRepo::open(ledger, &key, Some(&title), true, &now_rfc3339())?;
    tracing::info!("tender {} opened, standing", key.0);
    Ok(())
}

/// One-shot: pull the armada from the forge into the ledger. The scheduler will run
/// this on a slow cadence later; `fleetd sync` lets an operator trigger it now.
fn run_sync(project: &project::Project, cfg: &config::Config) -> Result<()> {
    preflight::runtime(project)?;
    let ledger = SqliteLedger::open(&project.ledger())?;
    let now = now_rfc3339();
    // Board first so ships can link their ticket FK.
    let tickets = sync::sync_board(&ledger, tracker(cfg).as_ref(), &now)?;
    let ships = sync::sync_armada(&ledger, forge(cfg).as_ref(), &now)?;
    println!("fleetd sync: {tickets} tickets + {ships} ships synced to the ledger");
    Ok(())
}

/// The daemon. A second fleetd on a live project is refused before it touches anything — the
/// socket, the log, the ledger (the single-writer rule). Past that, a fatal error (fleet.toml's
/// included) is logged too — `make run` starts fleetd in the background, so the log is its voice.
fn run_daemon(project: &project::Project) -> Result<()> {
    std::fs::create_dir_all(project.runtime())?;
    server::refuse_if_running(&project.socket())?;
    logbook::init(Some(&project.log()))?;
    config::Config::load(project)
        .and_then(|cfg| boot(project, cfg))
        .inspect_err(|e| tracing::error!("{e:#}"))
}

fn boot(project: &project::Project, cfg: config::Config) -> Result<()> {
    let (host, forge, tracker) = (TmuxHost::with_scratch(project.scratch()), forge(&cfg), tracker(&cfg));
    tracing::info!("preflight · {}", project.root.display());
    preflight::log(&checks(project, &cfg, forge.as_ref(), tracker.as_ref(), &host))?;
    let ledger = SqliteLedger::open(&project.ledger())?;
    open_tender(&ledger, tracker.as_ref(), &cfg)?;

    // Strike the review clones left behind while fleetd was down; a live lookout keeps its own.
    let berthed: Vec<String> = SessionRepo::live(&ledger)?
        .into_iter()
        .filter(|s| s.kind == domain::CrewKind::Lookout)
        .map(|s| s.worktree_path)
        .collect();
    if let Err(e) = git::GitWorktrees::new(&cfg.project.path).sweep_reviews(&berthed) {
        tracing::warn!("review clone sweep failed (non-fatal): {e:#}");
    }

    // Seed the snapshot once so /context isn't empty before the first poll.
    let snapshot: Snapshot = Arc::new(Mutex::new(context(&ledger, &host, &cfg.thresholds())?));

    // Built-in OTLP collector: open telemetry.db (separate from the ledger) + serve the OTLP/HTTP
    // receiver on its own thread, so cog + one-off claude spend lands in telemetry.db.
    let telemetry = Arc::new(Mutex::new(ledger::telemetry::TelemetryStore::open(&project.telemetry_db())?));
    let otel_addr = cfg.otel_addr.clone();
    let backlog = cfg.grafana.clone().map(|g| {
        let backlog = Arc::new(Mutex::new(grafana::Backlog::default()));
        let (project, telemetry, shared) = (project.clone(), telemetry.clone(), backlog.clone());
        std::thread::spawn(move || grafana::run(project, g, telemetry, shared));
        backlog
    });
    std::thread::spawn(move || {
        if let Err(e) = collector::serve(&otel_addr, telemetry) {
            tracing::error!("otlp collector exited: {e}");
        }
    });

    // The scheduler owns the ledger (single writer), paces the tickers, and drains
    // client write Commands off this channel; the server is the only sender.
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let socket = project.socket();
    let deployment = server::Deployment {
        project: cfg.project.path.clone(),
        default_branch: git::GitWorktrees::new(&cfg.project.path).default_branch()?, // preflight checked it
        stacks: forge.stacks(),
        provider_env: domain::CrewKind::ALL.iter().map(|k| (k.as_str().to_string(), cfg.provider_env(k.as_str()))).collect(),
        ci_retries: cfg.ci_retries,
    };
    // The server's own adapters + the ledger's path: it answers reads off the loop.
    let reader = server::Reader { ledger: project.ledger(), forge: self::forge(&cfg), tracker: self::tracker(&cfg) };
    let sched_snapshot = snapshot.clone();
    let pulse = scheduler::Pulse::default();
    let sched_pulse = pulse.clone();

    // Online banner — the one line that says "up, and here's what I'll do", before the
    // scheduler thread consumes cfg + ledger. It carries the trust-critical facts: the
    // reconcile MODE (LIVE drives the line; dry-run only plans), how many running cogs the
    // tmux probe re-adopted (proof the restart resumed the fleet, not cold-started it), the
    // effective cadences, and the forge target. Read it as the go/no-go after a (re)start.
    let mode = if settings::dry_run(&cfg, &ledger) { "dry-run — planning only" } else { "LIVE — driving the line" };
    tracing::info!(
        "ONLINE · {mode} · {} cogs adopted · poll {}s / sync {}s / reconcile {}s · forge {} · tracker {}",
        snapshot.lock().unwrap().len(),
        settings::poll_secs(&cfg, &ledger),
        settings::sync_secs(&cfg, &ledger),
        settings::reconcile_secs(&cfg, &ledger),
        cfg.forge.project,
        cfg.tracker.project,
    );
    std::thread::spawn(move || scheduler::run(ledger, host, forge, tracker, sched_snapshot, cfg, cmd_rx, sched_pulse, backlog));

    tracing::info!("serving context on {socket}");
    server::serve(&socket, snapshot, cmd_tx, deployment, reader, pulse) // blocks forever
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain::ports::TicketRepo;
    use domain::*;
    use std::path::Path;

    /// A fake host lets us test context derivation without a real tmux.
    struct FakeHost {
        alive: bool,
        /// How many seconds ago the last activity was (None = no activity data).
        age_secs: Option<i64>,
    }
    impl SessionHost for FakeHost {
        fn preflight(&self) -> Result<String> {
            Ok("fake".into())
        }
        fn spawn(&self, _: &str, _: &Path, _: &str) -> Result<()> {
            Ok(())
        }
        fn alive(&self, _: &str) -> Result<bool> {
            Ok(self.alive)
        }
        fn last_activity(&self, _: &str) -> Result<Option<i64>> {
            // Return an epoch instant `age_secs` in the past.
            Ok(self.age_secs.map(|a| now_epoch() - a))
        }
        fn attached(&self, _: &str) -> Result<bool> {
            Ok(false)
        }
        fn kill(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn send(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn list(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }
    }

    fn ledger_with_live_worker() -> SqliteLedger {
        let db = SqliteLedger::in_memory().unwrap();
        TicketRepo::upsert(
            &db,
            &Ticket {
                key: TicketKey("PROJ-1".into()),
                convoy: None,
                held: false,
                created_at: "t".into(),
                blocked_by: vec![],
                title: None,
                assignee: None,
                status: None,
                synced_at: None,
            },
        )
        .unwrap();
        SessionRepo::start(
            &db,
            &Session {
                id: SessionId(0),
                kind: CrewKind::Worker,
                ticket: Some(TicketKey("PROJ-1".into())),
                convoy: None,
                worktree_path: "/wt".into(),
                tmux_session: "worker-PROJ-1".into(),
                harness_session_id: None,
                created_at: "t".into(),
                ended_at: None,
                anchored_at: None,
                ship: None,
            },
        )
        .unwrap();
        db
    }

    #[test]
    fn fresh_session_is_active() {
        let db = ledger_with_live_worker();
        let cogs = context(&db, &FakeHost { alive: true, age_secs: Some(5) }, &LivenessThresholds::default()).unwrap();
        assert_eq!(cogs.len(), 1);
        assert_eq!(cogs[0].liveness, Liveness::Active);
    }

    #[test]
    fn host_gone_is_dead() {
        let db = ledger_with_live_worker();
        let cogs = context(&db, &FakeHost { alive: false, age_secs: None }, &LivenessThresholds::default()).unwrap();
        assert_eq!(cogs[0].liveness, Liveness::Dead);
    }

    #[test]
    fn stale_session_is_idle() {
        let db = ledger_with_live_worker();
        let cogs = context(&db, &FakeHost { alive: true, age_secs: Some(3600) }, &LivenessThresholds::default()).unwrap();
        assert_eq!(cogs[0].liveness, Liveness::Idle);
    }

    #[test]
    fn ended_sessions_are_not_in_context() {
        let db = ledger_with_live_worker();
        // End the only session → context is empty.
        let live = db.live().unwrap();
        db.end(&live[0].id, "t2").unwrap();
        let cogs = context(&db, &FakeHost { alive: true, age_secs: Some(5) }, &LivenessThresholds::default()).unwrap();
        assert!(cogs.is_empty());
    }
}
