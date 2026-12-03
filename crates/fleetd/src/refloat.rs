//! Refloat: nudge a cog run aground — alive at its prompt, its last turn ended on an API error (an
//! expired token, an overloaded API), so it waits on nothing and nothing wakes it. Each reconcile
//! pass sends one `MSG` to a cog that's aground and untended (its pane quiet `after_secs`, no one
//! attached), backing off ×3 per try, at most `cap` tries since it last reported. Past them, the
//! health check names it for the operator.

use crate::Cog;
use anyhow::Result;
use domain::ports::{Ledger, Harness, SessionHost};
use domain::{CrewKind, EntityKind, EventKind, HealthCheck, HealthStatus, Liveness, Session};

pub const MSG: &str = "Please continue.";

pub struct Levers {
    pub dry_run: bool,
    /// How long a pane must sit quiet before its cog is refloated, and the first try's backoff.
    pub after_secs: i64,
    /// Tries per aground run (0 = never refloat).
    pub cap: u64,
}

/// Refloat each cog that's due; the count refloated (dry-run: planned, none sent).
pub fn tick(ledger: &impl Ledger, host: &dyn SessionHost, harness: &dyn Harness, cogs: &[Cog], levers: &Levers) -> Result<usize> {
    let due = plan(ledger, host, harness, cogs, levers, crate::now_epoch())?;
    for (session, error) in &due {
        if levers.dry_run {
            tracing::info!("refloat {} (dry-run): {error}", session.tmux_session);
        } else if let Err(e) = refloat(ledger, host, session, error) {
            tracing::warn!("refloat {} failed: {e:#}", session.tmux_session);
        }
    }
    Ok(due.len())
}

/// The cogs to refloat now, each with the error it's aground on. Cheapest checks first: the
/// ledger, then tmux, then the transcript.
fn plan<'a>(
    ledger: &impl Ledger,
    host: &dyn SessionHost,
    harness: &dyn Harness,
    cogs: &'a [Cog],
    levers: &Levers,
    now: i64,
) -> Result<Vec<(&'a Session, String)>> {
    let mut due = Vec::new();
    for Cog { session: s, liveness } in cogs {
        // A dead cog heals; an anchored one holds; a hand is the operator's to drive.
        if *liveness == Liveness::Dead || s.anchored_at.is_some() || s.kind == CrewKind::Hand {
            continue;
        }
        let tries = ledger.refloats(&s.id)?;
        if tries.len() as u64 >= levers.cap {
            continue;
        }
        let backoff = levers.after_secs.saturating_mul(3_i64.saturating_pow(tries.len() as u32));
        let rested = tries.last().is_none_or(|t| crate::reconcile::instant(&t.created_at).is_some_and(|at| now - at.unix_timestamp() >= backoff));
        let quiet = host.last_activity(&s.tmux_session)?.is_some_and(|at| now - at >= levers.after_secs);
        if !rested || !quiet || host.attached(&s.tmux_session)? {
            continue;
        }
        if let Some(error) = harness.aground(s)? {
            due.push((s, error));
        }
    }
    Ok(due)
}

fn refloat(ledger: &impl Ledger, host: &dyn SessionHost, s: &Session, error: &str) -> Result<()> {
    host.send(&s.tmux_session, MSG)?;
    tracing::warn!("refloated {}: {error}", s.tmux_session);
    ledger.append(
        &crate::now_rfc3339(),
        EventKind::CogRefloated,
        EntityKind::Session,
        &s.id.0.to_string(),
        &serde_json::json!({ "kind": s.kind.as_str(), "ticket": s.ticket, "convoy": s.convoy, "error": error }),
    )?;
    Ok(())
}

/// The health check's word on a lookout's berth: each live lookout whose clone Claude Code doesn't
/// hold trusted waits at its trust prompt, and reviews nothing (KNOWN_ISSUES).
pub fn untrusted(ledger: &impl Ledger) -> Result<HealthCheck> {
    let waiting: Vec<String> = ledger
        .live()?
        .into_iter()
        .filter(|s| s.kind == domain::CrewKind::Lookout && !crate::claude::trusted(std::path::Path::new(&s.worktree_path)))
        .map(|s| s.tmux_session)
        .collect();
    let (status, detail) = match waiting.is_empty() {
        true => (HealthStatus::Ok, None),
        false => (HealthStatus::Warn, Some(format!("at Claude Code's trust prompt: {} — answer it in the pane, or `fleetc sink` it", waiting.join(", ")))),
    };
    Ok(HealthCheck { group: "Crew".into(), name: "lookout-trust".into(), about: "every lookout's review clone is trusted, so it starts reviewing".into(), status, detail })
}

/// The health check's word on the crew: each live cog its `cap` tries left aground, and the error.
pub fn health(ledger: &impl Ledger, cap: u64) -> Result<HealthCheck> {
    let mut stranded = Vec::new();
    for s in ledger.live()? {
        let tries = ledger.refloats(&s.id)?;
        if cap > 0 && tries.len() as u64 >= cap {
            let error = tries.last().and_then(|t| t.payload["error"].as_str()).unwrap_or_default().to_string();
            stranded.push(format!("{} ({error})", s.tmux_session));
        }
    }
    let (status, detail) = match stranded.is_empty() {
        true => (HealthStatus::Ok, None),
        false => (HealthStatus::Warn, Some(format!("aground past {cap} refloats: {} — fix the cause, then `fleetc send` it", stranded.join("; ")))),
    };
    Ok(HealthCheck { group: "Crew".into(), name: "aground".into(), about: "no cog sits aground on an API error past its refloats".into(), status, detail })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ledger::SqliteLedger;
    use domain::ports::{EventLog, ReportRepo, SessionRepo};
    use domain::{CogState, Report, SailorState, SessionId, TicketKey};
    use std::cell::RefCell;
    use std::path::Path;

    const NOW: i64 = 1_800_000_000;

    #[derive(Default)]
    struct Host {
        quiet_for: i64,
        attached: bool,
        sent: RefCell<Vec<String>>,
    }
    impl SessionHost for Host {
        fn preflight(&self) -> Result<String> {
            Ok(String::new())
        }
        fn spawn(&self, _: &str, _: &Path, _: &str) -> Result<()> {
            Ok(())
        }
        fn alive(&self, _: &str) -> Result<bool> {
            Ok(true)
        }
        fn last_activity(&self, _: &str) -> Result<Option<i64>> {
            Ok(Some(NOW - self.quiet_for))
        }
        fn attached(&self, _: &str) -> Result<bool> {
            Ok(self.attached)
        }
        fn kill(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn send(&self, name: &str, text: &str) -> Result<()> {
            self.sent.borrow_mut().push(format!("{name}: {text}"));
            Ok(())
        }
        fn list(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    struct Aground(Option<&'static str>);
    impl Harness for Aground {
        fn aground(&self, _: &Session) -> Result<Option<String>> {
            Ok(self.0.map(String::from))
        }
    }

    const LEVERS: Levers = Levers { dry_run: false, after_secs: 300, cap: 3 };

    fn sailor(db: &impl Ledger, kind: CrewKind) -> Cog {
        let key = TicketKey("PROJ-1".into());
        let ticket = domain::Ticket {
            key: key.clone(),
            convoy: None,
            held: false,
            created_at: "t".into(),
            blocked_by: Vec::new(),
            title: None,
            assignee: None,
            status: None,
            synced_at: None,
        };
        domain::ports::TicketRepo::upsert(db, &ticket).unwrap();
        let s = Session {
            id: SessionId(0),
            kind,
            ticket: Some(key),
            convoy: None,
            worktree_path: "/wt".into(),
            tmux_session: "sailor-PROJ-1".into(),
            harness_session_id: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            ended_at: None,
            anchored_at: None,
            ship: None,
        };
        let id = SessionRepo::start(db, &s).unwrap().unwrap();
        Cog { session: Session { id, ..s }, liveness: Liveness::Idle }
    }

    fn due(db: &impl Ledger, host: &Host, harness: &Aground, cog: &Cog, now: i64) -> usize {
        plan(db, host, harness, std::slice::from_ref(cog), &LEVERS, now).unwrap().len()
    }

    /// A refloat recorded `secs_ago` before `NOW`.
    fn refloated(db: &impl Ledger, cog: &Cog, secs_ago: i64) {
        let at = time::OffsetDateTime::from_unix_timestamp(NOW - secs_ago).unwrap();
        let at = at.format(&time::format_description::well_known::Rfc3339).unwrap();
        db.append(&at, EventKind::CogRefloated, EntityKind::Session, &cog.session.id.0.to_string(), &serde_json::json!({ "error": "API Error: x" }))
            .unwrap();
    }

    #[test]
    fn only_a_cog_aground_untended_and_quiet_is_refloated() {
        let db = SqliteLedger::in_memory().unwrap();
        let cog = sailor(&db, CrewKind::Sailor);
        let quiet = Host { quiet_for: 600, ..Host::default() };
        assert_eq!(due(&db, &quiet, &Aground(Some("API Error: x")), &cog, NOW), 1);
        assert_eq!(due(&db, &quiet, &Aground(None), &cog, NOW), 0, "its turn didn't end on an API error");
        assert_eq!(due(&db, &Host { quiet_for: 60, ..Host::default() }, &Aground(Some("x")), &cog, NOW), 0, "its pane moved lately");
        assert_eq!(due(&db, &Host { quiet_for: 600, attached: true, ..Host::default() }, &Aground(Some("x")), &cog, NOW), 0, "someone's in its pane");
        let hand = sailor(&db, CrewKind::Hand);
        assert_eq!(due(&db, &quiet, &Aground(Some("x")), &hand, NOW), 0, "a hand is the operator's");
        let dead = Cog { liveness: Liveness::Dead, ..sailor(&db, CrewKind::Worker) };
        assert_eq!(due(&db, &quiet, &Aground(Some("x")), &dead, NOW), 0, "a dead cog heals");
    }

    #[test]
    fn tries_back_off_threefold_up_to_the_cap_and_a_report_starts_afresh() {
        let db = SqliteLedger::in_memory().unwrap();
        let cog = sailor(&db, CrewKind::Sailor);
        let (host, harness) = (Host { quiet_for: 600, ..Host::default() }, Aground(Some("API Error: x")));
        refloated(&db, &cog, 600);
        assert_eq!(due(&db, &host, &harness, &cog, NOW), 0, "the second try waits 15 min");
        assert_eq!(due(&db, &host, &harness, &cog, NOW + 300), 1);
        refloated(&db, &cog, 0);
        assert_eq!(due(&db, &host, &harness, &cog, NOW + 2699), 0, "the third waits 45 min");
        assert_eq!(due(&db, &host, &harness, &cog, NOW + 2700), 1);
        refloated(&db, &cog, 0);
        assert_eq!(due(&db, &host, &harness, &cog, NOW + 100_000), 0, "three tries, then it's the operator's");
        let warn = health(&db, 3).unwrap();
        assert_eq!(warn.status, HealthStatus::Warn);
        assert!(warn.detail.unwrap().contains("sailor-PROJ-1 (API Error: x)"));

        let report = Report { session: cog.session.id.clone(), state: CogState::Sailor(SailorState::Sleeping), last_action: None, reported_at: "2026-01-02T00:00:00Z".into() };
        ReportRepo::record(&db, &report).unwrap();
        assert_eq!(due(&db, &host, &harness, &cog, NOW), 1, "it reported since: a new run");
        assert_eq!(health(&db, 3).unwrap().status, HealthStatus::Ok);
    }

    #[test]
    fn a_refloat_sends_the_nudge_and_records_it_and_a_dry_run_sends_nothing() {
        let db = SqliteLedger::in_memory().unwrap();
        let cogs = [sailor(&db, CrewKind::Admiral)];
        let host = Host { quiet_for: 10_000_000_000, ..Host::default() };
        let dry = Levers { dry_run: true, ..LEVERS };
        assert_eq!(tick(&db, &host, &Aground(Some("API Error: x")), &cogs, &dry).unwrap(), 1);
        assert!(host.sent.borrow().is_empty() && db.refloats(&cogs[0].session.id).unwrap().is_empty());
        assert_eq!(tick(&db, &host, &Aground(Some("API Error: x")), &cogs, &LEVERS).unwrap(), 1);
        assert_eq!(*host.sent.borrow(), vec!["sailor-PROJ-1: Please continue.".to_string()]);
        assert_eq!(db.refloats(&cogs[0].session.id).unwrap()[0].payload["error"], "API Error: x");
        assert_eq!(tick(&db, &host, &Aground(Some("x")), &cogs, &Levers { cap: 0, ..LEVERS }).unwrap(), 0, "cap 0: never");
    }
}
