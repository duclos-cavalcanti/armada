//! reconcile — the gap-closer (PLAN §reconcile), fleetd's ledger-driven mirror of
//! converge.sh. It closes the gap between intent (orders/board) and reality
//! (sessions/ships/Jira) via four moves: **spawn, handoff, reap, heal**.
//!
//! `plan` computes the actions (reads only). `tick(…, dry_run)` applies them through the
//! ports: `dry_run=true` records the plan as a `TickRan` event and executes nothing;
//! `dry_run=false` applies each action (Spawn is live; handoff/reap/heal land next) and
//! records what ran + what failed (a per-action failure is never fatal). The scheduler
//! still calls `tick_dry_run` until config wires the flag (PLAN §7 Gate D/E).
//!
//! Triggers blend the cog's self-REPORT (`fleetc status`) with DERIVED liveness:
//! - spawn:    a Ready, dispatched ticket (an `Order`) with no session.
//! - handoff:  a live builder (worker/hand) whose latest report is `concluded`, with
//!   no live sailor — the reported state is the signal, not `ended_at`.
//! - reap:     a merged ship (while a live session OR its open order remains) or a
//!   terminal ticket with a live session.
//! - heal:     a Dead WARM cog (worker/hand) that didn't deliberately stop — a crash → respawn.
//! - stand_down: a Dead COLD cog (sailor) — its one-shot watch is over → end the session so the
//!   sweep trigger can re-launch on the next change (a crash looks identical; it re-fires too).
//! - capped:   a sailor due on a ticket that needed `max_rulings` of the operator's rulings since
//!   it was last weighed → anchored and escalated to the operator: its sailor stands by for the
//!   ruling, which weighs the ticket (restarting the count) and goes to it.
//! - lookout:   one cog per ALLIED ship under review (not ours), up to `lookouts` at once. An allied
//!   open ship whose code changed since its last review (head_sha ≠ reviewed) → launch a lookout on
//!   it, oldest MR first (fleetd marks it reviewed at dispatch); it reviews its one ship and reports
//!   `reviewed`, and reconcile stands it down.
//! - captain:   one cold captain per ACTIVE convoy — launched once the convoy has rested
//!   `captain_sleep_secs` since its last captain finished, stood down when it reports `done`.

use crate::config::{Effort, Rig};
use crate::now_rfc3339;
use crate::Cog;
use anyhow::{anyhow, Context, Result};
use domain::ports::{Ledger, 
    ConvoyRepo, Forge, LookoutRepo, OrderRepo, ReportRepo, SessionHost,
    SessionRepo, ShipRepo, TicketRepo, Tracker,
};
use domain::{
    AmendmentOutcome, Classification, CogState, ConvoyKey, CrewKind, EntityKind, EventKind, HandState, Inspection,
    Liveness, LinePolicy, LookoutState, Order, PipelineStatus, Report, Session, SessionId, Ship, ShipId, ShipSnapshot, ShipState, Ticket,
    TicketKey, TicketStatus, Verdict, WorkerState,
};
use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;

/// A planned reconcile action (the intent; the executor applies it later).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Spawn { ticket: String, kind: String },    // launch the crew for a Ready dispatched ticket
    Handoff { ticket: String },                // builder done → Jira In QA + reap the builder
    Reap { ticket: String },                   // merged/terminal → end session + Jira Done
    Heal { ticket: String, kind: String },     // dead WARM session (worker/hand) → respawn in place
    Wake { ticket: String },                   // a waiting worker's blockers all merged → resume it
    TrialsWake { ticket: String },             // a worker on trials: its MR's pipeline ended → green: up for review; red: resume it to repair
    ReviewWake { ticket: String },             // a worker in review: a lookout reviewed its head → resume it with the review
    StandDown { ticket: String, kind: String }, // dead COLD session (sailor) → end it; re-spawn on change. A boatswain too
    LaunchCaptain { convoy: String },          // active convoy with a pass of work + no live captain → launch
    StandDownCaptain { convoy: String },       // captain finished its pass / convoy gone → end its session
    LaunchNavigator { convoy: String },
    StandDownNavigator { convoy: String },
    LaunchSailor { ticket: String },           // open ship changed since last sweep → launch a sailor
    Cede { ticket: String },
    Capped { ticket: String, rulings: u64 },   // a sailor due, but the ticket needed max_rulings rulings → anchor + escalate it
    LaunchLookout { iid: i64 },                // an ally's ship changed, or a worker asked review of ours → launch a lookout on it
    StandDownLookout { session: i64 },         // a lookout finished its review (or its ship sank) → end its session
    LaunchBoatswain { ticket: String },
}

/// Compute the reconcile plan from ledger state + the live cogs (session + derived
/// liveness). Pure (reads only). `cogs` carry liveness for the heal/terminal checks; `stacks` is
/// the forge's capability (`Forge::stacks`) — without it, no STACKED spawn and no BLOCK.
pub fn plan(ledger: &impl Ledger, cogs: &[Cog], stacks: bool, levers: &Levers) -> Result<Vec<Action>> {
    let &LinePolicy { captain_sleep_secs, navigator_sleep_secs, boatswains, lookouts, self_lookouts, review_settle_secs, max_rulings, .. } = &levers.policy;
    let mut actions = Vec::new();

    // DISPATCH — iterate the order queue (intent). Spawn a CLEAN (all blockers terminal) ticket OR
    // a STACKED one — a child whose single in-flight blocker has an open ship to fork from. STACKED
    // starts early off the parent's branch (the producer cut the worktree there) instead of waiting
    // for the parent to merge; `tend_blocks` + the parent-targeted MR handle order + rebase-loop.
    let armada = ledger.armada()?;
    let held_paths = path_held(ledger)?;
    for order in ledger.queue()? {
        let ticket = match TicketRepo::get(ledger, &order.ticket)? {
            Some(t) => t,
            None => continue,
        };
        if order.auto_impl && off_path(&held_paths, &ticket) {
            continue;
        }
        // A worker is frontier work — spawn only on a READY (To Do, blockers terminal) or STACKED
        // ticket. A hand is operator intent — spawn it wherever the operator dispatched it, whatever
        // the ticket's status (it's not frontier work; the operator drives it by hand).
        // STACKED only for a real stack: the order forks off the parent's branch.
        let spawnable = !order.auto_impl
            || is_ready(ledger, &ticket)?
            || stack_base(ledger, &ticket, &armada, stacks)?.is_some_and(|base| base == order.fork_from);
        if order.builder_due(&SessionRepo::for_ticket(ledger, &order.ticket)?) && spawnable {
            let kind = if order.auto_impl { CrewKind::Worker } else { CrewKind::Hand };
            actions.push(Action::Spawn { ticket: order.ticket.0.clone(), kind: kind.as_str().into() });
        }
    }

    // Merged-ship REAP — iterate our ships (allies have no ticket).
    for ship in ledger.armada()? {
        let tkey = match &ship.ticket {
            Some(k) => k,
            None => continue,
        };
        let snap = match ShipRepo::snapshot(ledger, &ship.id)? {
            Some(s) => s,
            None => continue,
        };
        if snap.state == ShipState::Merged {
            // Reap while there's anything left to clean up: a live session to end, OR the open
            // order to retire. The cold sailor usually stands down (no live session) before the
            // merge lands, so the open order is the "not yet reaped" marker that drives Jira Done.
            let live = SessionRepo::for_ticket(ledger, tkey)?.iter().any(|s| s.ended_at.is_none());
            let order_open = OrderRepo::get(ledger, tkey)?.is_some();
            if live || order_open {
                actions.push(Action::Reap { ticket: tkey.0.clone() });
            }
        } else if matches!(snap.state, ShipState::Open | ShipState::Draft) {
            // LaunchSailor — the cold-loop sweep trigger. Two reasons to launch a sailor on an open
            // ship with no attendant: (1) it CHANGED since the last sweep (fingerprint ≠ swept), or
            // (2) it still NEEDS WORK — a conflict / open threads / failed pipeline that no sailor is
            // on. (2) is the safety net: fingerprint-change alone misses a broken-but-unchanged ship
            // whose escalated attendant was sunk or crashed. Loop-safe via the live-sailor lock — a
            // sailor that can't resolve a needy ship escalates and holds the slot, so it never re-
            // fires (a sailor must escalate, never sleep, on a needy ship — see sailor.md).
            // Gated to ships the fleet DISPATCHED as AUTO work: an order with `auto_impl` (a worker's
            // ship, landed by a cold-loop sailor) + a worktree to sweep in. A manual order (a hand,
            // operator-driven) or an un-dispatched ship gets NO sailor — the fleet doesn't land work
            // it didn't commission. Also gated: not held, and no live sailor already on it (the lock).
            // An open blocker does NOT gate the sweep — only the merge: `fleetc arm` refuses while the
            // ticket is blocked (the forge-neutral merge order, for forges without MR dependencies).
            // The blocked bit rides the fingerprint, so the blocker landing is itself a change: it
            // launches the sweep that arms.
            // Gated too: a ticket back in To Do (a rework) or with a builder at work is the builder's
            // — one cog in a worktree at a time; the handoff brings the sailor back.
            // And held while its review settles: threads that moved within `review_settle_secs` may be
            // a reviewer mid-review, and a sweep now would answer them and move the head under the
            // rest. It waits for the threads to hold still, unless a conflict or a red pipeline needs
            // the sailor at once.
            // And capped: a ticket that needed `max_rulings` of the operator's rulings since it was
            // last weighed gets no sweep. It's anchored and escalated to the operator instead, its
            // sailor standing by for the ruling (see `capped`).
            let auto = OrderRepo::get(ledger, tkey)?.is_some_and(|o| o.auto_impl && o.worktree_path.is_some())
                && TicketRepo::peer(ledger, tkey)?.is_none();
            let ticket = TicketRepo::get(ledger, tkey)?;
            let held = ticket.as_ref().is_some_and(|t| t.held);
            let todo = ticket.as_ref().is_some_and(|t| t.status == Some(TicketStatus::Todo));
            let live: Vec<CrewKind> =
                SessionRepo::for_ticket(ledger, tkey)?.into_iter().filter(|s| s.ended_at.is_none()).map(|s| s.kind).collect();
            let live_sailor = live.contains(&CrewKind::Sailor);
            let live_builder = live.iter().any(|k| matches!(k, CrewKind::Worker | CrewKind::Hand));
            let blocked = has_open_blocker(ledger, tkey)?;
            let changed = Some(ship_fingerprint(&snap, blocked, settled_amendments(ledger, tkey)?)) != ship.swept;
            let urgent = conflicted(&snap) || snap.pipeline == Some(PipelineStatus::Failed);
            let settled = urgent || rested(ledger.threads_changed_at(&ship.id)?.as_deref(), review_settle_secs);
            let unheard = ledger.unheard_ruling(tkey)?.is_some();
            if auto && !held && !todo && !live_sailor && !live_builder && settled && (needs_work(&snap, blocked) || changed || unheard) {
                let rulings = ledger.rulings_since_weigh(tkey)?;
                actions.push(if rulings >= max_rulings {
                    Action::Capped { ticket: tkey.0.clone(), rulings }
                } else {
                    Action::LaunchSailor { ticket: tkey.0.clone() }
                });
            }
        }
    }

    // TERMINAL-REAP with no cog left: a Done / Cancelled ticket (by the tracker, or a decommission)
    // whose order is still open reaps all the same — the order, the worktree. The pass below reaps
    // the ones with a live cog.
    for order in OrderRepo::queue(ledger)? {
        let status = TicketRepo::get(ledger, &order.ticket)?.and_then(|t| t.status);
        let terminal = matches!(status, Some(TicketStatus::Done) | Some(TicketStatus::Cancelled));
        let live = SessionRepo::for_ticket(ledger, &order.ticket)?.iter().any(|s| s.ended_at.is_none());
        let reap = Action::Reap { ticket: order.ticket.0.clone() };
        if terminal && !live && !actions.contains(&reap) {
            actions.push(reap);
        } else if !terminal && TicketRepo::peer(ledger, &order.ticket)?.is_some() {
            actions.push(Action::Cede { ticket: order.ticket.0.clone() });
        }
    }

    // HANDOFF + terminal-REAP + HEAL — per live cog, blending its report with liveness.
    for cog in cogs {
        // Ticketless cogs (captains, standing singletons) aren't part of the per-ticket
        // handoff/reap plan — skip them here.
        let Some(tkey) = &cog.session.ticket else { continue };
        if matches!(cog.session.kind, CrewKind::Boatswain | CrewKind::Admiral) {
            continue;
        }
        let status = TicketRepo::get(ledger, tkey)?.and_then(|t| t.status);
        if matches!(status, Some(TicketStatus::Done) | Some(TicketStatus::Cancelled)) {
            actions.push(Action::Reap { ticket: tkey.0.clone() });
            continue;
        }
        let state = ReportRepo::latest(ledger, &cog.session.id)?.map(|r| r.state);
        // A hand that reported `done` (work with no MR) → close the ticket as a merge would.
        if state == Some(CogState::Hand(HandState::Done)) {
            actions.push(Action::Reap { ticket: tkey.0.clone() });
            continue;
        }
        // A builder that reported `concluded` → hand off to a sailor (unless one's live).
        if matches!(cog.session.kind, CrewKind::Worker | CrewKind::Hand)
            && state.is_some_and(|s| s.is_concluded())
        {
            let live_sailor = SessionRepo::for_ticket(ledger, tkey)?
                .iter()
                .any(|s| s.kind == CrewKind::Sailor && s.ended_at.is_none());
            if !live_sailor {
                actions.push(Action::Handoff { ticket: tkey.0.clone() });
            }
            continue;
        }
        // A sailor that reported `sleeping` swept clean and is now idling — still LIVE, because
        // `claude --agent` doesn't self-exit. This self-report is the graceful cold-loop reap:
        // stand it down (end the session + kill the idle tmux) so the sweep trigger re-launches
        // on the next change. Unlike the Dead path below, the cog is alive, so the StandDown's
        // host.kill does the real work. An operator anchor still outranks it.
        if cog.session.kind == CrewKind::Sailor
            && state.is_some_and(|s| s.is_done())
            && cog.session.anchored_at.is_none()
        {
            actions.push(Action::StandDown { ticket: tkey.0.clone(), kind: "sailor".into() });
            continue;
        }
        // A worker WAITING on its blockers (it can't conclude while one is open) is woken once they
        // have all merged — healed first if it died meanwhile; the next tick wakes the healed cog.
        if state == Some(CogState::Worker(WorkerState::Waiting)) && cog.session.anchored_at.is_none() {
            let blockers = TicketRepo::get(ledger, tkey)?.map(|t| t.blocked_by).unwrap_or_default();
            if open_blockers(ledger, &blockers)?.is_empty() {
                actions.push(match cog.liveness {
                    Liveness::Dead => Action::Heal { ticket: tkey.0.clone(), kind: "worker".into() },
                    _ => Action::Wake { ticket: tkey.0.clone() },
                });
            }
            continue;
        }
        // A worker on TRIALS pushed and stopped while its MR's pipeline runs the tests. Once the
        // pipeline on its head ends, fleetd takes it from there — healed first if it died meanwhile.
        // The forge reports only the head's own pipeline (none yet, just after a push), so an
        // earlier head's result never reads as this one's.
        if state == Some(CogState::Worker(WorkerState::Trials)) && cog.session.anchored_at.is_none() {
            if let Some(ship) = armada.iter().find(|s| s.ticket.as_ref() == Some(tkey) && s.ended_at.is_none()) {
                let finished = ShipRepo::snapshot(ledger, &ship.id)?.and_then(|snap| snap.pipeline).is_some_and(|p| p.finished());
                if finished {
                    actions.push(match cog.liveness {
                        Liveness::Dead => Action::Heal { ticket: tkey.0.clone(), kind: "worker".into() },
                        _ => Action::TrialsWake { ticket: tkey.0.clone() },
                    });
                }
            }
            continue;
        }
        // A worker in REVIEW pushed its MR for a lookout and stopped. Once a lookout has reviewed its
        // head and stood down, it is woken with the review — healed first if it died meanwhile.
        if state == Some(CogState::Worker(WorkerState::Review)) && cog.session.anchored_at.is_none() {
            if let Some(ship) = armada.iter().find(|s| s.ticket.as_ref() == Some(tkey) && s.ended_at.is_none()) {
                let head = ShipRepo::snapshot(ledger, &ship.id)?.map(|snap| snap.head_sha);
                if head.is_some() && ship.reviewed == head && !lookout_on(ledger, &ship.id)? {
                    actions.push(match cog.liveness {
                        Liveness::Dead => Action::Heal { ticket: tkey.0.clone(), kind: "worker".into() },
                        _ => Action::ReviewWake { ticket: tkey.0.clone() },
                    });
                }
            }
            continue;
        }
        // Dead by liveness, with no deliberate-stop report → the host process is gone. A WARM
        // cog (worker/hand) is a crash → heal (respawn in place, resume from its status drop). A
        // COLD cog (sailor) has finished its one-shot watch — a clean exit and a crash look
        // identical (both Dead) → stand it down (end the session) so the sweep trigger re-launches
        // on the next change. An ESCALATED cog, worker or sailor, waits on the operator: heal it in
        // place too, so a restart doesn't strand its pane and transcript. An operator anchor is the
        // authoritative hold: never touch an anchored session, even if it died before self-reporting
        // `anchored`.
        let paused = state.is_some_and(|s| s.is_paused());
        if cog.liveness == Liveness::Dead && !paused && cog.session.anchored_at.is_none() {
            let (ticket, kind) = (tkey.0.clone(), cog.session.kind.as_str().into());
            let warm = matches!(cog.session.kind, CrewKind::Worker | CrewKind::Hand);
            actions.push(if warm || state.is_some_and(|s| s.is_escalated()) {
                Action::Heal { ticket, kind }
            } else {
                Action::StandDown { ticket, kind }
            });
        }
    }

    // CAPTAIN — the port of converge's `reconcile_foremen`, keyed on the convoy (ex board file):
    // one captain per ACTIVE convoy, COLD-looped. Unlike a worker, a captain is a one-shot — it
    // wakes, dispatches its convoy's ready tickets (or closes a fully-delivered convoy, or finds
    // nothing) and reports
    // `done`. `claude --agent` never exits by itself, so that report (or a Dead process) ends the
    // pass. The DB `one_live_captain_per_convoy` lock backstops a double spawn.
    let active = ConvoyRepo::active(ledger)?;
    // STAND DOWN a captain that finished its pass (`done` or Dead) or has no active convoy left to
    // command — unless the operator anchored it. Its finish starts the convoy's rest.
    let mut stood_down = Vec::new();
    for cog in cogs {
        if cog.session.kind != CrewKind::Captain || cog.session.ended_at.is_some() {
            continue;
        }
        let Some(convoy) = &cog.session.convoy else { continue };
        let convoy_active = active.iter().any(|c| &c.key == convoy);
        let done = ReportRepo::latest(ledger, &cog.session.id)?.is_some_and(|r| r.state.is_done());
        if cog.session.anchored_at.is_none() && (done || cog.liveness == Liveness::Dead || !convoy_active) {
            actions.push(Action::StandDownCaptain { convoy: convoy.0.clone() });
            stood_down.push(convoy);
        }
    }
    // LAUNCH a captain for an active convoy with no captain alive on it (one stood down above
    // finishes now) that has rested `captain_sleep_secs` since its last captain finished. A dumb
    // loop: the captain looks, and finding nothing, leaves. An operator-anchored convoy (its hold
    // lives here, on the trigger source) is skipped — no relaunch while the anchor stands. So is a
    // standing convoy holding no open ticket: nothing to dispatch or inspect, and nothing to close.
    for convoy in &active {
        if convoy.anchored_at.is_some() || (convoy.standing && !holds_open_ticket(ledger, &convoy.key)?) {
            continue;
        }
        let has_live_captain = stood_down.contains(&&convoy.key)
            || cogs.iter().any(|c| {
                c.session.kind == CrewKind::Captain
                    && c.session.ended_at.is_none()
                    && c.liveness != Liveness::Dead
                    && c.session.convoy.as_ref() == Some(&convoy.key)
            });
        let finished = ledger.last_captain_finish(&convoy.key)?;
        let launched = ledger.last_captain_launch(&convoy.key)?;
        let due = has_urgent_work(ledger, convoy, launched.as_deref())?
            || (rested(finished.as_deref(), captain_sleep_secs) && has_paced_work(ledger, convoy, &armada, stacks, &held_paths)?);
        if !has_live_captain && due {
            actions.push(Action::LaunchCaptain { convoy: convoy.key.0.clone() });
        }
    }

    // NAVIGATOR — every convoy with a goal, under way and not standing, gets one: a pass over its
    // critical path once the convoy moved since its last finish (`convoy_changed_since`), and has
    // rested `navigator_sleep_secs` since. STAND DOWN one that reported `done`, died, or whose convoy
    // is no longer navigable; an escalated one waits in its pane. An operator anchor holds it.
    let navigable = |c: &domain::Convoy| c.goal.is_some() && c.anchored_at.is_none() && !c.standing;
    let mut charted = Vec::new();
    for cog in cogs {
        if cog.session.kind != CrewKind::Navigator || cog.session.ended_at.is_some() {
            continue;
        }
        let Some(convoy) = &cog.session.convoy else { continue };
        let navigated = active.iter().any(|c| &c.key == convoy && navigable(c));
        let done = ReportRepo::latest(ledger, &cog.session.id)?.is_some_and(|r| r.state.is_done());
        if cog.session.anchored_at.is_none() && (done || cog.liveness == Liveness::Dead || !navigated) {
            actions.push(Action::StandDownNavigator { convoy: convoy.0.clone() });
            charted.push(convoy);
        }
    }
    for convoy in active.iter().filter(|c| navigable(c)) {
        let live = charted.contains(&&convoy.key)
            || cogs.iter().any(|c| {
                c.session.kind == CrewKind::Navigator
                    && c.session.ended_at.is_none()
                    && c.liveness != Liveness::Dead
                    && c.session.convoy.as_ref() == Some(&convoy.key)
            });
        let finished = ledger.last_navigator_finish(&convoy.key)?;
        let moved = match finished.as_deref() {
            Some(at) => ledger.convoy_changed_since(&convoy.key, at)?,
            None => true,
        };
        if !live && moved && rested(finished.as_deref(), navigator_sleep_secs) {
            actions.push(Action::LaunchNavigator { convoy: convoy.key.0.clone() });
        }
    }

    // LOOKOUTS — a lookout reviews ONE ship: an ally's (an MR we don't own: no fleet order), up to
    // `lookouts` at once, or one of ours a worker put up for review, up to `self_lookouts` (-1 = no
    // cap, 0 = none). STAND DOWN one that reported `reviewed`, died, or whose ship merged or closed —
    // unless the operator anchored it. Then, unless the operator anchored the lookouts, LAUNCH on each
    // ship with no lookout on it whose head isn't reviewed (head_sha ≠ reviewed), oldest MR first: an
    // ally's open ship once its head has held still `review_settle_secs`, or ours while its worker is in
    // `review`. fleetd marks it reviewed at launch.
    // A failed health check holds the launches (the guards a lookout relies on are off); stand-downs go on.
    let (mut seated, mut seated_ours, mut watched) = (0, 0, Vec::new());
    for cog in cogs {
        if cog.session.kind != CrewKind::Lookout || cog.session.ended_at.is_some() {
            continue;
        }
        let done = ReportRepo::latest(ledger, &cog.session.id)?.is_some_and(|r| r.state.is_done());
        let ship = cog.session.ship.as_ref();
        let sunk = match ship {
            Some(id) => !afloat(ledger, &armada, id)?,
            None => false,
        };
        if cog.session.anchored_at.is_none() && (done || cog.liveness == Liveness::Dead || sunk) {
            actions.push(Action::StandDownLookout { session: cog.session.id.0 });
        } else {
            match ship.and_then(|id| armada.iter().find(|s| &s.id == id)) {
                Some(s) if is_ours(ledger, s)? => seated_ours += 1,
                _ => seated += 1,
            }
            watched.extend(ship);
        }
    }
    if levers.healthy && !LookoutRepo::anchored(ledger)? {
        let (mut due, mut due_ours) = (Vec::new(), Vec::new());
        for ship in &armada {
            if ship.ended_at.is_some() || watched.contains(&&ship.id) {
                continue; // closed, or under review
            }
            let Some(snap) = ShipRepo::snapshot(ledger, &ship.id)? else { continue };
            if ship.reviewed.as_deref() == Some(snap.head_sha.as_str()) {
                continue; // its head is reviewed
            }
            let key = (instant(&ship.created_at), ship.iid);
            if !is_ours(ledger, ship)? {
                if snap.state == ShipState::Open && rested(ledger.head_changed_at(&ship.id)?.as_deref(), review_settle_secs) {
                    due.push(key);
                }
            } else if ship.ticket.as_ref().map(|t| in_review(ledger, t)).transpose()?.unwrap_or(false) {
                due_ours.push(key); // a draft: the worker's own MR, put up for review
            }
        }
        due.sort();
        due_ours.sort();
        actions.extend(due.into_iter().take(room(lookouts, seated)).map(|(_, iid)| Action::LaunchLookout { iid }));
        actions.extend(due_ours.into_iter().take(room(self_lookouts, seated_ours)).map(|(_, iid)| Action::LaunchLookout { iid }));
    }

    for cog in cogs.iter().filter(|c| c.session.kind == CrewKind::Admiral && c.liveness == Liveness::Dead) {
        if let Some(tkey) = &cog.session.ticket {
            actions.push(Action::StandDown { ticket: tkey.0.clone(), kind: CrewKind::Admiral.as_str().into() });
        }
    }
    let anchored: HashSet<&ConvoyKey> = active.iter().filter(|c| c.anchored_at.is_some()).map(|c| &c.key).collect();
    let at_anchor = |ticket: &TicketKey| -> Result<bool> {
        Ok(TicketRepo::get(ledger, ticket)?.and_then(|t| t.convoy).is_some_and(|c| anchored.contains(&c)))
    };
    let mut seated = 0;
    for cog in cogs {
        if cog.session.kind != CrewKind::Boatswain || cog.session.ended_at.is_some() {
            continue;
        }
        let Some(tkey) = &cog.session.ticket else { continue };
        let grooming = ledger.not_ready(tkey)?.is_some_and(|at| domain::after(&cog.session.created_at, &at));
        let open = TicketRepo::get(ledger, tkey)?.is_some_and(|t| !matches!(t.status, Some(TicketStatus::Done | TicketStatus::Cancelled)));
        let done = ReportRepo::latest(ledger, &cog.session.id)?.is_some_and(|r| r.state.is_done());
        if cog.liveness == Liveness::Dead || !grooming || !open || done || at_anchor(tkey)? {
            actions.push(Action::StandDown { ticket: tkey.0.clone(), kind: CrewKind::Boatswain.as_str().into() });
        } else {
            seated += 1;
        }
    }
    let rank = Ranker::new(ledger, levers)?;
    let mut due = Vec::new();
    for (ticket, at) in ledger.awaiting_boatswain()? {
        if !at_anchor(&ticket)? {
            due.push((ticket, at));
        }
    }
    due.sort_by_key(|(ticket, _)| rank.of(ticket));
    actions.extend(due.into_iter().take(room(boatswains, seated)).map(|(ticket, _)| Action::LaunchBoatswain { ticket: ticket.0 }));

    // De-dup identical actions (e.g. a merged ship + terminal ticket both → one Reap).
    let mut seen: Vec<Action> = Vec::new();
    actions.retain(|a| {
        if seen.contains(a) {
            false
        } else {
            seen.push(a.clone());
            true
        }
    });
    meter(ledger, cogs, levers, actions)
}

/// METER — at most `workers` workers and `sailors` sailors run at once (-1 = no cap). A launch of
/// one (a spawn, a heal, a sailor's sweep) past its cap waits for a seat, by rank: first the tender's
/// tickets, which also have `TENDER_SEATS` seats past the cap (a fleet-wide fix runs through); then
/// the `priority` convoys, in order — each its goal's path (in any convoy), then its other tickets —
/// then the rest, critical paths first, by convoy number. A seat is a live session whose tmux is
/// up: a parked cog (its tmux gone) takes none, but one paused on a pipeline, a review or a blocker
/// keeps its seat against any lower-ranked launch, for its wake. A hand is the operator's own and
/// never waits.
/// The seats past the worker and sailor caps that only the tender's tickets may take.
const TENDER_SEATS: i64 = 2;

struct Ranker {
    board: Vec<domain::Ticket>,
    convoys: Vec<domain::Convoy>,
    critical: HashSet<TicketKey>,
    listed: Vec<(ConvoyKey, i64, HashSet<TicketKey>)>,
    tender: Option<ConvoyKey>,
}

impl Ranker {
    fn new(ledger: &impl Ledger, levers: &Levers) -> Result<Self> {
        let board = TicketRepo::board(ledger)?;
        let convoys = ConvoyRepo::active(ledger)?;
        let critical = domain::critical_paths(&convoys, &board);
        let listed = levers
            .policy
            .priority
            .iter()
            .filter_map(|no| convoys.iter().find(|c| c.no == *no))
            .map(|c| (c.key.clone(), c.no, c.goal.as_ref().map(|g| domain::upstream(g, &board)).unwrap_or_default()))
            .collect();
        Ok(Self { board, convoys, critical, listed, tender: levers.tender.clone() })
    }

    fn of(&self, ticket: &TicketKey) -> (usize, bool, i64) {
        let t = self.board.iter().find(|t| &t.key == ticket);
        let own = t.and_then(|t| self.convoys.iter().find(|c| t.convoy.as_ref() == Some(&c.key)));
        if own.is_some_and(|o| Some(&o.key) == self.tender.as_ref()) {
            return (0, false, 0);
        }
        for (i, (key, no, path)) in self.listed.iter().enumerate() {
            let on_path = path.contains(ticket);
            if on_path || own.is_some_and(|o| &o.key == key) {
                return (i + 1, !on_path, *no);
            }
        }
        (self.listed.len() + 1, !self.critical.contains(ticket), own.map_or(i64::MAX, |c| c.no))
    }
}

fn meter(ledger: &impl Ledger, cogs: &[Cog], levers: &Levers, actions: Vec<Action>) -> Result<Vec<Action>> {
    let ranker = Ranker::new(ledger, levers)?;
    let rank = |ticket: &TicketKey| ranker.of(ticket);
    let launches = |a: &Action, kind: CrewKind| match a {
        Action::Spawn { ticket, kind: k } | Action::Heal { ticket, kind: k } if k == kind.as_str() => Some(ticket.clone()),
        Action::LaunchSailor { ticket } if kind == CrewKind::Sailor => Some(ticket.clone()),
        _ => None,
    };
    let mut waiting = HashSet::new();
    for (kind, cap) in [(CrewKind::Worker, levers.policy.workers), (CrewKind::Sailor, levers.policy.sailors)] {
        let mine = cogs.iter().filter(|c| c.session.kind == kind && c.session.ended_at.is_none());
        let mut seated = mine.clone().filter(|c| c.liveness != Liveness::Dead).count();
        let mut paused = Vec::new();
        for c in mine.filter(|c| c.liveness == Liveness::Dead && c.session.anchored_at.is_none()) {
            if let (Some(t), true) = (&c.session.ticket, ReportRepo::latest(ledger, &c.session.id)?.is_some_and(|r| r.state.is_paused())) {
                paused.push(rank(t));
            }
        }
        let mut due: Vec<_> = actions
            .iter()
            .enumerate()
            .filter_map(|(i, a)| launches(a, kind).map(|t| (rank(&TicketKey(t)), i)))
            .collect();
        due.sort();
        for (r, i) in due {
            let held = paused.iter().filter(|p| **p < r).count();
            let cap = if r.0 == 0 && cap >= 0 { cap + TENDER_SEATS } else { cap };
            if room(cap, seated + held) > 0 {
                seated += 1;
            } else {
                waiting.insert(i);
            }
        }
    }
    Ok(actions.into_iter().enumerate().filter(|(i, _)| !waiting.contains(i)).map(|(_, a)| a).collect())
}

/// The MR dependencies to keep in step, per child MR: each of OUR open ships (we dispatched its
/// ticket) whose ticket has blockers, or whose MR the forge reports blocked, with the open ships of
/// its blockers. The blocker may be anyone's — our MR can wait on an ally's — but the fleet never
/// rewrites an ally's merge gate off its reading of the shared ticket graph. A cycle-closing edge
/// (the parent is blocked by the child) is skipped: GitLab accepts a cycle, then deadlocks. A child
/// left with no parent is still listed, so a blocker that closed unmerged is dropped. Pure.
pub(crate) fn wanted_blocks(ledger: &impl Ledger) -> Result<Vec<(i64, Vec<i64>)>> {
    let armada = ledger.armada()?;
    let open_ship = |ticket: &TicketKey| armada.iter().find(|s| s.ticket.as_ref() == Some(ticket));
    let mut wanted = Vec::new();
    for ticket in TicketRepo::board(ledger)? {
        let Some(child) = open_ship(&ticket.key) else { continue };
        if OrderRepo::get(ledger, &ticket.key)?.is_none() {
            continue; // not ours
        }
        let gated = ShipRepo::snapshot(ledger, &child.id)?.and_then(|s| s.merge_status).as_deref()
            == Some("merge_request_blocked");
        if ticket.blocked_by.is_empty() && !gated {
            continue;
        }
        let mut parents = Vec::new();
        for blocker in &ticket.blocked_by {
            let Some(parent) = open_ship(blocker) else { continue };
            if TicketRepo::get(ledger, blocker)?.is_some_and(|p| p.blocked_by.contains(&ticket.key)) {
                tracing::warn!("block !{}←!{}: skipped — {} and {} block each other", child.iid, parent.iid, ticket.key.0, blocker.0);
                continue;
            }
            parents.push(parent.iid);
        }
        wanted.push((child.iid, parents));
    }
    Ok(wanted)
}

/// Keep our MRs' dependencies in step with the ticket graph (`wanted_blocks`) through the forge.
/// Not a planned action. The last sync's snapshot says what's declared, so the forge is asked only
/// for an MR whose declared blocks drifted from the wanted ones (a missing parent, or a dropped
/// edge or closed blocker to remove). Best-effort per MR — a failure retries next tick.
fn tend_blocks<F: Forge + ?Sized>(ledger: &impl Ledger, forge: &F) -> Result<()> {
    let armada = ledger.armada()?;
    for (child, parents) in wanted_blocks(ledger)? {
        let declared = match armada.iter().find(|s| s.iid == child) {
            Some(ship) => ShipRepo::snapshot(ledger, &ship.id)?.map(|s| s.blocked_by),
            None => None,
        };
        if declared.is_some_and(|mut d| {
            let mut p = parents.clone();
            d.sort_unstable();
            p.sort_unstable();
            d == p
        }) {
            continue;
        }
        match forge.sync_blocks(child, &parents) {
            Ok(0) => {}
            Ok(n) => tracing::info!("blocks of !{child}: {n} changed — now blocked by {parents:?}"),
            Err(e) => tracing::warn!("blocks of !{child} not tended: {e:#}"),
        }
    }
    Ok(())
}

fn tend_targets<F: Forge + ?Sized>(ledger: &impl Ledger, forge: &F) -> Result<()> {
    let armada = ledger.armada()?;
    for ship in &armada {
        let Some(ticket) = &ship.ticket else { continue };
        if OrderRepo::get(ledger, ticket)?.is_none() || armada.iter().any(|s| s.source == ship.target) {
            continue;
        }
        let Some(parent) = ledger.merged_from(&ship.target)? else { continue };
        let blockers = TicketRepo::get(ledger, ticket)?.map(|t| t.blocked_by).unwrap_or_default();
        if !parent.ticket.as_ref().is_some_and(|p| blockers.contains(p)) {
            continue;
        }
        let retargeted = forge.snapshot(ship.iid).and_then(|mut live| {
            let stale = live.target == ship.target;
            if stale {
                forge.retarget(ship.iid, &parent.target)?;
                live.target = parent.target.clone();
            }
            crate::sync::record_ship(ledger, live, &now_rfc3339())?;
            Ok(stale)
        });
        match retargeted {
            Ok(true) => tracing::info!("!{}: {} merged in !{}, retargeted to {}", ship.iid, ship.target, parent.iid, parent.target),
            Ok(false) => {}
            Err(e) => tracing::warn!("!{} not retargeted to {}: {e:#}", ship.iid, parent.target),
        }
    }
    Ok(())
}

pub(crate) fn path_held(ledger: &impl Ledger) -> Result<Vec<(ConvoyKey, std::collections::HashSet<TicketKey>)>> {
    let path_only = crate::settings::path_only(ledger);
    if path_only.is_empty() {
        return Ok(vec![]);
    }
    let board = TicketRepo::board(ledger)?;
    Ok(ConvoyRepo::active(ledger)?
        .into_iter()
        .filter(|c| path_only.contains(&c.no))
        .map(|c| {
            let path = c.goal.as_ref().map(|g| domain::upstream(g, &board)).unwrap_or_default();
            (c.key, path)
        })
        .collect())
}

pub(crate) fn off_path(held: &[(ConvoyKey, std::collections::HashSet<TicketKey>)], ticket: &Ticket) -> bool {
    held.iter().any(|(convoy, path)| ticket.convoy.as_ref() == Some(convoy) && !path.contains(&ticket.key))
}

/// Ready = To Do, not held, and every blocker is terminal (Done/Cancelled). The absorbed
/// `candidate` frontier — `pub(crate)` so the convoy view reuses the one definition. Kept
/// lightweight (no armada) for the hot spawn-gate path; the richer `classify` builds on it.
pub(crate) fn is_ready(ledger: &impl Ledger, ticket: &Ticket) -> Result<bool> {
    if ticket.held || !matches!(ticket.status, Some(TicketStatus::Todo)) {
        return Ok(false);
    }
    blockers_terminal(ledger, &ticket.blocked_by)
}

/// Every blocker in `blockers` is terminal (Done/Cancelled) — the DAG-ready predicate shared by
/// `is_ready` (the ticket itself) and `classify` (a candidate's single parent, one level deep).
pub(crate) fn blockers_terminal(ledger: &impl Ledger, blockers: &[TicketKey]) -> Result<bool> {
    Ok(open_blockers(ledger, blockers)?.is_empty())
}

/// The blockers in `blockers` not yet Done/Cancelled (one the ledger doesn't know counts as open):
/// what still gates the merge, as `fleetc arm` and the packet report it.
pub(crate) fn open_blockers(ledger: &impl Ledger, blockers: &[TicketKey]) -> Result<Vec<TicketKey>> {
    let mut open = Vec::new();
    for b in blockers {
        let s = TicketRepo::get(ledger, b)?.and_then(|t| t.status);
        if !matches!(s, Some(TicketStatus::Done) | Some(TicketStatus::Cancelled)) {
            open.push(b.clone());
        }
    }
    Ok(open)
}

/// The ticket waits on a blocker that isn't Done/Cancelled yet (an unknown ticket has none).
fn has_open_blocker(ledger: &impl Ledger, key: &TicketKey) -> Result<bool> {
    match TicketRepo::get(ledger, key)? {
        Some(t) => Ok(!blockers_terminal(ledger, &t.blocked_by)?),
        None => Ok(false),
    }
}

/// fleetd's dispatch verdict for a convoy ticket — the absorbed `classify.py`. `None` for a ticket
/// past the frontier (not To Do). CLEAN reuses `is_ready`; STACKED is a single non-terminal blocker
/// that is in-flight (an open ship to fork from) and itself one level deep; anything else
/// non-dispatchable is BLOCKED; a held ticket is HOLD; `stacks` = the forge can stack (else no
/// STACKED verdict). `pub(crate)` for the convoy view.
pub(crate) fn classify(ledger: &impl Ledger, ticket: &Ticket, armada: &[Ship], stacks: bool) -> Result<Option<Classification>> {
    if !matches!(ticket.status, Some(TicketStatus::Todo)) {
        return Ok(None); // past the dispatch frontier
    }
    if ally(ledger, ticket, armada)?.is_some() {
        return Ok(Some(Classification::Ally));
    }
    if ticket.held {
        return Ok(Some(Classification::Hold));
    }
    // Which blockers aren't terminal yet?
    let mut pending = Vec::new();
    for b in &ticket.blocked_by {
        let s = TicketRepo::get(ledger, b)?.and_then(|t| t.status);
        if !matches!(s, Some(TicketStatus::Done) | Some(TicketStatus::Cancelled)) {
            pending.push(b);
        }
    }
    if pending.is_empty() {
        return Ok(Some(Classification::Clean));
    }
    if stack_base(ledger, ticket, armada, stacks)?.is_some() {
        return Ok(Some(Classification::Stacked));
    }
    Ok(Some(Classification::Blocked))
}

pub(crate) fn ally(ledger: &impl Ledger, ticket: &Ticket, armada: &[Ship]) -> Result<Option<String>> {
    if let Some(peer) = TicketRepo::peer(ledger, &ticket.key)? {
        return Ok(Some(format!("assigned to {peer}")));
    }
    if ticket.assignee.is_some() || OrderRepo::get(ledger, &ticket.key)?.is_some() {
        return Ok(None);
    }
    Ok(armada
        .iter()
        .find(|s| s.ticket.as_ref() == Some(&ticket.key) && s.ended_at.is_none())
        .map(|mr| format!("unassigned, but !{} by {} is open on it", mr.iid, mr.pilot)))
}

/// The branch a STACKED ticket forks off (`origin/<parent's source>`), or `None` when it can't
/// stack: it needs exactly one open blocker, already with its sailor (In QA: built, reviewed,
/// handed off) on an open MR, and itself one level deep (its own blockers all terminal — not a
/// deeper stack). A forge that can't stack (no MR dependencies) never stacks: the child waits.
pub(crate) fn stack_base(ledger: &impl Ledger, ticket: &Ticket, armada: &[Ship], stacks: bool) -> Result<Option<String>> {
    if !stacks || ticket.held || ticket.status != Some(TicketStatus::Todo) {
        return Ok(None);
    }
    let [parent] = &open_blockers(ledger, &ticket.blocked_by)?[..] else { return Ok(None) };
    let Some(p) = TicketRepo::get(ledger, parent)? else { return Ok(None) };
    if p.status != Some(TicketStatus::InQa) || !blockers_terminal(ledger, &p.blocked_by)? {
        return Ok(None);
    }
    Ok(armada
        .iter()
        .find(|s| s.ticket.as_ref() == Some(parent) && s.ended_at.is_none() && !s.source.is_empty())
        .map(|s| format!("origin/{}", s.source)))
}

/// The ticket's live worker or sailor whose latest report is an escalation, with that report.
pub(crate) fn escalation(ledger: &impl Ledger, ticket: &TicketKey) -> Result<Option<(Session, Report)>> {
    for s in SessionRepo::for_ticket(ledger, ticket)? {
        if s.ended_at.is_some() || !matches!(s.kind, CrewKind::Worker | CrewKind::Sailor) {
            continue;
        }
        if let Some(r) = ReportRepo::latest(ledger, &s.id)?.filter(|r| r.state.is_escalated()) {
            return Ok(Some((s, r)));
        }
    }
    Ok(None)
}


/// The ship is still open: not merged or closed.
fn afloat(ledger: &impl Ledger, armada: &[Ship], id: &ShipId) -> Result<bool> {
    let open = armada.iter().any(|s| &s.id == id && s.ended_at.is_none());
    Ok(open && ShipRepo::snapshot(ledger, id)?.is_none_or(|snap| matches!(snap.state, ShipState::Open | ShipState::Draft)))
}

/// The free seats under a cap lever, `seated` taken: -1 = no cap, 0 = none.
fn room(cap: i64, seated: usize) -> usize {
    usize::try_from(cap).map_or(usize::MAX, |cap| cap.saturating_sub(seated))
}

/// One of our ships: the fleet dispatched its ticket (an order). A peer's MR carries a ticket key
/// too, so the key alone says nothing about who owns it.
pub(crate) fn is_ours(ledger: &impl Ledger, ship: &Ship) -> Result<bool> {
    Ok(match &ship.ticket {
        Some(t) => OrderRepo::get(ledger, t)?.is_some(),
        None => false,
    })
}

/// A lookout is live on the ship: its review is under way (or held for the operator).
pub(crate) fn lookout_on(ledger: &impl Ledger, ship: &ShipId) -> Result<bool> {
    Ok(SessionRepo::live(ledger)?.iter().any(|s| s.kind == CrewKind::Lookout && s.ship.as_ref() == Some(ship)))
}

/// The ticket's live, un-anchored worker last reported `review`: its MR is up for a lookout.
fn in_review(ledger: &impl Ledger, ticket: &TicketKey) -> Result<bool> {
    for s in SessionRepo::for_ticket(ledger, ticket)? {
        if s.kind == CrewKind::Worker && s.ended_at.is_none() && s.anchored_at.is_none() {
            let state = ReportRepo::latest(ledger, &s.id)?.map(|r| r.state);
            return Ok(state == Some(CogState::Worker(WorkerState::Review)));
        }
    }
    Ok(false)
}

/// `sleep_secs` have passed since `finished`: a convoy has rested since its last captain finished,
/// an MR's review threads have held still. Never → rested. An unparseable time counts as rested: a
/// needless pass is harmless.
fn rested(finished: Option<&str>, sleep_secs: u64) -> bool {
    let Some(at) = finished.and_then(instant) else { return true };
    time::OffsetDateTime::now_utc() - at >= time::Duration::seconds(sleep_secs as i64)
}

fn settled_amendments(ledger: &impl Ledger, ticket: &TicketKey) -> Result<usize> {
    Ok(ledger.amendments_from(ticket)?.iter().filter(|a| matches!(a.outcome, Some(AmendmentOutcome::Applied | AmendmentOutcome::Refused))).count())
}

/// Some ticket of the convoy is still open: not Done or Cancelled.
fn holds_open_ticket(ledger: &impl Ledger, convoy: &ConvoyKey) -> Result<bool> {
    Ok(ConvoyRepo::tickets(ledger, convoy)?.iter().any(|t| !terminal(t)))
}

fn terminal(t: &Ticket) -> bool {
    matches!(t.status, Some(TicketStatus::Done | TicketStatus::Cancelled))
}

/// A member of `convoy` — the ticket's convoy (added membership, else its epic) is this one.
fn in_convoy_of(ledger: &impl Ledger, ticket: &TicketKey, convoy: &ConvoyKey) -> Result<bool> {
    Ok(TicketRepo::get(ledger, ticket)?.and_then(|t| t.convoy).as_ref() == Some(convoy))
}

/// A captain's URGENT work — an escalation to inspect, a confirmed case to settle in a delegated
/// convoy, or an open amendment to answer, each RAISED since the captain's last LAUNCH (`launched`):
/// a case raised mid-pass came after that pass read the convoy, so it is still new. It never waits on
/// the convoy's rest — a blocked cog can't — but the newness guard keeps it from relaunching on a case
/// a past captain already had its pass at. Keyed on the case, not the report, so a re-report of the
/// same question (a heal's) wakes no one. Iterates the fleet's few live cogs + open amendments, not
/// the convoy's tickets.
fn has_urgent_work(ledger: &impl Ledger, convoy: &domain::Convoy, launched: Option<&str>) -> Result<bool> {
    let since = launched.and_then(instant);
    let fresh = |at: &str| since.is_none_or(|s| instant(at).is_none_or(|t| t > s));
    for s in SessionRepo::live(ledger)? {
        if !matches!(s.kind, CrewKind::Worker | CrewKind::Sailor) {
            continue;
        }
        let Some(ticket) = &s.ticket else { continue };
        if !in_convoy_of(ledger, ticket, &convoy.key)? {
            continue;
        }
        if !ReportRepo::latest(ledger, &s.id)?.is_some_and(|r| r.state.is_escalated()) {
            continue;
        }
        let Some(case) = ledger.open_case(&s.id)?.filter(|c| fresh(&c.raised_at)) else { continue };
        match ledger.verdict(&case.id)? {
            None => return Ok(true),
            Some(v) if v.verdict == Verdict::Confirm && convoy.delegation && case.ruling.is_none() && case.recommendation.is_none() => {
                return Ok(true)
            }
            _ => {}
        }
    }
    for a in ledger.open_amendments()? {
        if a.referred.is_none() && fresh(&a.created_at) && in_convoy_of(ledger, &a.from_ticket, &convoy.key)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A captain's PACED work — a convoy to close or a ticket to dispatch. Gated on the convoy's rest
/// (the caller ANDs it with `rested`), so an idle timer pass never spawns a captain. Scoped to the
/// convoy's tickets, never the board; reuses `classify` so the dispatch rule lives once.
fn has_paced_work(
    ledger: &impl Ledger,
    convoy: &domain::Convoy,
    armada: &[Ship],
    stacks: bool,
    held_paths: &[(ConvoyKey, HashSet<TicketKey>)],
) -> Result<bool> {
    let tickets = ConvoyRepo::tickets(ledger, &convoy.key)?;
    if !convoy.standing && !tickets.is_empty() && tickets.iter().all(terminal) {
        return Ok(true);
    }
    for t in tickets.iter().filter(|t| !off_path(held_paths, t)) {
        if OrderRepo::get(ledger, &t.key)?.is_some() {
            continue; // already dispatched — a worker's, not the captain's
        }
        if matches!(classify(ledger, t, armada, stacks)?, Some(Classification::Clean | Classification::Stacked)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// An RFC 3339 time, parsed: the ledger's text times vary in their fraction, so never compare them as text.
pub(crate) fn instant(t: &str) -> Option<time::OffsetDateTime> {
    time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok()
}

/// The live levers one reconcile pass reads (`settings`, re-read every tick), plus the project's
/// review skill (fleet.toml).
pub struct Levers {
    pub dry_run: bool,
    /// The last health check passed. A miss holds the lookouts: none launches until it passes again.
    pub healthy: bool,
    pub policy: LinePolicy,
    /// The tender (fleet.toml), whose tickets `meter` seats ahead of everything.
    pub tender: Option<ConvoyKey>,
    pub review_skill: Option<String>,
    /// The project's grooming skill, handed to each boatswain in `FLEET_GROOM_SKILL`.
    pub groom_skill: Option<String>,
    /// The project's readiness check, handed to each captain and boatswain in `FLEET_ASSESS_SKILL`.
    pub assess_skill: Option<String>,
    /// The project's ticket-filing skill, handed to each captain and boatswain in `FLEET_CREATE_SKILL`.
    pub create_skill: Option<String>,
    /// The project's critical-path analysis, handed to each navigator in `FLEET_PATH_SKILL`.
    pub path_skill: Option<String>,
    /// `cfg.provider` — the fleet-wide default provider name.
    pub provider: String,
    /// `cfg.cogs` — a cog kind's provider override.
    pub cogs: std::collections::BTreeMap<String, String>,
    /// `cfg.providers` — each provider's env vars.
    pub providers: std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    pub effort: Option<Effort>,
    pub efforts: std::collections::BTreeMap<String, Effort>,
    pub substrate_skill: Option<String>,
}

impl Levers {
    fn rig(&self, kind: &str) -> Rig {
        crate::config::rig(&self.provider, &self.cogs, &self.providers, self.effort, &self.efforts, self.substrate_skill.as_deref(), kind)
    }
}

/// Apply the reconcile plan through the ports. `dry_run=true` logs the plan and executes
/// nothing (identical to `tick_dry_run`); `dry_run=false` applies each action, recording
/// what ran and what failed — a single action failing is never fatal, the next tick
/// retries (converge's posture). Returns the count applied (dry-run: the count planned).
pub fn tick<T: Tracker + ?Sized, H: SessionHost, F: Forge + ?Sized>(
    ledger: &impl Ledger,
    tracker: &T,
    host: &H,
    forge: &F,
    cogs: &[Cog],
    project: &str,
    levers: &Levers,
) -> Result<usize> {
    let actions = plan(ledger, cogs, forge.stacks(), levers)?;
    if levers.dry_run {
        ledger.append(
            &now_rfc3339(),
            EventKind::TickRan,
            EntityKind::Ticker,
            "reconcile",
            &serde_json::json!({ "dry_run": true, "planned": actions }),
        )?;
        return Ok(actions.len());
    }

    let mut applied: Vec<Action> = Vec::new();
    let mut failed: Vec<serde_json::Value> = Vec::new();
    for action in &actions {
        match execute(action, ledger, tracker, host, forge, project, levers) {
            Ok(()) => applied.push(action.clone()),
            Err(e) => failed.push(serde_json::json!({ "action": action, "error": format!("{e:#}") })),
        }
    }
    if forge.stacks() {
        tend_blocks(ledger, forge)?;
    }
    tend_targets(ledger, forge)?;
    ledger.append(
        &now_rfc3339(),
        EventKind::TickRan,
        EntityKind::Ticker,
        "reconcile",
        &serde_json::json!({ "dry_run": false, "applied": applied, "failed": failed }),
    )?;
    Ok(applied.len())
}

/// Dispatch one planned action to its port-driven effect. Spawn is live; handoff/reap/heal
/// land in their own increments.
fn execute<T: Tracker + ?Sized, H: SessionHost, F: Forge + ?Sized>(
    action: &Action,
    ledger: &impl Ledger,
    tracker: &T,
    host: &H,
    forge: &F,
    project: &str,
    levers: &Levers,
) -> Result<()> {
    match action {
        Action::Spawn { ticket, kind } => spawn(ledger, tracker, host, ticket, kind, &levers.rig(kind)),
        Action::Handoff { ticket } => handoff(ledger, tracker, host, forge, ticket),
        Action::Reap { ticket } => reap(ledger, tracker, host, project, ticket),
        Action::Heal { ticket, kind } => heal(ledger, host, ticket, kind, &levers.rig(kind)),
        Action::Wake { ticket } => wake(ledger, host, ticket),
        Action::TrialsWake { ticket } => trials_wake(ledger, forge, host, ticket, levers.policy.trial_rounds),
        Action::ReviewWake { ticket } => review_wake(ledger, forge, host, ticket, levers.policy.review_rounds),
        Action::StandDown { ticket, kind } => stand_down(ledger, host, ticket, kind),
        Action::LaunchCaptain { convoy } => launch_captain(
            ledger,
            host,
            project,
            convoy,
            &[("FLEET_ASSESS_SKILL", levers.assess_skill.as_deref()), ("FLEET_CREATE_SKILL", levers.create_skill.as_deref())],
            &levers.rig("captain"),
        ),
        Action::StandDownCaptain { convoy } => stand_down_captain(ledger, host, convoy),
        Action::LaunchNavigator { convoy } => launch_convoy_cog(
            ledger,
            host,
            project,
            CrewKind::Navigator,
            convoy,
            &[
                ("FLEET_PATH_SKILL", levers.path_skill.as_deref()),
                ("FLEET_ASSESS_SKILL", levers.assess_skill.as_deref()),
                ("FLEET_GROOM_SKILL", levers.groom_skill.as_deref()),
                ("FLEET_CREATE_SKILL", levers.create_skill.as_deref()),
            ],
            &levers.rig("navigator"),
        ),
        Action::StandDownNavigator { convoy } => stand_down_convoy_cog(ledger, host, CrewKind::Navigator, convoy),
        Action::LaunchSailor { ticket } => launch_sailor(ledger, forge, host, ticket, None, &levers.rig("sailor")).map(drop),
        Action::Cede { ticket } => clear(ledger, host, project, ticket, false),
        Action::Capped { ticket, rulings } => capped(ledger, forge, host, ticket, *rulings, &levers.rig("sailor")),
        Action::LaunchLookout { iid } => launch_lookout(ledger, forge, host, project, *iid, levers.review_skill.as_deref(), &levers.rig("lookout")),
        Action::StandDownLookout { session } => stand_down_lookout(ledger, host, project, &SessionId(*session)),
        Action::LaunchBoatswain { ticket } => launch_boatswain(
            ledger,
            host,
            project,
            ticket,
            &[
                ("FLEET_GROOM_SKILL", levers.groom_skill.as_deref()),
                ("FLEET_ASSESS_SKILL", levers.assess_skill.as_deref()),
                ("FLEET_CREATE_SKILL", levers.create_skill.as_deref()),
            ],
            &levers.rig("boatswain"),
        ),
    }
}

/// Spawn — the live counterpart to converge's `spawn_workers`: read the producer's worktree
/// off the order, claim Jira (To Do → In Progress), record the session, launch the cog, and
/// emit `SessionStarted`. A missing worktree aborts the launch (recorded as a failure — the
/// producer must materialise it), mirroring converge's `dispatch_missing_worktree`. Jira is
/// claimed AFTER the worktree check, so a missing worktree never moves the ticket.
fn spawn<T: Tracker + ?Sized, H: SessionHost>(
    ledger: &impl Ledger,
    tracker: &T,
    host: &H,
    ticket: &str,
    kind: &str,
    rig: &Rig,
) -> Result<()> {
    let tkey = TicketKey(ticket.to_string());
    let order = OrderRepo::get(ledger, &tkey)?
        .ok_or_else(|| anyhow!("spawn {ticket}: no order on the queue"))?;
    let worktree = order.worktree_path.ok_or_else(|| {
        anyhow!("spawn {ticket}: order has no worktree_path (the producer must materialise it)")
    })?;
    let crew = CrewKind::parse(kind).ok_or_else(|| anyhow!("spawn {ticket}: unknown crew kind {kind:?}"))?;

    // Claim gate (claim.sh step 0): never stomp a peer. If a teammate owns it, skip the spawn —
    // benign (the order stays queued; a later tick re-checks). A gate *error* is fatal (fail
    // closed: don't claim if we can't verify ownership).
    if let Some((_, peer)) = tracker.assigned_peers(std::slice::from_ref(&tkey))?.pop() {
        tracing::info!("spawn {ticket}: assigned to {peer} — skipping the claim (respecting it)");
        return Ok(());
    }

    // The claim ceremony is WORKER-only — frontier bookkeeping that marks a To-Do ticket as
    // active fleet work. A HAND is operator intent on a (usually in-flight) ticket the operator
    // owns: it must not move the ticket's lane, re-label, or re-sprint. A hand just launches.
    if crew == CrewKind::Worker {
        // Claim Jira only after the worktree check — a missing worktree never moves the ticket.
        // The transition is the lock (claim.sh step 1): a peer who moved it past To Do fails here.
        move_ticket(ledger, tracker, &tkey, TicketStatus::InProgress)?;

        // Claim follow-ons, best-effort: a failure is a partial claim — logged, not fatal (the
        // transition already locked the ticket and the cog must launch).
        if let Err(e) = tracker.claim(&tkey) {
            tracing::warn!("spawn {ticket}: claim follow-ons failed: {e:#}");
        }
    }

    let tmux_session = format!("{kind}-{ticket}");
    let hid = new_session_id();
    let session_id = match SessionRepo::start(
        ledger,
        &Session {
            id: SessionId(0),
            kind: crew,
            ticket: Some(tkey),
            convoy: None,
            worktree_path: worktree.clone(),
            tmux_session: tmux_session.clone(),
            harness_session_id: Some(hid.clone()),
            created_at: now_rfc3339(),
            ended_at: None,
            anchored_at: None,
            ship: None,
        },
    )? {
        Some(id) => id,
        // The lock already holds the slot — a live cog of this kind exists. Benign skip.
        None => return Ok(()),
    };

    let cmd = format!("{}{}", rig.env, ticket_launch_cmd(kind, ticket, Launch::Fresh(&hid), rig.effort));
    host.spawn(&tmux_session, Path::new(&worktree), &cmd)?;

    ledger.append(
        &now_rfc3339(),
        EventKind::SessionStarted,
        EntityKind::Session,
        &session_id.0.to_string(),
        &serde_json::json!({ "ticket": ticket, "kind": kind }),
    )?;
    Ok(())
}

/// Launch a TICKETLESS hand in `worktree` — an operator-driven scratch cog with no ticket and no
/// order (the `fleetc hand` path). It records a tracked session (dashboard-visible, liveness-probed)
/// and launches `claude --agent hand`. reconcile leaves ticketless cogs alone, so the operator owns
/// its lifecycle. The tmux name is the worktree's basename (`hand-<dir>`) — one hand per worktree;
/// a dup is refused up front so we never leave an orphan session row behind a failed tmux spawn.
pub(crate) fn spawn_ticketless_hand<H: SessionHost>(ledger: &impl Ledger, host: &H, worktree: &str, rig: &Rig) -> Result<()> {
    let base = Path::new(worktree).file_name().and_then(|s| s.to_str()).unwrap_or("hand");
    let tmux_session = format!("hand-{base}");
    if host.alive(&tmux_session)? {
        return Err(anyhow!("a hand is already running in {worktree} (tmux {tmux_session})"));
    }
    let hid = new_session_id();
    let session_id = SessionRepo::start(
        ledger,
        &Session {
            id: SessionId(0),
            kind: CrewKind::Hand,
            ticket: None,
            convoy: None,
            worktree_path: worktree.to_string(),
            tmux_session: tmux_session.clone(),
            harness_session_id: Some(hid.clone()),
            created_at: now_rfc3339(),
            ended_at: None,
            anchored_at: None,
            ship: None,
        },
    )?
    .ok_or_else(|| anyhow!("spawn_ticketless_hand: session not recorded"))?;

    let cmd = format!("{}{}", rig.env, launch_cmd("hand", Launch::Fresh(&hid), rig.effort));
    host.spawn(&tmux_session, Path::new(worktree), &cmd)?;

    ledger.append(
        &now_rfc3339(),
        EventKind::SessionStarted,
        EntityKind::Session,
        &session_id.0.to_string(),
        &serde_json::json!({ "ticket": serde_json::Value::Null, "kind": "hand" }),
    )?;
    Ok(())
}

/// Handoff — the live counterpart to converge's `spawn_finishers`: the builder reported
/// `concluded`, so move Jira In Progress → In QA, hand the ready MR to the team's review, then reap
/// the builder (end its session + kill its tmux, best-effort — the builder may already be dead,
/// which is a finish, not an error). The sailor is NOT launched here — `LaunchSailor` owns that,
/// firing once the ship appears in the armada sync.
fn handoff<T: Tracker + ?Sized, H: SessionHost, F: Forge + ?Sized>(
    ledger: &impl Ledger,
    tracker: &T,
    host: &H,
    forge: &F,
    ticket: &str,
) -> Result<()> {
    let tkey = TicketKey(ticket.to_string());
    let sessions = SessionRepo::for_ticket(ledger, &tkey)?;
    let builder = sessions
        .iter()
        .find(|s| matches!(s.kind, CrewKind::Worker | CrewKind::Hand) && s.ended_at.is_none())
        .ok_or_else(|| anyhow!("handoff {ticket}: no live builder session"))?;

    // 0. If the operator drove this by HAND, promote its manual order to AUTO so LaunchSailor
    //    engages a sailor to sail the now-ready MR to merge — the "pawn it off" handoff. (A worker's
    //    order is already auto, so this is a no-op there.)
    if builder.kind == CrewKind::Hand {
        if let Some(order) = OrderRepo::get(ledger, &tkey)?.filter(|o| !o.auto_impl) {
            OrderRepo::dispatch(ledger, &Order { auto_impl: true, ..order })?;
        }
    }

    // 1. Move Jira In Progress → In QA.
    move_ticket(ledger, tracker, &tkey, TicketStatus::InQa)?;

    // 2. Mark the MR ready (a draft is the pre-review state) + request the team's review — once,
    //    here. Best-effort: a forge hiccup
    //    (or an MR not yet queryable) must not lose the In-QA transition + reap. The forge resolves
    //    the iid from the ticket's branch, so the ship needn't be in our ledger yet.
    match forge.request_review(&tkey) {
        Ok(reviewers) if reviewers.is_empty() => {
            tracing::info!("handoff {ticket}: marked ready; review request skipped (the forge requests reviewers itself)")
        }
        Ok(reviewers) => tracing::info!("handoff {ticket}: review requested from {reviewers:?}"),
        Err(e) => tracing::warn!("handoff {ticket}: review request failed (non-fatal): {e:#}"),
    }

    // 3. Reap the builder: end its session + kill its tmux (best-effort).
    SessionRepo::end(ledger, &builder.id, &now_rfc3339())?;
    let _ = host.kill(&builder.tmux_session);
    ledger.append(
        &now_rfc3339(),
        EventKind::SessionEnded,
        EntityKind::Session,
        &builder.id.0.to_string(),
        &serde_json::json!({ "ticket": ticket, "kind": builder.kind.as_str(), "reason": "handoff" }),
    )?;

    Ok(())
}

/// Reap — the live counterpart to converge's `conclude_dispatches`: the work is terminal
/// (a merged ship, or a Done/Cancelled ticket), so drive Jira to Done unless it's already
/// terminal (the merged-ship case moves In QA → Done; a terminal ticket is idempotently
/// skipped), end every live session + kill its tmux, reclaim the now-dead worktree, and retire the
/// order (the fulfilled dispatch intent — converge's "reap packet").
pub(crate) fn reap<T: Tracker + ?Sized, H: SessionHost>(
    ledger: &impl Ledger,
    tracker: &T,
    host: &H,
    project: &str,
    ticket: &str,
) -> Result<()> {
    let tkey = TicketKey(ticket.to_string());

    let status = TicketRepo::get(ledger, &tkey)?.and_then(|t| t.status);
    if !matches!(status, Some(TicketStatus::Done) | Some(TicketStatus::Cancelled)) {
        move_ticket(ledger, tracker, &tkey, TicketStatus::Done)?;
    }

    // rollup_parent: the ticket is now Done; if ALL its siblings are terminal, close the parent.
    // Best-effort — a tracker hiccup or a redundant close (two last siblings reaping together)
    // never fails the reap.
    if let Err(e) = roll_up_parent(ledger, tracker, &tkey) {
        tracing::warn!("reap {ticket}: parent rollup failed: {e:#}");
    }
    clear(ledger, host, project, ticket, false)
}

/// Take a ticket off the line, whatever becomes of it in the tracker: end its cogs, reclaim its
/// worktree and branch (`discard`: unsaved work and all, a recall; else a dirty tree is kept and
/// logged), retire its order and its finished ships.
pub(crate) fn clear<H: SessionHost>(ledger: &impl Ledger, host: &H, project: &str, ticket: &str, discard: bool) -> Result<()> {
    let tkey = TicketKey(ticket.to_string());
    let worktree = OrderRepo::get(ledger, &tkey)?.and_then(|o| o.worktree_path);
    for session in SessionRepo::for_ticket(ledger, &tkey)? {
        if session.ended_at.is_some() {
            continue;
        }
        SessionRepo::end(ledger, &session.id, &now_rfc3339())?;
        let _ = host.kill(&session.tmux_session);
        ledger.append(
            &now_rfc3339(),
            EventKind::SessionEnded,
            EntityKind::Session,
            &session.id.0.to_string(),
            &serde_json::json!({ "ticket": ticket, "kind": session.kind.as_str(), "reason": "reap" }),
        )?;
    }

    // Worktree hygiene: the ticket is done, so its checkout is a corpse — reclaim it (+ its branch)
    // now that no cog is using it. Best-effort: a removal failure (e.g. a dirty tree) must not fail
    // the reap. Guarded on existence — idempotent, and a no-op in tests (fake paths don't exist).
    if let Some(wt) = worktree {
        if std::path::Path::new(&wt).exists() {
            let git = crate::git::GitWorktrees::new(project);
            if let Err(e) = if discard { git.discard(&wt) } else { git.remove(&wt) } {
                tracing::warn!("reap {ticket}: worktree cleanup failed (non-fatal): {e:#}");
            }
        }
    }

    // Retire the order: the dispatch intent is fulfilled (a no-op if there's none).
    OrderRepo::cancel(ledger, &tkey)?;

    // End the ticket's ships that left the open list (merged, or closed): nothing waits on them now.
    for ship in ledger.armada()?.into_iter().filter(|s| s.ticket.as_ref() == Some(&tkey)) {
        let done = ShipRepo::snapshot(ledger, &ship.id)?.is_some_and(|s| matches!(s.state, ShipState::Merged | ShipState::Closed));
        if done {
            ShipRepo::retire(ledger, &ship.id, &now_rfc3339())?;
        }
    }
    Ok(())
}

/// converge's `rollup_parent`: a ticket just reaped (Done); if ALL of its parent's children are
/// terminal, close the parent — a sub-task's container, or an epic (Jira's parent of its tickets).
/// Never a standing convoy's epic: it's never delivered. A no-op for a ticket with no parent. Fully
/// live: the completeness check must be authoritative, so it can't be cached off the sprint-scoped
/// ledger.
fn roll_up_parent<T: Tracker + ?Sized>(ledger: &impl Ledger, tracker: &T, child: &TicketKey) -> Result<()> {
    let Some(parent) = tracker.parent_of(child)? else { return Ok(()) };
    if ConvoyRepo::active(ledger)?.iter().any(|c| c.key.0 == parent.0 && c.standing) {
        return Ok(());
    }
    let subs = tracker.children(&parent)?;
    let all_done =
        !subs.is_empty() && subs.iter().all(|s| matches!(s.status, TicketStatus::Done | TicketStatus::Cancelled));
    if all_done {
        move_ticket(ledger, tracker, &parent, TicketStatus::Done)?;
    }
    Ok(())
}

/// Move a ticket in the tracker, then in the ledger once the tracker took it: what reads the
/// ledger (a dependent's blocker gate, the frontier, the dashboard) sees the move now instead of at
/// the next sync, up to `sync_secs` later.
fn move_ticket<T: Tracker + ?Sized>(ledger: &impl Ledger, tracker: &T, key: &TicketKey, to: TicketStatus) -> Result<()> {
    tracker.transition(key, to)?;
    TicketRepo::set_status(ledger, key, to)
}

/// Heal — the live counterpart to converge's `reconcile_cogs` respawn: a live session whose
/// host process is gone (`Liveness::Dead`) with no deliberate-stop report is a crash. Relaunch
/// its tmux in place; the session row stays, so the cog resumes from its status drop (Restart
/// Awareness). No new session row, so no `SessionStarted` — the `TickRan` applied[] records it.
/// Safe because Dead means the tmux is gone (a stale-but-alive session classifies as Parked,
/// never Dead), so the respawn can't collide with a live session.
fn heal<H: SessionHost>(ledger: &impl Ledger, host: &H, ticket: &str, kind: &str, rig: &Rig) -> Result<()> {
    let tkey = TicketKey(ticket.to_string());
    let crew = CrewKind::parse(kind).ok_or_else(|| anyhow!("heal {ticket}: unknown crew kind {kind:?}"))?;
    let sessions = SessionRepo::for_ticket(ledger, &tkey)?;
    let session = sessions
        .iter()
        .find(|s| s.kind == crew && s.ended_at.is_none())
        .ok_or_else(|| anyhow!("heal {ticket}: no live {kind} session to respawn"))?;
    // Relaunch on the session's OWN id so the transcript stays one continuous file across the crash.
    let cmd = format!("{}{}", rig.env, ticket_launch_cmd(kind, ticket, Launch::relaunch(session), rig.effort));
    host.spawn(&session.tmux_session, Path::new(&session.worktree_path), &cmd)?;
    Ok(())
}

/// Wake — a waiting worker's blockers have all merged: tell it to rebase, re-check and conclude,
/// and record it as implementing again, so the next tick doesn't wake it twice.
fn wake<H: SessionHost>(ledger: &impl Ledger, host: &H, ticket: &str) -> Result<()> {
    let tkey = TicketKey(ticket.to_string());
    let session = SessionRepo::for_ticket(ledger, &tkey)?
        .into_iter()
        .find(|s| s.kind == CrewKind::Worker && s.ended_at.is_none())
        .ok_or_else(|| anyhow!("wake {ticket}: no live worker"))?;
    host.send(&session.tmux_session, WAKE_MSG)?;
    ledger.record(&Report {
        session: session.id,
        state: CogState::Worker(WorkerState::Implementing),
        last_action: Some("woken: its blockers merged".into()),
        reported_at: now_rfc3339(),
    })
}

const WAKE_MSG: &str = "⚓ your blockers merged — /fleet-rechart onto your target, push, then report trials.";

/// TrialsWake — the pipeline on a worker's MR head ended. Green: its MR goes up for review (the
/// worker sleeps on as `review`, and a lookout launches on the head). Red: the worker is woken to
/// repair it; at the `rounds`th red pipeline, to escalate instead. Fresh-polls the ship first: a
/// push since started a new pipeline, so no wake.
fn trials_wake<H: SessionHost, F: Forge + ?Sized>(
    ledger: &impl Ledger,
    forge: &F,
    host: &H,
    ticket: &str,
    rounds: u64,
) -> Result<()> {
    let tkey = TicketKey(ticket.to_string());
    let session = SessionRepo::for_ticket(ledger, &tkey)?
        .into_iter()
        .find(|s| s.kind == CrewKind::Worker && s.ended_at.is_none())
        .ok_or_else(|| anyhow!("trials wake {ticket}: no live worker"))?;
    let ship = ledger
        .armada()?
        .into_iter()
        .find(|s| s.ticket.as_ref() == Some(&tkey) && s.ended_at.is_none())
        .ok_or_else(|| anyhow!("trials wake {ticket}: no open ship"))?;
    let snap = fresh_snapshot(ledger, forge, &ship)?;
    let Some(pipeline) = snap.pipeline.filter(|p| p.finished()) else {
        return Ok(()); // a push since: its pipeline still runs
    };
    let (iid, head) = (ship.iid, &snap.head_sha[..snap.head_sha.len().min(8)]);
    let (state, last_action) = if pipeline.passed() {
        (WorkerState::Review, format!("pipeline passed at {head}: up for review"))
    } else {
        let round = ship.trials + 1;
        let verdict = pipeline.as_str();
        let msg = if round >= rounds {
            format!("⚓ the pipeline on !{iid} {verdict} at {head}, red round {round}, the last of {rounds} — escalate with it.")
        } else {
            format!("⚓ the pipeline on !{iid} {verdict} at {head} (red round {round} of {rounds}) — /fleet-repair it, push, then report trials.")
        };
        host.send(&session.tmux_session, &msg)?;
        ShipRepo::count_trial(ledger, &ship.id)?;
        (WorkerState::Implementing, format!("woken: pipeline {verdict} at {head} (red round {round})"))
    };
    ledger.record(&Report {
        session: session.id,
        state: CogState::Worker(state),
        last_action: Some(last_action),
        reported_at: now_rfc3339(),
    })
}

/// ReviewWake — a lookout reviewed a worker's MR at its head and stood down: resume the worker with
/// the review. Fresh-polls the ship first: a head that moved since (a push after `review`) isn't the
/// one reviewed, so no wake — the next pass launches a lookout on it. The round is the count of
/// lookouts launched on the ship; past `rounds` with threads still open, the worker escalates.
fn review_wake<H: SessionHost, F: Forge + ?Sized>(
    ledger: &impl Ledger,
    forge: &F,
    host: &H,
    ticket: &str,
    rounds: u64,
) -> Result<()> {
    let tkey = TicketKey(ticket.to_string());
    let session = SessionRepo::for_ticket(ledger, &tkey)?
        .into_iter()
        .find(|s| s.kind == CrewKind::Worker && s.ended_at.is_none())
        .ok_or_else(|| anyhow!("review wake {ticket}: no live worker"))?;
    let ship = ledger
        .armada()?
        .into_iter()
        .find(|s| s.ticket.as_ref() == Some(&tkey) && s.ended_at.is_none())
        .ok_or_else(|| anyhow!("review wake {ticket}: no open ship"))?;
    let snap = fresh_snapshot(ledger, forge, &ship)?;
    if ship.reviewed.as_deref() != Some(snap.head_sha.as_str()) {
        return Ok(()); // the head moved: not the one reviewed
    }
    let round = ledger.lookouts_launched(&ship.id)?;
    let (iid, open) = (ship.iid, snap.open_threads);
    let msg = if open == 0 {
        format!("⚓ review round {round} on !{iid} is clean — conclude.")
    } else if round >= rounds {
        format!("⚓ review round {round} on !{iid} still has {open} open threads, the last of {rounds} rounds — escalate with them.")
    } else {
        format!("⚓ review round {round} posted on !{iid}: {open} open threads — answer them with /fleet-parley, push, then report trials.")
    };
    host.send(&session.tmux_session, &msg)?;
    ledger.record(&Report {
        session: session.id,
        state: CogState::Worker(WorkerState::Implementing),
        last_action: Some(format!("woken: review round {round} ({open} open threads)")),
        reported_at: now_rfc3339(),
    })
}

/// The verdict fleetd records on a capped ticket's escalation itself: the cap is a count, with no
/// cog's reasoning for a captain to inspect. The operator's ruling on it weighs the ticket.
pub(crate) const CAP_VERDICT: &str =
    "CONFIRM, by fleetd: the ruling cap is a count, with no reasoning to inspect. Rule how the ticket goes on.";

/// Capped — a sailor came due on a ticket that needed `rulings` of the operator's rulings since it
/// was last weighed. It's anchored (⚓) and escalated instead of swept: a sailor launches standing by,
/// fleetd records its escalation (opening the case) and CONFIRMs it, so it reaches its captain at
/// once, to rule (delegated) or recommend. The ruling weighs the ticket and goes to that sailor. Its MR is
/// left as it stands, never disarmed or drafted (unlike `fleetc anchor`): the operator looks into
/// the churn, then weighs it or rethinks its design.
fn capped<H: SessionHost, F: Forge + ?Sized>(ledger: &impl Ledger, forge: &F, host: &H, ticket: &str, rulings: u64, rig: &Rig) -> Result<()> {
    let tkey = TicketKey(ticket.to_string());
    let reason = format!("needed {rulings} rulings since it was last weighed: escalated for your ruling");
    tracing::warn!("anchor {ticket}: {reason}");
    TicketRepo::set_held(ledger, &tkey, true, Some(&reason), &now_rfc3339())?;
    let brief = format!(
        "fleetd escalated {ticket} for you: it needed {rulings} of the operator's rulings since it was last weighed. Don't sweep and don't report: wait for the operator's ruling, then carry it out."
    );
    let Some(session) = launch_sailor(ledger, forge, host, ticket, Some(&brief), rig)? else { return Ok(()) };
    let question = format!(
        "{ticket} needed {rulings} of your rulings since it was last weighed (max_rulings): rule how it goes on, and its sailor carries it out; or recall or decommission it."
    );
    let at = now_rfc3339();
    let escalated = CogState::Sailor(domain::SailorState::Escalated);
    ReportRepo::record(ledger, &Report { session: session.clone(), state: escalated, last_action: Some(question), reported_at: at.clone() })?;
    let case = ledger.open_case(&session)?.map(|c| c.id);
    let verdict = Inspection { session, case, reported_at: at.clone(), verdict: Verdict::Confirm, body: CAP_VERDICT.into(), inspected_at: at };
    domain::ports::InspectionRepo::inspect(ledger, &verdict)
}

/// StandDown — the cold-loop counterpart to heal: a cold cog (sailor) whose host process is gone
/// has finished its one-shot watch (a clean exit and a crash look identical — both Dead), so end
/// its session + kill its tmux (best-effort; already dead). No respawn — the sweep trigger re-
/// launches on the next change. No Jira, no order: a stood-down sailor's work lives on in its MR,
/// reaped only when the ship merges.
fn stand_down<H: SessionHost>(ledger: &impl Ledger, host: &H, ticket: &str, kind: &str) -> Result<()> {
    let tkey = TicketKey(ticket.to_string());
    let crew = CrewKind::parse(kind).ok_or_else(|| anyhow!("stand_down {ticket}: unknown crew kind {kind:?}"))?;
    let sessions = SessionRepo::for_ticket(ledger, &tkey)?;
    let session = sessions
        .iter()
        .find(|s| s.kind == crew && s.ended_at.is_none())
        .ok_or_else(|| anyhow!("stand_down {ticket}: no live {kind} session"))?;
    SessionRepo::end(ledger, &session.id, &now_rfc3339())?;
    let _ = host.kill(&session.tmux_session);
    ledger.append(
        &now_rfc3339(),
        EventKind::SessionEnded,
        EntityKind::Session,
        &session.id.0.to_string(),
        &serde_json::json!({ "ticket": ticket, "kind": kind, "reason": "stand_down" }),
    )?;
    Ok(())
}

/// LaunchCaptain — the live counterpart to converge's `reconcile_foremen` spawn: launch a captain
/// in the project checkout (no ticket, no worktree, no Jira), record the ticketless session, and emit
/// `SessionStarted`. The captain self-identifies its convoy from the `FLEET_CONVOY` env var — an
/// adapter-agnostic contract (no tmux/vendor leak into the agent), injected as a cmd-prefix so
/// `TmuxHost` stays generic. `Ok(None)` from the `one_live_captain_per_convoy` lock means the slot
/// is already held → a benign skip.
fn launch_captain<H: SessionHost>(ledger: &impl Ledger, host: &H, project: &str, convoy: &str, skills: &[(&str, Option<&str>)], rig: &Rig) -> Result<()> {
    launch_convoy_cog(ledger, host, project, CrewKind::Captain, convoy, skills, rig)
}

fn launch_convoy_cog<H: SessionHost>(
    ledger: &impl Ledger,
    host: &H,
    project: &str,
    kind: CrewKind,
    convoy: &str,
    skills: &[(&str, Option<&str>)],
    rig: &Rig,
) -> Result<()> {
    let tmux_session = format!("{}-{convoy}", kind.as_str());
    let hid = new_session_id();
    let session_id = match SessionRepo::start(
        ledger,
        &Session {
            id: SessionId(0),
            kind,
            ticket: None,
            convoy: Some(ConvoyKey(convoy.to_string())),
            worktree_path: project.to_string(),
            tmux_session: tmux_session.clone(),
            harness_session_id: Some(hid.clone()),
            created_at: now_rfc3339(),
            ended_at: None,
            anchored_at: None,
            ship: None,
        },
    )? {
        Some(id) => id,
        None => return Ok(()),
    };

    let cog = if kind == CrewKind::Captain { String::new() } else { format!("FLEET_COG={} ", kind.as_str()) };
    let cmd = format!("{}{}{cog}FLEET_CONVOY={convoy} {}", rig.env, skill_env(skills), launch_cmd(kind.as_str(), Launch::Fresh(&hid), rig.effort));
    host.spawn(&tmux_session, Path::new(project), &cmd)?;

    ledger.append(
        &now_rfc3339(),
        EventKind::SessionStarted,
        EntityKind::Session,
        &session_id.0.to_string(),
        &serde_json::json!({ "convoy": convoy, "kind": kind.as_str() }),
    )?;
    Ok(())
}

/// StandDownCaptain — the cold-loop counterpart for captains (cf. `stand_down` for sailors): the
/// captain finished its pass (reported `done`, or Dead) or its convoy is gone, so end its session + kill its tmux
/// (best-effort — it may already be dead, a finish not an error). No Jira, no order: a captain owns
/// neither. The trigger re-launches on the convoy's next pass worth of work.
fn stand_down_captain<H: SessionHost>(ledger: &impl Ledger, host: &H, convoy: &str) -> Result<()> {
    stand_down_convoy_cog(ledger, host, CrewKind::Captain, convoy)
}

fn stand_down_convoy_cog<H: SessionHost>(ledger: &impl Ledger, host: &H, kind: CrewKind, convoy: &str) -> Result<()> {
    let ckey = ConvoyKey(convoy.to_string());
    for session in SessionRepo::live(ledger)? {
        if session.kind != kind || session.convoy.as_ref() != Some(&ckey) {
            continue;
        }
        SessionRepo::end(ledger, &session.id, &now_rfc3339())?;
        let _ = host.kill(&session.tmux_session);
        ledger.append(
            &now_rfc3339(),
            EventKind::SessionEnded,
            EntityKind::Session,
            &session.id.0.to_string(),
            &serde_json::json!({ "convoy": convoy, "kind": kind.as_str(), "reason": "stand_down" }),
        )?;
    }
    Ok(())
}

/// Does this ship have open work a sailor must act on THIS sweep? The "needs attention" half of
/// the LaunchSailor trigger (beside fingerprint-change), so a broken-but-unchanged ship with no
/// attendant still gets one. The signals are the ones `sailor.md` acts on: a conflict (rechart),
/// open review threads (parley), or a failed pipeline (repair). A ship gated on an upstream MR
/// (`merge_request_blocked`) is waiting, not working — it re-engages via a fingerprint change when
/// the block clears, so exclude it to avoid churning sailors on an unfixable-until-upstream failure.
/// So is a red pipeline while its ticket has an open blocker (`blocked`): the blocker may be the fix
/// (a repo-wide red), and its landing re-fires the sweep. Conflicts and threads stay its work.
/// A clean ship is resting: its first arming sweep is driven by fingerprint-change on handoff, not
/// here, so `needs_work` stays silent on it (no churn on an armed-and-waiting ship).
fn needs_work(s: &ShipSnapshot, blocked: bool) -> bool {
    if s.merge_status.as_deref() == Some("merge_request_blocked") {
        return false;
    }
    conflicted(s) || s.open_threads > 0 || (s.pipeline == Some(PipelineStatus::Failed) && !blocked)
}

/// The MR conflicts with its target: on a merge, or on a rebase the forge tried and couldn't finish
/// (`merge_status` `conflict`). Either way only a local rebase resolves it (`/fleet-rechart`).
fn conflicted(s: &ShipSnapshot) -> bool {
    s.has_conflicts || s.merge_status.as_deref() == Some("conflict")
}

/// What a sweep was launched against: the fields a sailor would act on (state, head, conflicts,
/// threads, approvals, pipeline, merge-readiness), never `synced_at` (always moves), so it changes
/// only when something sweep-worthy changed — a readiness change (ci_must_pass → mergeable) re-fires
/// the sailor. `blocked` (an open ticket blocker) appends a marker only when set, so an unblocked
/// ship's fingerprint is unchanged by it and the blocker landing reads as a change. `amended` (the
/// ticket's amendments applied or refused) appends only when there are some, so settling one wakes
/// the sailor to answer its threads.
fn ship_fingerprint(s: &ShipSnapshot, blocked: bool, amended: usize) -> String {
    format!(
        "{:?}|{}|{}|{}|{}|{}/{}|{:?}|{:?}{}{}",
        s.state,
        s.head_sha,
        s.has_conflicts,
        s.open_threads,
        s.notes,
        s.approvals.current,
        s.approvals.required,
        s.pipeline,
        s.merge_status,
        if blocked { "|blocked" } else { "" },
        if amended > 0 { format!("|amended:{amended}") } else { String::new() },
    )
}

/// One ship as the forge has it now (a read: nothing is recorded).
pub(crate) fn poll<F: Forge + ?Sized>(forge: &F, ship: &Ship) -> Result<ShipSnapshot> {
    let fs = forge.snapshot(ship.iid)?;
    Ok(ShipSnapshot {
        ship: ship.id.clone(),
        title: fs.title,
        state: fs.state,
        head_sha: fs.head_sha,
        has_conflicts: fs.has_conflicts,
        open_threads: fs.open_threads,
        total_threads: fs.total_threads,
        notes: fs.notes,
        approvals: fs.approvals,
        armed: fs.armed,
        on_merge_train: fs.on_merge_train,
        blocked_by: fs.blocked_by,
        pipeline: fs.pipeline,
        merge_status: fs.merge_status,
        synced_at: now_rfc3339(),
    })
}

/// Fresh-poll one ship (by iid) so a cog's packet carries current state; fall back to the last sync
/// on a poll failure. Shared by the sailor + lookout launches.
pub(crate) fn fresh_snapshot<F: Forge + ?Sized>(ledger: &impl Ledger, forge: &F, ship: &Ship) -> Result<ShipSnapshot> {
    match poll(forge, ship) {
        Ok(snap) => {
            ShipRepo::sync_snapshot(ledger, &snap)?;
            Ok(snap)
        }
        Err(e) => {
            tracing::warn!("fresh poll of !{} failed, using last sync: {e:#}", ship.iid);
            ShipRepo::snapshot(ledger, &ship.id)?
                .ok_or_else(|| anyhow!("ship {}: no snapshot", ship.iid))
        }
    }
}

/// LaunchSailor — the cold-loop sweep: fresh-poll this one ship so the sailor's packet carries
/// current state, record the fingerprint we dispatched against (`swept`), then launch a one-shot
/// sailor in the ship's worktree (off the order, which outlives the reaped worker), `brief` its
/// first prompt if given. The `one_live_crew_per_ticket` lock makes a duplicate a benign skip
/// (`None`); a launch returns its session.
fn launch_sailor<H: SessionHost, F: Forge + ?Sized>(
    ledger: &impl Ledger,
    forge: &F,
    host: &H,
    ticket: &str,
    brief: Option<&str>,
    rig: &Rig,
) -> Result<Option<SessionId>> {
    let tkey = TicketKey(ticket.to_string());
    let ship = ledger
        .armada()?
        .into_iter()
        .find(|s| s.ticket.as_ref() == Some(&tkey) && s.ended_at.is_none())
        .ok_or_else(|| anyhow!("launch_sailor {ticket}: no open ship"))?;

    // A sailor's MR is ready: its handoff made it so, and a draft since is no hold (only an anchor
    // drafts, and an anchored ticket's sailor stands by). The sweep starts from ready.
    let held = TicketRepo::get(ledger, &tkey)?.is_some_and(|t| t.held);
    if !held && ShipRepo::snapshot(ledger, &ship.id)?.is_some_and(|s| s.state == ShipState::Draft) {
        forge.set_draft(ship.iid, false).with_context(|| format!("launch_sailor {ticket}: marking !{} ready", ship.iid))?;
        tracing::info!("launch_sailor {ticket}: !{} was a draft, marked ready", ship.iid);
    }

    let ruling = ledger.unheard_ruling(&tkey)?.map(|c| {
        format!("⚖ A ruling on your ticket (case #{}) was recorded while no cog was on it: read it first (fleetc escalations --case {}) and carry it out in this sweep.", c.0, c.0)
    });
    let brief = match (brief, ruling.as_deref()) {
        (Some(b), Some(r)) => Some(format!("{b} {r}")),
        (b, r) => b.map(str::to_string).or(r.map(str::to_string)),
    };
    let brief = brief.as_deref();

    let snap = fresh_snapshot(ledger, forge, &ship)?;
    let fingerprint = ship_fingerprint(&snap, has_open_blocker(ledger, &tkey)?, settled_amendments(ledger, &tkey)?);
    let changed = ship.swept.as_deref() != Some(fingerprint.as_str());
    ShipRepo::set_swept(ledger, &ship.id, Some(&fingerprint))?;
    ShipRepo::count_round(ledger, &ship.id)?;

    let worktree = OrderRepo::get(ledger, &tkey)?
        .and_then(|o| o.worktree_path)
        .ok_or_else(|| anyhow!("launch_sailor {ticket}: order has no worktree_path"))?;

    let sailor_tmux = format!("sailor-{ticket}");
    let hid = new_session_id();
    let session_id = match SessionRepo::start(
        ledger,
        &Session {
            id: SessionId(0),
            kind: CrewKind::Sailor,
            ticket: Some(tkey),
            convoy: None,
            worktree_path: worktree.clone(),
            tmux_session: sailor_tmux.clone(),
            harness_session_id: Some(hid.clone()),
            created_at: now_rfc3339(),
            ended_at: None,
            anchored_at: None,
            ship: None,
        },
    )? {
        Some(id) => id,
        None => return Ok(None), // a live sailor already holds the lock — benign skip
    };

    // A brief rides in as the session's first prompt, after the agent's own (`initialPrompt`).
    let cmd = format!("{}{}", rig.env, ticket_launch_cmd("sailor", ticket, Launch::Fresh(&hid), rig.effort));
    let cmd = match brief {
        Some(b) => format!("{cmd} '{}'", b.replace('\'', r"'\''")),
        None => cmd,
    };
    host.spawn(&sailor_tmux, Path::new(&worktree), &cmd)?;
    ledger.append(
        &now_rfc3339(),
        EventKind::SessionStarted,
        EntityKind::Session,
        &session_id.0.to_string(),
        &serde_json::json!({ "ticket": ticket, "kind": "sailor", "changed": changed }),
    )?;
    Ok(Some(session_id))
}

/// LaunchLookout — review ONE ship, picked by reconcile. Fresh-poll it, berth a review clone at its
/// head (`review/<iid>`, detached, beside the checkout, its target fetched), mark it
/// `reviewed = head_sha` (the head this review covers), then launch a lookout there with the MR's iid
/// in `FLEET_SHIP`, the project's review skill, if it names one, in `FLEET_REVIEW_SKILL`, the head
/// the last finished review covered, on a re-review, in `FLEET_REVIEWED_HEAD`. Ours or an ally's alike: the lookout reads exactly the commit under
/// review, in a tree no cog owns, with the review skill and doctrine of that head. Named for the MR's
/// ticket when it carries one, else its iid. A tmux
/// session of that name already up (another MR on the same ticket) waits its turn; a lookout already
/// on the ship (the per-ship lock) is a benign skip, checked before the berth it would share.
fn launch_lookout<H: SessionHost, F: Forge + ?Sized>(
    ledger: &impl Ledger,
    forge: &F,
    host: &H,
    project: &str,
    iid: i64,
    review_skill: Option<&str>,
    rig: &Rig,
) -> Result<()> {
    let ship = ledger
        .armada()?
        .into_iter()
        .find(|s| s.iid == iid && s.ended_at.is_none())
        .ok_or_else(|| anyhow!("launch_lookout !{iid}: no such ship"))?;
    let tmux_session = match &ship.ticket {
        Some(key) => format!("lookout-{}", key.0),
        None => format!("lookout-{iid}"),
    };
    if host.alive(&tmux_session)? || lookout_on(ledger, &ship.id)? {
        return Ok(());
    }

    let snap = fresh_snapshot(ledger, forge, &ship)?;
    let since = ship.reviewed.filter(|h| *h != snap.head_sha && h.chars().all(|c| c.is_ascii_hexdigit()));
    if let Some(base) = &since {
        if let Ok(changed) = forge.compare(base, &snap.head_sha) {
            if domain::review_irrelevant(&changed) {
                ShipRepo::set_reviewed(ledger, &ship.id, Some(&snap.head_sha))?;
                tracing::info!("lookout !{iid}: re-review skipped, {changed:?} only since {base}; reviewed → {}", snap.head_sha);
                return Ok(());
            }
        }
    }
    let berths = crate::git::GitWorktrees::new(project);
    let berth = berths.cut_review(iid, &forge.fetch_ref(iid), &ship.target, &snap.head_sha)?;
    if let Err(e) = crate::claude::trust(&berths.reviews(), Path::new(&berth)) {
        tracing::warn!("lookout !{iid}: {berth} not trusted ({e:#}): it waits at the trust prompt");
    }
    ShipRepo::set_reviewed(ledger, &ship.id, Some(&snap.head_sha))?;
    let cwd = berth.as_str();

    let hid = new_session_id();
    let session_id = match SessionRepo::start(
        ledger,
        &Session {
            id: SessionId(0),
            kind: CrewKind::Lookout,
            ticket: None, // an ally's ticket may be off our board: the ship is the key
            convoy: None,
            worktree_path: cwd.to_string(),
            tmux_session: tmux_session.clone(),
            harness_session_id: Some(hid.clone()),
            created_at: now_rfc3339(),
            ended_at: None,
            anchored_at: None,
            ship: Some(ship.id.clone()),
        },
    )? {
        Some(id) => id,
        None => return Ok(()),
    };

    // fleet.toml's skill name is the operator's, but it rides a shell line: keep it to a plain name.
    let skill = review_skill.filter(|s| s.chars().all(|c| c.is_ascii_alphanumeric() || "-_:".contains(c)));
    let mut env = skill.map(|s| format!("FLEET_REVIEW_SKILL={s} ")).unwrap_or_default();
    if let Some(h) = &since {
        env.push_str(&format!("FLEET_REVIEWED_HEAD={h} "));
    }
    let cmd = format!("{}{env}FLEET_SHIP={iid} {}", rig.env, launch_cmd("lookout", Launch::Fresh(&hid), rig.effort));
    host.spawn(&tmux_session, Path::new(cwd), &cmd)?;
    ledger.append(
        &now_rfc3339(),
        EventKind::SessionStarted,
        EntityKind::Session,
        &session_id.0.to_string(),
        &serde_json::json!({ "iid": iid, "kind": "lookout" }),
    )?;
    Ok(())
}

/// StandDownLookout — a lookout finished its review (or crashed, or its ship sank): end its session,
/// kill its tmux (best-effort; already dead), and strike its review clone. Its ship is due again
/// on its next push.
fn stand_down_lookout<H: SessionHost>(ledger: &impl Ledger, host: &H, project: &str, id: &SessionId) -> Result<()> {
    let session = SessionRepo::get(ledger, id)?.ok_or_else(|| anyhow!("stand_down_lookout: no session {}", id.0))?;
    if session.ended_at.is_some() {
        return Ok(());
    }
    // Its ship was marked reviewed at launch: a lookout that never reported `reviewed` (it died
    // mid-review) leaves no review standing, so clear the mark and the next pass reviews it again.
    let reviewed = ReportRepo::latest(ledger, id)?.is_some_and(|r| r.state == CogState::Lookout(LookoutState::Reviewed));
    if let (false, Some(ship)) = (reviewed, &session.ship) {
        ShipRepo::set_reviewed(ledger, ship, None)?;
    }
    SessionRepo::end(ledger, id, &now_rfc3339())?;
    let _ = host.kill(&session.tmux_session);
    // Best-effort, as at reap: a berth left behind is struck by the next cut or fleetd's boot sweep.
    if let Err(e) = crate::git::GitWorktrees::new(project).strike_review(Path::new(&session.worktree_path)) {
        tracing::warn!("stand down lookout {}: review clone cleanup failed (non-fatal): {e:#}", id.0);
    }
    ledger.append(
        &now_rfc3339(),
        EventKind::SessionEnded,
        EntityKind::Session,
        &id.0.to_string(),
        &serde_json::json!({ "kind": "lookout", "reason": "stand_down", "reviewed": reviewed }),
    )?;
    Ok(())
}

fn launch_boatswain<H: SessionHost>(ledger: &impl Ledger, host: &H, project: &str, ticket: &str, skills: &[(&str, Option<&str>)], rig: &Rig) -> Result<()> {
    let tmux_session = format!("boatswain-{ticket}");
    if host.alive(&tmux_session)? {
        return Ok(());
    }
    let hid = new_session_id();
    let session_id = match SessionRepo::start(
        ledger,
        &Session {
            id: SessionId(0),
            kind: CrewKind::Boatswain,
            ticket: Some(TicketKey(ticket.to_string())),
            convoy: None,
            worktree_path: project.to_string(),
            tmux_session: tmux_session.clone(),
            harness_session_id: Some(hid.clone()),
            created_at: now_rfc3339(),
            ended_at: None,
            anchored_at: None,
            ship: None,
        },
    )? {
        Some(id) => id,
        None => return Ok(()),
    };
    let why = ledger.not_ready_reason(&TicketKey(ticket.to_string()))?.unwrap_or_default();
    let order = format!("Groom {ticket} to Ready, to its brief: {why}. Then weigh it back, or leave it held, and report done.");
    let order = order.replace('\'', r"'\''");
    let cmd = format!("{}{}{} -- '{order}'", rig.env, skill_env(skills), launch_cmd("boatswain", Launch::Fresh(&hid), rig.effort));
    host.spawn(&tmux_session, Path::new(project), &cmd)?;
    ledger.append(
        &now_rfc3339(),
        EventKind::SessionStarted,
        EntityKind::Session,
        &session_id.0.to_string(),
        &serde_json::json!({ "ticket": ticket, "kind": "boatswain" }),
    )?;
    Ok(())
}

/// The project's skills a cog is handed, as `NAME=skill ` env prefixes: each named one kept to the
/// characters a skill name has, so the launch line stays shell-safe; an unnamed one is left out.
fn skill_env(skills: &[(&str, Option<&str>)]) -> String {
    skills
        .iter()
        .filter_map(|(var, skill)| skill.filter(|s| s.chars().all(|c| c.is_ascii_alphanumeric() || "-_:".contains(c))).map(|s| format!("{var}={s} ")))
        .collect()
}

/// How a cog's claude starts. fleetd mints the session id, so the transcript lands at a known
/// path (`Session::transcript`) that `fleetc transcript` resolves directly — no guessing.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Launch<'a> {
    /// A new conversation under this id (`--session-id`; claude refuses it if the transcript exists).
    Fresh(&'a str),
    /// Continue this id's existing transcript (`--resume`; claude refuses it if there is none).
    Resume(&'a str),
    /// No stored id — a heal of a pre-capture session; its transcript resolves by convention.
    Plain,
}

impl<'a> Launch<'a> {
    /// A heal's relaunch: resume the cog's own transcript when it exists, else start that id fresh
    /// (the cog died before claude wrote anything).
    fn relaunch(session: &'a domain::Session) -> Self {
        match session.harness_session_id.as_deref() {
            Some(id) if session.transcript().is_some_and(|t| t.exists()) => Launch::Resume(id),
            Some(id) => Launch::Fresh(id),
            None => Launch::Plain,
        }
    }
}

/// The command a cog runs inside its session — `claude <launch> --agent <kind>`. `TmuxHost` runs
/// it in a detached tmux session + injects the per-cog OTEL attribution (see tmux.rs).
fn launch_cmd(kind: &str, launch: Launch, effort: Option<Effort>) -> String {
    let effort = effort.map(|e| format!("--effort {} ", e.as_str())).unwrap_or_default();
    match launch {
        Launch::Fresh(id) => format!("claude {effort}--session-id {id} --agent {kind}"),
        Launch::Resume(id) => format!("claude {effort}--resume {id} --agent {kind}"),
        Launch::Plain => format!("claude {effort}--agent {kind}"),
    }
}

/// `launch_cmd` for a ticketed cog (worker / sailor / hand): the ticket rides in as `FLEET_TICKET`
/// (as a captain's convoy rides in `FLEET_CONVOY`), so the cog never infers it from its branch.
/// The key is `<PREFIX>-<n>`-validated on the way in, so it is shell-safe here.
fn ticket_launch_cmd(kind: &str, ticket: &str, launch: Launch, effort: Option<Effort>) -> String {
    format!("FLEET_COG={kind} FLEET_TICKET={ticket} {}", launch_cmd(kind, launch, effort))
}

/// Mint a fresh harness session id — a v4 UUID fleetd hands to `claude --session-id` so the
/// cog's transcript is findable at a deterministic path. Stored on the `Session` row at spawn.
fn new_session_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ledger::SqliteLedger;
    use domain::ports::{AmendmentRepo, CaseRepo, ReportRepo};
    use domain::ports::InspectionRepo;

    const BARE: Rig = Rig { env: String::new(), effort: None };

    const POLICY: LinePolicy = LinePolicy {
        captain_sleep_secs: 0,
        navigator_sleep_secs: 0,
        review_settle_secs: 0,
        boatswains: 0,
        lookouts: 1,
        self_lookouts: -1,
        workers: -1,
        sailors: -1,
        priority: Vec::new(),
        review_rounds: 5,
        trial_rounds: 5,
        max_rulings: 6,
    };

    const LIVE: Levers = Levers {
        dry_run: false,
        healthy: true,
        policy: POLICY,
        tender: None,
        review_skill: None,
        groom_skill: None,
        assess_skill: None,
        create_skill: None,
        path_skill: None,
        provider: String::new(),
        cogs: std::collections::BTreeMap::new(),
        providers: std::collections::BTreeMap::new(),
        effort: None,
        efforts: std::collections::BTreeMap::new(),
        substrate_skill: None,
    };
    // Not `Levers { dry_run: true, ..LIVE }`: a `const` can't struct-update off another `const`
    // once a field's type (`BTreeMap`) has drop glue — E0493. A plain literal sidesteps it.
    const DRY: Levers = Levers {
        dry_run: true,
        healthy: true,
        policy: POLICY,
        tender: None,
        review_skill: None,
        groom_skill: None,
        assess_skill: None,
        create_skill: None,
        path_skill: None,
        provider: String::new(),
        cogs: std::collections::BTreeMap::new(),
        providers: std::collections::BTreeMap::new(),
        effort: None,
        efforts: std::collections::BTreeMap::new(),
        substrate_skill: None,
    };
    use domain::ports::EventLog;
    use domain::*;
    use std::cell::RefCell;

    fn db() -> SqliteLedger {
        SqliteLedger::in_memory().unwrap()
    }

    fn ticket(db: &impl Ledger, key: &str, status: TicketStatus, held: bool, blocked_by: Vec<&str>) {
        let edges: Vec<TicketKey> = blocked_by.iter().map(|b| TicketKey((*b).into())).collect();
        TicketRepo::upsert(
            db,
            &Ticket {
                key: TicketKey(key.into()),
                convoy: None,
                held,
                created_at: "t".into(),
                blocked_by: edges.clone(),
                title: None,
                assignee: None,
                status: Some(status),
                synced_at: None,
            },
        )
        .unwrap();
        if !edges.is_empty() {
            TicketRepo::set_blocked_by(db, &TicketKey(key.into()), &edges).unwrap();
        }
    }

    /// The ticket's status as the ledger has it.
    fn status_of(db: &impl Ledger, key: &str) -> Option<TicketStatus> {
        TicketRepo::get(db, &TicketKey(key.into())).unwrap().and_then(|t| t.status)
    }

    fn order(db: &impl Ledger, key: &str, auto_impl: bool) {
        order_wt(db, key, auto_impl, Some("/wt"));
    }

    /// A ticket tagged into a convoy (the per-convoy frontier the captain trigger reads).
    fn convoy_ticket(db: &impl Ledger, key: &str, convoy: &str, status: TicketStatus) {
        TicketRepo::upsert(
            db,
            &Ticket {
                key: TicketKey(key.into()),
                convoy: Some(ConvoyKey(convoy.into())),
                held: false,
                created_at: "t".into(),
                blocked_by: vec![],
                title: None,
                assignee: None,
                status: Some(status),
                synced_at: None,
            },
        )
        .unwrap();
    }

    fn order_wt(db: &impl Ledger, key: &str, auto_impl: bool, worktree: Option<&str>) {
        OrderRepo::dispatch(
            db,
            &Order {
                ticket: TicketKey(key.into()),
                auto_impl,
                fork_from: "origin/master".into(),
                ac_summary: "do it".into(),
                park_at: None,
                worktree_path: worktree.map(Into::into),
                created_at: "t".into(),
            },
        )
        .unwrap();
    }

    fn session(db: &impl Ledger, kind: CrewKind, key: &str, ended: bool) {
        let id = SessionRepo::start(
            db,
            &Session {
                id: SessionId(0),
                kind,
                ticket: Some(TicketKey(key.into())),
                convoy: None,
                worktree_path: "/wt".into(),
                tmux_session: format!("{}-{key}", kind.as_str()),
                harness_session_id: None,
                created_at: "t".into(),
                ended_at: None,
                anchored_at: None,
                ship: None,
            },
        )
        .unwrap()
        .expect("session start");
        if ended {
            SessionRepo::end(db, &id, "t2").unwrap();
        }
    }

    fn ship(db: &impl Ledger, iid: i64, key: &str, state: ShipState) {
        let id = ShipRepo::upsert(
            db,
            &Ship {
                id: ShipId(0),
                ticket: Some(TicketKey(key.into())),
                iid,
                url: "u".into(),
                target: "master".into(),
                source: format!("feature/{key}"),
                pilot: "p".into(),
                created_at: "t".into(),
                ended_at: None,
                swept: None,
                reviewed: None,
                rounds: 0, trials: 0,
            },
        )
        .unwrap();
        db.sync_snapshot(&ShipSnapshot {
            ship: id,
            title: "T".into(),
            state,
            head_sha: "s".into(),
            has_conflicts: false,
            open_threads: 0,
            total_threads: 0,
            notes: 0,
            approvals: Approvals { current: 0, required: 0 },
            armed: false,
            on_merge_train: false,
            blocked_by: vec![],
            pipeline: None,
            merge_status: None,
            synced_at: "t".into(),
        })
        .unwrap();
    }

    /// Mark a ship reviewed at its current head — the lookout's change-marker (an ally that's been
    /// reviewed at head isn't re-reviewed until its code moves).
    fn mark_reviewed(db: &impl Ledger, iid: i64) {
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == iid).unwrap();
        let head = ShipRepo::snapshot(db, &s.id).unwrap().unwrap().head_sha;
        db.set_reviewed(&s.id, Some(&head)).unwrap();
    }

    /// An ALLIED ship (an MR we don't own — no order; here no ticket either) + its snapshot, for the lookout tests.
    fn allied_ship(db: &impl Ledger, iid: i64, state: ShipState) -> ShipId {
        allied_ship_at(db, iid, state, "t")
    }

    /// An allied ship (no ticket, no order) opened at `at`.
    fn allied_ship_at(db: &impl Ledger, iid: i64, state: ShipState, at: &str) -> ShipId {
        let id = ShipRepo::upsert(
            db,
            &Ship {
                id: ShipId(0),
                ticket: None,
                iid,
                url: "u".into(),
                target: "master".into(),
                source: String::new(),
                pilot: "ally".into(),
                created_at: at.into(),
                ended_at: None,
                swept: None,
                reviewed: None,
                rounds: 0, trials: 0,
            },
        )
        .unwrap();
        db.sync_snapshot(&ShipSnapshot {
            ship: id.clone(),
            title: "T".into(),
            state,
            head_sha: "s".into(),
            has_conflicts: false,
            open_threads: 0,
            total_threads: 0,
            notes: 0,
            approvals: Approvals { current: 0, required: 0 },
            armed: false,
            on_merge_train: false,
            blocked_by: vec![],
            pipeline: None,
            merge_status: None,
            synced_at: "t".into(),
        })
        .unwrap();
        id
    }

    /// A live lookout cog on no ship (not started in the ledger — plan(, true) reads it from
    /// the `cogs` slice).
    fn lookout_cog() -> Cog {
        Cog {
            session: Session {
                id: SessionId(1),
                kind: CrewKind::Lookout,
                ticket: None,
                convoy: None,
                worktree_path: "/project".into(),
                tmux_session: "lookout".into(),
                harness_session_id: None,
                created_at: "t".into(),
                ended_at: None,
                anchored_at: None,
                ship: None,
            },
            liveness: Liveness::Active,
        }
    }

    fn dead_cog(key: &str, kind: CrewKind) -> Cog {
        Cog {
            session: Session {
                id: SessionId(1),
                kind,
                ticket: Some(TicketKey(key.into())),
                convoy: None,
                worktree_path: "/wt".into(),
                tmux_session: format!("{}-{key}", kind.as_str()),
                harness_session_id: None,
                created_at: "t".into(),
                ended_at: None,
                anchored_at: None,
                ship: None,
            },
            liveness: Liveness::Dead,
        }
    }

    /// A live, ticketless captain cog on `convoy` (not started in the ledger — plan(, true) reads
    /// captains from the `cogs` slice).
    fn captain_cog(convoy: &str) -> Cog {
        Cog {
            session: Session {
                id: SessionId(1),
                kind: CrewKind::Captain,
                ticket: None,
                convoy: Some(ConvoyKey(convoy.into())),
                worktree_path: "/project".into(),
                tmux_session: format!("captain-{convoy}"),
                harness_session_id: None,
                created_at: "t".into(),
                ended_at: None,
                anchored_at: None,
                ship: None,
            },
            liveness: Liveness::Active,
        }
    }

    /// Start a REAL ledger session (so `latest()` can join it) and return it as a Cog
    /// with the chosen liveness.
    fn live_cog(db: &impl Ledger, kind: CrewKind, key: &str, liveness: Liveness) -> Cog {
        let id = SessionRepo::start(
            db,
            &Session {
                id: SessionId(0),
                kind,
                ticket: Some(TicketKey(key.into())),
                convoy: None,
                worktree_path: "/wt".into(),
                tmux_session: format!("{}-{key}", kind.as_str()),
                harness_session_id: None,
                created_at: "t".into(),
                ended_at: None,
                anchored_at: None,
                ship: None,
            },
        )
        .unwrap()
        .expect("session start");
        Cog { session: SessionRepo::get(db, &id).unwrap().unwrap(), liveness }
    }

    fn report(db: &impl Ledger, cog: &Cog, state: CogState) {
        ReportRepo::record(
            db,
            &Report { session: cog.session.id.clone(), state, last_action: None, reported_at: "t".into() },
        )
        .unwrap();
    }

    // ── spawn ───────────────────────────────────────────────────────────────────────

    #[test]
    fn spawns_a_ready_dispatched_ticket() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        order(&db, "PROJ-1", true);
        assert_eq!(
            plan(&db, &[], true, &LIVE).unwrap(),
            vec![Action::Spawn { ticket: "PROJ-1".into(), kind: "worker".into() }]
        );
    }

    #[test]
    fn spawns_a_hand_when_auto_impl_false() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        order(&db, "PROJ-1", false);
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap()[0], Action::Spawn { ticket: "PROJ-1".into(), kind: "hand".into() });
    }

    #[test]
    fn a_path_only_convoy_spawns_no_worker_off_its_critical_path() {
        let db = db();
        let convoy = ConvoyKey("PROJ-100".into());
        db.open(&convoy, None, false, "t").unwrap();
        for key in ["PROJ-1", "PROJ-2", "PROJ-3"] {
            convoy_ticket(&db, key, "PROJ-100", TicketStatus::Todo);
        }
        TicketRepo::set_blocked_by(&db, &TicketKey("PROJ-2".into()), &[TicketKey("PROJ-1".into())]).unwrap();
        db.set_goal(&convoy, &TicketKey("PROJ-2".into()), "t").unwrap();
        order(&db, "PROJ-1", true);
        order(&db, "PROJ-3", true);
        let spawned = |db: &SqliteLedger| -> Vec<String> {
            plan(db, &[], true, &LIVE).unwrap().into_iter().filter_map(|a| match a {
                Action::Spawn { ticket, .. } => Some(ticket),
                _ => None,
            }).collect()
        };
        assert_eq!(spawned(&db), ["PROJ-1", "PROJ-3"]);
        db.setting_set("path_only", &ConvoyRepo::active(&db).unwrap()[0].no.to_string()).unwrap();
        assert_eq!(spawned(&db), ["PROJ-1"], "the off-path order waits");
        order(&db, "PROJ-3", false);
        assert_eq!(spawned(&db), ["PROJ-1", "PROJ-3"], "a hand is the operator's: it spawns");
    }

    #[test]
    fn the_worker_cap_seats_the_critical_paths_first_then_the_lower_convoy() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap(); // #1
        db.open(&ConvoyKey("PROJ-200".into()), None, false, "t1").unwrap(); // #2
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::Todo); // #1, off its path
        convoy_ticket(&db, "PROJ-2", "PROJ-200", TicketStatus::Todo); // #2's goal
        db.set_goal(&ConvoyKey("PROJ-200".into()), &TicketKey("PROJ-2".into()), "t2").unwrap();
        ticket(&db, "PROJ-3", TicketStatus::Todo, false, vec![]); // in no convoy
        ticket(&db, "PROJ-4", TicketStatus::Todo, false, vec![]);
        for (key, auto) in [("PROJ-1", true), ("PROJ-2", true), ("PROJ-3", true), ("PROJ-4", false)] {
            order(&db, key, auto);
        }
        let spawned = |cogs: &[Cog], workers| -> Vec<String> {
            let mut s: Vec<String> = plan(&db, cogs, true, &Levers { policy: LinePolicy { workers, ..LIVE.policy }, ..LIVE })
                .unwrap()
                .into_iter()
                .filter_map(|a| match a {
                    Action::Spawn { ticket, .. } => Some(ticket),
                    _ => None,
                })
                .collect();
            s.sort();
            s
        };
        assert_eq!(spawned(&[], -1), ["PROJ-1", "PROJ-2", "PROJ-3", "PROJ-4"], "-1: no cap");
        assert_eq!(spawned(&[], 1), ["PROJ-2", "PROJ-4"], "the critical path first; a hand never waits");
        assert_eq!(spawned(&[], 2), ["PROJ-1", "PROJ-2", "PROJ-4"], "then the lower convoy, before none");
        ticket(&db, "PROJ-9", TicketStatus::InProgress, false, vec![]);
        let up = live_cog(&db, CrewKind::Worker, "PROJ-9", Liveness::Active);
        assert_eq!(spawned(std::slice::from_ref(&up), 1), ["PROJ-4"], "a running worker takes a seat");
        SessionRepo::anchor(&db, &up.session.id, "t3").unwrap();
        let parked = Cog { session: SessionRepo::get(&db, &up.session.id).unwrap().unwrap(), liveness: Liveness::Dead };
        assert_eq!(spawned(&[parked], 1), ["PROJ-2", "PROJ-4"], "a parked one (anchored, tmux gone) takes none");
    }

    #[test]
    fn the_priority_convoys_path_goes_first_and_a_paused_worker_keeps_its_seat() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap(); // #1
        db.open(&ConvoyKey("PROJ-200".into()), None, false, "t1").unwrap(); // #2
        convoy_ticket(&db, "PROJ-10", "PROJ-100", TicketStatus::Todo);
        convoy_ticket(&db, "PROJ-11", "PROJ-100", TicketStatus::Todo); // #2's goal waits on it
        convoy_ticket(&db, "PROJ-21", "PROJ-200", TicketStatus::Todo); // #2, off its path
        convoy_ticket(&db, "PROJ-23", "PROJ-200", TicketStatus::InProgress); // #2's path, its worker paused
        convoy_ticket(&db, "PROJ-20", "PROJ-200", TicketStatus::Todo);
        TicketRepo::set_blocked_by(&db, &TicketKey("PROJ-20".into()), &[TicketKey("PROJ-11".into()), TicketKey("PROJ-23".into())]).unwrap();
        db.set_goal(&ConvoyKey("PROJ-200".into()), &TicketKey("PROJ-20".into()), "t2").unwrap();
        for key in ["PROJ-10", "PROJ-11", "PROJ-21"] {
            order(&db, key, true);
        }
        let spawned = |cogs: &[Cog], workers| -> Vec<String> {
            let mut s: Vec<String> = plan(&db, cogs, true, &Levers { policy: LinePolicy { workers, priority: vec![2], ..LIVE.policy }, ..LIVE })
                .unwrap()
                .into_iter()
                .filter_map(|a| match a {
                    Action::Spawn { ticket, .. } => Some(ticket),
                    _ => None,
                })
                .collect();
            s.sort();
            s
        };
        assert_eq!(spawned(&[], 1), ["PROJ-11"], "#2's path first, though the ticket is #1's");
        assert_eq!(spawned(&[], 2), ["PROJ-11", "PROJ-21"], "then #2's other tickets, before #1's");
        let paused = live_cog(&db, CrewKind::Worker, "PROJ-23", Liveness::Dead);
        report(&db, &paused, CogState::Worker(WorkerState::Trials));
        assert_eq!(spawned(&[paused], 2), ["PROJ-11"], "the paused path worker keeps a seat for its wake");
    }

    #[test]
    fn the_tenders_tickets_go_first_and_take_two_seats_past_the_cap() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, true, "t1").unwrap(); // the tender
        db.open(&ConvoyKey("PROJ-200".into()), None, false, "t1").unwrap();
        for key in ["PROJ-1", "PROJ-2", "PROJ-3"] {
            convoy_ticket(&db, key, "PROJ-100", TicketStatus::Todo);
            order(&db, key, true);
        }
        convoy_ticket(&db, "PROJ-4", "PROJ-200", TicketStatus::Todo);
        order(&db, "PROJ-4", true);
        ticket(&db, "PROJ-9", TicketStatus::InProgress, false, vec![]);
        let full = live_cog(&db, CrewKind::Worker, "PROJ-9", Liveness::Active);
        let tender = Some(ConvoyKey("PROJ-100".into()));
        let spawned = |workers, priority: Vec<i64>| -> Vec<String> {
            let levers = Levers { policy: LinePolicy { workers, priority, ..LIVE.policy }, tender: tender.clone(), ..LIVE };
            let mut s: Vec<String> = plan(&db, std::slice::from_ref(&full), true, &levers)
                .unwrap()
                .into_iter()
                .filter_map(|a| match a {
                    Action::Spawn { ticket, .. } => Some(ticket),
                    _ => None,
                })
                .collect();
            s.sort();
            s
        };
        assert_eq!(spawned(1, vec![2]).len(), 2, "the cap is full: two tender tickets run past it, the rest wait");
        assert!(!spawned(1, vec![2]).contains(&"PROJ-4".to_string()), "a priority convoy still waits for a seat");
        assert_eq!(spawned(3, vec![2]), ["PROJ-1", "PROJ-2", "PROJ-3"], "its seats past the cap are its own: the rest still wait");
        assert_eq!(spawned(5, vec![2]), ["PROJ-1", "PROJ-2", "PROJ-3", "PROJ-4"], "tender first, then the rest fill the cap");
    }

    #[test]
    fn the_sailor_cap_holds_a_sweep_for_a_seat() {
        let db = db();
        for (iid, key) in [(10, "PROJ-1"), (11, "PROJ-2")] {
            ticket(&db, key, TicketStatus::InQa, false, vec![]);
            order_wt(&db, key, true, Some("/wt"));
            ship(&db, iid, key, ShipState::Open);
        }
        let swept = |sailors| plan(&db, &[], true, &Levers { policy: LinePolicy { sailors, ..LIVE.policy }, ..LIVE }).unwrap().len();
        assert_eq!((swept(-1), swept(1), swept(0)), (2, 1, 0));
    }

    #[test]
    fn spawns_a_hand_on_a_non_todo_ticket() {
        // A hand is operator intent, not frontier work — it spawns wherever the operator
        // dispatched it, regardless of status (a worker here would gate on is_ready → no spawn).
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        order(&db, "PROJ-1", false); // hand order
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap()[0], Action::Spawn { ticket: "PROJ-1".into(), kind: "hand".into() });
    }

    #[test]
    fn no_spawn_without_an_order() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn no_spawn_when_a_session_already_exists() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        order(&db, "PROJ-1", true);
        session(&db, CrewKind::Worker, "PROJ-1", false);
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn no_spawn_when_held_or_not_todo() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, true, vec![]);
        order(&db, "PROJ-1", true);
        ticket(&db, "PROJ-2", TicketStatus::InProgress, false, vec![]);
        order(&db, "PROJ-2", true);
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn a_waiting_worker_is_woken_once_its_blockers_merge_and_healed_first_if_it_died() {
        let db = db();
        ticket(&db, "PROJ-2", TicketStatus::InQa, false, vec![]);
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec!["PROJ-2"]);
        order(&db, "PROJ-1", true);
        let mut cog = live_cog(&db, CrewKind::Worker, "PROJ-1", Liveness::Idle);
        report(&db, &cog, CogState::Worker(WorkerState::Waiting));
        assert!(plan(&db, std::slice::from_ref(&cog), true, &LIVE).unwrap().is_empty(), "its blocker is open: it waits");
        cog.liveness = Liveness::Dead;
        assert!(plan(&db, std::slice::from_ref(&cog), true, &LIVE).unwrap().is_empty(), "nor healed while it waits");

        ticket(&db, "PROJ-2", TicketStatus::Done, false, vec![]);
        let heal = Action::Heal { ticket: "PROJ-1".into(), kind: "worker".into() };
        assert_eq!(plan(&db, std::slice::from_ref(&cog), true, &LIVE).unwrap(), vec![heal], "dead: healed first");
        cog.liveness = Liveness::Idle;
        assert_eq!(plan(&db, std::slice::from_ref(&cog), true, &LIVE).unwrap(), vec![Action::Wake { ticket: "PROJ-1".into() }]);
        wake(&db, &FakeHost::new(), "PROJ-1").unwrap();
        assert_eq!(
            ReportRepo::latest(&db, &cog.session.id).unwrap().map(|r| r.state),
            Some(CogState::Worker(WorkerState::Implementing)),
            "woken once: back to implementing"
        );
        assert!(plan(&db, &[cog], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn blocked_until_the_blocker_is_terminal() {
        let db = db();
        ticket(&db, "PROJ-2", TicketStatus::InProgress, false, vec![]);
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec!["PROJ-2"]);
        order(&db, "PROJ-1", true);
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty(), "blocked while PROJ-2 is in progress");
        ticket(&db, "PROJ-2", TicketStatus::Done, false, vec![]);
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap().len(), 1);
    }

    #[test]
    fn spawns_a_stacked_ticket_only_off_its_parents_branch() {
        // Child blocked by a parent already with its sailor (In QA, an open ship), one level deep →
        // STACKED: it spawns early — but only when its order forks off the parent's branch.
        let db = db();
        let spawn = Action::Spawn { ticket: "PROJ-2".into(), kind: "worker".into() };
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]); // parent, with its sailor
        ship(&db, 101, "PROJ-1", ShipState::Open); // its open MR — the fork base
        ticket(&db, "PROJ-2", TicketStatus::Todo, false, vec!["PROJ-1"]); // child blocked_by parent
        order(&db, "PROJ-2", true); // forks off origin/master
        assert!(!plan(&db, &[], true, &LIVE).unwrap().contains(&spawn), "off master it isn't stacked: it waits");
        let stacked = Order { fork_from: "origin/feature/PROJ-1".into(), ..OrderRepo::get(&db, &TicketKey("PROJ-2".into())).unwrap().unwrap() };
        OrderRepo::dispatch(&db, &stacked).unwrap();
        assert!(plan(&db, &[], true, &LIVE).unwrap().contains(&spawn), "off the parent's branch it spawns");
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]); // the parent, still building
        assert!(!plan(&db, &[], true, &LIVE).unwrap().contains(&spawn), "a parent still building isn't stacked on");
    }

    #[test]
    fn a_forge_that_cant_stack_never_stacks() {
        // GitHub has no MR dependencies: a child of an in-flight parent is BLOCKED (it waits for
        // the merge, then dispatches off the default branch).
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        ship(&db, 101, "PROJ-1", ShipState::Open);
        ticket(&db, "PROJ-2", TicketStatus::Todo, false, vec!["PROJ-1"]);
        order(&db, "PROJ-2", true);
        let t2 = TicketRepo::get(&db, &TicketKey("PROJ-2".into())).unwrap().unwrap();
        assert_eq!(classify(&db, &t2, &db.armada().unwrap(), false).unwrap(), Some(Classification::Blocked));
        assert!(!plan(&db, &[], false, &LIVE).unwrap().iter().any(|a| matches!(a, Action::Spawn { .. })));
    }

    #[test]
    fn no_spawn_when_blocker_has_no_ship_to_fork_from() {
        // Same shape but the parent has NO open ship → BLOCKED, not STACKED → the child waits.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]); // parent, no ship
        ticket(&db, "PROJ-2", TicketStatus::Todo, false, vec!["PROJ-1"]);
        order(&db, "PROJ-2", true);
        assert!(
            !plan(&db, &[], true, &LIVE).unwrap().iter().any(|a| matches!(a, Action::Spawn { .. })),
            "a blocked child with no parent ship to fork from doesn't spawn"
        );
    }

    // ── handoff ───────────────────────────────────────────────────────────────────

    #[test]
    fn handoff_when_builder_reports_concluded() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        let w = live_cog(&db, CrewKind::Worker, "PROJ-1", Liveness::Quiet);
        report(&db, &w, CogState::Worker(WorkerState::Concluded));
        assert_eq!(plan(&db, &[w], true, &LIVE).unwrap(), vec![Action::Handoff { ticket: "PROJ-1".into() }]);
    }

    #[test]
    fn no_handoff_before_the_builder_concludes() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        let w = live_cog(&db, CrewKind::Worker, "PROJ-1", Liveness::Active);
        report(&db, &w, CogState::Worker(WorkerState::Implementing)); // not done yet
        assert!(plan(&db, &[w], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn no_handoff_while_a_sailor_is_live() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        let w = live_cog(&db, CrewKind::Worker, "PROJ-1", Liveness::Quiet);
        report(&db, &w, CogState::Worker(WorkerState::Concluded));
        session(&db, CrewKind::Sailor, "PROJ-1", false); // sailor already sailing
        assert!(plan(&db, &[w], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn concluded_builder_hands_off_even_when_dead() {
        // Reported `concluded` then its tmux died — that's a finish, not a crash.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        let w = live_cog(&db, CrewKind::Worker, "PROJ-1", Liveness::Dead);
        report(&db, &w, CogState::Worker(WorkerState::Concluded));
        assert_eq!(plan(&db, &[w], true, &LIVE).unwrap(), vec![Action::Handoff { ticket: "PROJ-1".into() }]);
    }

    // ── reap ──────────────────────────────────────────────────────────────────────

    #[test]
    fn reap_when_ship_merged_and_a_session_is_live() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        session(&db, CrewKind::Sailor, "PROJ-1", false); // live sailor to reap
        ship(&db, 10, "PROJ-1", ShipState::Merged);
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), vec![Action::Reap { ticket: "PROJ-1".into() }]);
    }

    #[test]
    fn a_terminal_ticket_with_an_order_reaps_with_no_cog_left() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Cancelled, false, vec![]);
        order(&db, "PROJ-1", true); // no session at all: nothing live to trigger the per-cog reap
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), vec![Action::Reap { ticket: "PROJ-1".into() }]);
    }

    #[test]
    fn terminal_ticket_reaps_its_live_session() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Done, false, vec![]);
        let cogs = vec![dead_cog("PROJ-1", CrewKind::Sailor)]; // live-in-ledger, ticket Done
        assert_eq!(plan(&db, &cogs, true, &LIVE).unwrap(), vec![Action::Reap { ticket: "PROJ-1".into() }]);
    }

    // ── heal ──────────────────────────────────────────────────────────────────────

    #[test]
    fn heal_relaunches_its_own_id_fresh_when_no_transcript_exists() {
        // `/wt` has no transcript, so claude must start the id fresh (`--resume` would refuse).
        let mut cog = dead_cog("PROJ-1", CrewKind::Hand);
        assert_eq!(Launch::relaunch(&cog.session), Launch::Plain, "no stored id");
        cog.session.harness_session_id = Some("abc-123".into());
        assert_eq!(Launch::relaunch(&cog.session), Launch::Fresh("abc-123"));
    }

    #[test]
    fn launch_cmd_resumes_or_starts_fresh() {
        assert_eq!(launch_cmd("hand", Launch::Resume("abc"), None), "claude --resume abc --agent hand");
        assert_eq!(launch_cmd("hand", Launch::Fresh("abc"), None), "claude --session-id abc --agent hand");
        assert_eq!(launch_cmd("hand", Launch::Plain, None), "claude --agent hand");
        assert_eq!(launch_cmd("hand", Launch::Fresh("abc"), Some(Effort::High)), "claude --effort high --session-id abc --agent hand");
    }

    #[test]
    fn heal_a_dead_live_session_on_an_active_ticket() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        let cogs = vec![dead_cog("PROJ-1", CrewKind::Worker)];
        assert_eq!(
            plan(&db, &cogs, true, &LIVE).unwrap(),
            vec![Action::Heal { ticket: "PROJ-1".into(), kind: "worker".into() }]
        );
    }

    #[test]
    fn no_heal_when_the_session_is_anchored() {
        // Dead + no deliberate-stop report would normally heal; the operator anchor holds it
        // dormant (the authoritative hold, even before the cog self-reports `anchored`).
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        let mut cog = dead_cog("PROJ-1", CrewKind::Worker);
        cog.session.anchored_at = Some("t1".into());
        assert!(plan(&db, &[cog], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn a_dead_escalated_cog_is_healed_in_place_worker_or_sailor() {
        // A restart mustn't strand an escalation: it comes back in its pane, still escalated.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        let w = live_cog(&db, CrewKind::Worker, "PROJ-1", Liveness::Dead);
        report(&db, &w, CogState::Worker(WorkerState::Escalated));
        assert_eq!(plan(&db, &[w], true, &LIVE).unwrap(), vec![Action::Heal { ticket: "PROJ-1".into(), kind: "worker".into() }]);
        ticket(&db, "PROJ-2", TicketStatus::InQa, false, vec![]);
        let s = live_cog(&db, CrewKind::Sailor, "PROJ-2", Liveness::Dead);
        report(&db, &s, CogState::Sailor(SailorState::Escalated));
        assert_eq!(plan(&db, &[s], true, &LIVE).unwrap(), vec![Action::Heal { ticket: "PROJ-2".into(), kind: "sailor".into() }]);
    }

    #[test]
    fn no_heal_when_the_cog_reported_an_anchor() {
        // Anchored → the operator's hold, not a crash: leave it alone.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        let w = live_cog(&db, CrewKind::Worker, "PROJ-1", Liveness::Dead);
        report(&db, &w, CogState::Worker(WorkerState::Anchored));
        assert!(plan(&db, &[w], true, &LIVE).unwrap().is_empty());
    }

    // ── dry-run ───────────────────────────────────────────────────────────────────

    #[test]
    fn dry_run_tick_logs_the_plan_and_executes_nothing() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        order(&db, "PROJ-1", true);

        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        let n = tick(&db, &tracker, &host, &FakeForge::new(), &[], "/project", &DRY).unwrap();
        assert_eq!(n, 1);

        let ev = db.since(Seq(0)).unwrap();
        let t = ev.iter().find(|e| e.entity_ref == "reconcile").expect("a reconcile event");
        assert_eq!(t.kind, EventKind::TickRan);
        assert_eq!(t.payload["dry_run"], true);
        assert_eq!(t.payload["planned"][0]["action"], "spawn");
        assert_eq!(t.payload["planned"][0]["ticket"], "PROJ-1");

        // dry-run executed nothing: no session, no Jira claim, no launch.
        assert!(SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap().is_empty());
        assert!(tracker.moves.borrow().is_empty());
        assert!(host.spawned.borrow().is_empty());
    }

    // ── executor: spawn (live, through the ports) ────────────────────────────────────

    /// Records every Jira transition asked of it; `get`/`active_sprint` are unused by the
    /// executor, so they're left unimplemented.
    struct FakeTracker {
        moves: RefCell<Vec<(String, TicketStatus)>>,
        claims: RefCell<Vec<String>>, // tickets claimed
        peer: RefCell<bool>,          // whether assigned_peer names one
        fail_claim: RefCell<bool>,    // force the claim to fail (best-effort test)
        parent: RefCell<Option<TicketKey>>, // what parent_of returns
        subtasks: RefCell<Vec<TicketStatus>>, // what subtasks returns
    }
    impl FakeTracker {
        fn new() -> Self {
            Self {
                moves: RefCell::new(vec![]),
                claims: RefCell::new(vec![]),
                peer: RefCell::new(false),
                fail_claim: RefCell::new(false),
                parent: RefCell::new(None),
                subtasks: RefCell::new(vec![]),
            }
        }
    }
    impl Tracker for FakeTracker {
        fn preflight(&self) -> Result<String> {
            Ok("fake".into())
        }
        fn board(&self) -> Result<Vec<TrackerTicket>> {
            Ok(vec![])
        }
        fn get(&self, _key: &TicketKey) -> Result<TrackerTicket> {
            unimplemented!("the executor never reads the tracker")
        }
        fn transition(&self, key: &TicketKey, to: TicketStatus) -> Result<()> {
            self.moves.borrow_mut().push((key.0.clone(), to));
            Ok(())
        }
        fn assigned_peers(&self, keys: &[TicketKey]) -> Result<Vec<(TicketKey, String)>> {
            Ok(if *self.peer.borrow() { keys.iter().map(|k| (k.clone(), "a peer".into())).collect() } else { vec![] })
        }
        fn assign_to_me(&self, _key: &TicketKey) -> Result<()> {
            Ok(())
        }
        fn claim(&self, key: &TicketKey) -> Result<()> {
            if *self.fail_claim.borrow() {
                return Err(anyhow!("forced partial claim"));
            }
            self.claims.borrow_mut().push(key.0.clone());
            Ok(())
        }
        fn parent_of(&self, _key: &TicketKey) -> Result<Option<TicketKey>> {
            Ok(self.parent.borrow().clone())
        }
        fn children(&self, _parent: &TicketKey) -> Result<Vec<TrackerTicket>> {
            let child = |(i, status): (usize, &TicketStatus)| TrackerTicket {
                key: TicketKey(format!("PROJ-{}", 900 + i)),
                title: "t".into(),
                status: *status,
                assignee: None,
                convoy: None,
                blocked_by: vec![],
                labels: vec![],
            };
            Ok(self.subtasks.borrow().iter().enumerate().map(child).collect())
        }
        fn read(&self, _: &TicketKey) -> Result<domain::TicketDetail> {
            unimplemented!()
        }
        fn create(&self, _: &domain::TicketDraft) -> Result<TicketKey> {
            unimplemented!()
        }
        fn edit(&self, _: &TicketKey, _: &str) -> Result<()> {
            Ok(())
        }
        fn set_fields(&self, _: &TicketKey, _: &domain::TicketFields) -> Result<()> {
            Ok(())
        }
        fn search(&self, _: &str) -> Result<Vec<domain::TicketDetail>> {
            Ok(vec![])
        }
        fn sprint(&self, _: &TicketKey, _: bool) -> Result<()> {
            Ok(())
        }
        fn label(&self, _: &TicketKey, _: &str, _: bool) -> Result<()> {
            unimplemented!()
        }
        fn unclaim(&self, _: &TicketKey) -> Result<()> {
            Ok(())
        }
        fn link(&self, _: &TicketKey, _: &TicketKey, _: domain::TicketLink, _: bool) -> Result<()> {
            Ok(())
        }
        fn comment(&self, _: &TicketKey, _: &str) -> Result<()> {
            Ok(())
        }
        fn set_epic(&self, _: &TicketKey, _: &ConvoyKey) -> Result<()> {
            Ok(())
        }
    }

    /// `snapshot` returns a configured `ForgeShip` (for LaunchSailor's fresh poll) or errors,
    /// in which case `launch_sailor` falls back to the last synced snapshot.
    struct FakeForge {
        snapshot: RefCell<Option<ForgeShip>>,
        review_requested: RefCell<Vec<String>>, // tickets request_review was called for
        blocks: RefCell<Vec<(i64, Vec<i64>)>>,  // the sync_blocks calls
        retargets: RefCell<Vec<(i64, String)>>,
        drafted: RefCell<Vec<(i64, bool)>>, // the set_draft calls
        compare: RefCell<Option<Vec<String>>>, // None = the forge can't compare (gate falls open)
    }
    impl FakeForge {
        fn new() -> Self {
            Self {
                snapshot: RefCell::new(None),
                review_requested: RefCell::new(vec![]),
                blocks: RefCell::new(vec![]),
                retargets: RefCell::new(vec![]),
                drafted: RefCell::new(vec![]),
                compare: RefCell::new(None),
            }
        }
    }
    impl Forge for FakeForge {
        fn preflight(&self) -> Result<String> {
            Ok("fake".into())
        }
        fn stacks(&self) -> bool {
            true
        }

        fn armada_is_exact(&self) -> bool {
            false
        }
        fn armada(&self) -> Result<Vec<ForgeShip>> {
            Ok(vec![])
        }
        fn snapshot(&self, _iid: i64) -> Result<ForgeShip> {
            self.snapshot.borrow().clone().ok_or_else(|| anyhow!("no fake snapshot"))
        }
        fn review_state(&self, _iid: i64, _pilot: &str) -> Result<ReviewState> {
            unimplemented!()
        }
        fn rebase(&self, _iid: i64) -> Result<()> {
            Ok(())
        }
        fn sync_blocks(&self, child: i64, parents: &[i64]) -> Result<usize> {
            self.blocks.borrow_mut().push((child, parents.to_vec()));
            Ok(0)
        }
        fn arm_merge(&self, _iid: i64) -> Result<()> {
            Ok(())
        }
        fn disarm(&self, _iid: i64) -> Result<()> {
            Ok(())
        }
        fn close_mr(&self, _: i64) -> Result<()> {
            Ok(())
        }
        fn set_draft(&self, iid: i64, draft: bool) -> Result<()> {
            self.drafted.borrow_mut().push((iid, draft));
            Ok(())
        }
        fn open_mr(&self, _: &domain::MrDraft) -> Result<String> {
            Ok("https://x/1".into())
        }
        fn describe_mr(&self, _: i64, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn retarget(&self, iid: i64, target: &str) -> Result<()> {
            self.retargets.borrow_mut().push((iid, target.into()));
            Ok(())
        }
        fn ci(&self, _: i64) -> Result<domain::CiReport> {
            unimplemented!()
        }
        fn retry_ci(&self, _: i64) -> Result<()> {
            Ok(())
        }
        fn reply(&self, _: i64, _: &str, _: &str, _: bool) -> Result<()> {
            Ok(())
        }
        fn fetch_ref(&self, iid: i64) -> String {
            format!("pull/{iid}/head")
        }
        fn post_review(&self, _: i64, _: &str, _: bool) -> Result<()> {
            Ok(())
        }
        fn request_review(&self, ticket: &TicketKey) -> Result<Vec<String>> {
            self.review_requested.borrow_mut().push(ticket.0.clone());
            Ok(vec!["alice".into(), "bob".into()])
        }
        fn compare(&self, _from: &str, _to: &str) -> Result<Vec<String>> {
            self.compare.borrow().clone().ok_or_else(|| anyhow!("no fake compare"))
        }
    }

    /// Records spawns; the liveness probes return harmless defaults.
    struct FakeHost {
        spawned: RefCell<Vec<(String, String, String)>>, // (name, cwd, cmd)
        killed: RefCell<Vec<String>>,
        sent: RefCell<Vec<(String, String)>>, // (name, text)
    }
    impl FakeHost {
        fn new() -> Self {
            Self { spawned: RefCell::new(vec![]), killed: RefCell::new(vec![]), sent: RefCell::new(vec![]) }
        }
    }
    impl SessionHost for FakeHost {
        fn preflight(&self) -> Result<String> {
            Ok("fake".into())
        }
        fn spawn(&self, name: &str, cwd: &Path, cmd: &str) -> Result<()> {
            self.spawned.borrow_mut().push((name.into(), cwd.display().to_string(), cmd.into()));
            Ok(())
        }
        fn alive(&self, _name: &str) -> Result<bool> {
            Ok(false)
        }
        fn last_activity(&self, _name: &str) -> Result<Option<i64>> {
            Ok(None)
        }
        fn attached(&self, _: &str) -> Result<bool> {
            Ok(false)
        }
        fn kill(&self, name: &str) -> Result<()> {
            self.killed.borrow_mut().push(name.into());
            Ok(())
        }
        fn send(&self, name: &str, text: &str) -> Result<()> {
            self.sent.borrow_mut().push((name.into(), text.into()));
            Ok(())
        }
        fn list(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }
    }

    #[test]
    fn executes_spawn_claims_jira_records_the_session_and_launches() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));

        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        assert_eq!(tick(&db, &tracker, &host, &FakeForge::new(), &[], "/project", &LIVE).unwrap(), 1);

        // Jira claimed: To Do → In Progress, and the ledger with it (off the frontier now).
        assert_eq!(
            tracker.moves.borrow().as_slice(),
            &[("PROJ-1".to_string(), TicketStatus::InProgress)]
        );
        assert_eq!(status_of(&db, "PROJ-1"), Some(TicketStatus::InProgress), "the ledger moved with Jira");
        // ...then the claim follow-ons.
        assert_eq!(tracker.claims.borrow().as_slice(), &["PROJ-1".to_string()]);
        // a live worker session now exists in the order's worktree.
        let sessions = SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].kind, CrewKind::Worker);
        assert_eq!(sessions[0].worktree_path, "/wt/PROJ-1");
        assert!(sessions[0].ended_at.is_none());
        // fleetd minted + captured a session id for the transcript (the #22 capture).
        assert!(sessions[0].harness_session_id.is_some(), "a session id was captured at spawn");
        // the cog was launched with that id: claude --session-id <uuid> --agent worker.
        let spawned = host.spawned.borrow();
        assert_eq!(spawned.len(), 1);
        let (name, cwd, cmd) = &spawned[0];
        assert_eq!(name, "worker-PROJ-1");
        assert_eq!(cwd, "/wt/PROJ-1");
        assert!(
            cmd.starts_with("FLEET_COG=worker FLEET_TICKET=PROJ-1 claude --session-id ") && cmd.ends_with(" --agent worker"),
            "cmd was: {cmd}"
        );
        // a SessionStarted CDC event was emitted for the ticket.
        let ev = db.since(Seq(0)).unwrap();
        assert!(ev
            .iter()
            .any(|e| e.kind == EventKind::SessionStarted && e.payload["ticket"] == "PROJ-1"));
    }

    #[test]
    fn executes_hand_spawn_skips_the_claim_ceremony_but_records_and_launches() {
        // A hand is operator intent — it must not move the ticket's lane, re-label, or re-sprint.
        // So a hand spawn touches Jira for NOTHING (not even the transition); it just records the
        // session + launches in the worktree.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        order_wt(&db, "PROJ-1", false, Some("/wt/PROJ-1")); // hand order

        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        assert_eq!(tick(&db, &tracker, &host, &FakeForge::new(), &[], "/project", &LIVE).unwrap(), 1);

        assert!(tracker.moves.borrow().is_empty(), "a hand never transitions the ticket");
        assert!(tracker.claims.borrow().is_empty(), "a hand runs no claim follow-ons");
        // ...but the session is recorded and the cog launched.
        let sessions = SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].kind, CrewKind::Hand);
        assert!(sessions[0].ended_at.is_none());
        assert_eq!(host.spawned.borrow().first().map(|s| s.0.as_str()), Some("hand-PROJ-1"));
    }

    #[test]
    fn spawns_a_ticketless_hand_in_a_worktree() {
        // `fleetc hand` path: a hand with NO ticket + NO order, recorded as a tracked session and
        // launched as hand-<worktree-basename>.
        let db = db();
        let host = FakeHost::new();
        spawn_ticketless_hand(&db, &host, "/wt/scratch", &BARE).unwrap();
        let live = SessionRepo::live(&db).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].kind, CrewKind::Hand);
        assert!(live[0].ticket.is_none(), "ticketless");
        assert_eq!(live[0].worktree_path, "/wt/scratch");
        let spawned = host.spawned.borrow();
        assert_eq!(spawned[0].0, "hand-scratch");
        assert!(spawned[0].2.ends_with("--agent hand"), "cmd: {}", spawned[0].2);
    }

    #[test]
    fn spawn_without_a_worktree_is_recorded_as_failed_and_never_claims_jira() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        order_wt(&db, "PROJ-1", true, None); // producer hasn't materialised a worktree

        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        assert_eq!(tick(&db, &tracker, &host, &FakeForge::new(), &[], "/project", &LIVE).unwrap(), 0, "nothing applied");

        assert!(tracker.moves.borrow().is_empty(), "no Jira claim without a worktree");
        assert!(SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap().is_empty());
        assert!(host.spawned.borrow().is_empty());
        // the failure is recorded on the live TickRan event (never fatal).
        let ev = db.since(Seq(0)).unwrap();
        let tick_ev =
            ev.iter().rev().find(|e| e.entity_ref == "reconcile").expect("a TickRan event");
        assert_eq!(tick_ev.payload["dry_run"], false);
        assert_eq!(tick_ev.payload["failed"][0]["action"]["action"], "spawn");
    }

    #[test]
    fn live_tick_with_no_actions_executes_nothing() {
        let db = db();
        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        assert_eq!(tick(&db, &tracker, &host, &FakeForge::new(), &[], "/project", &LIVE).unwrap(), 0);
        assert!(tracker.moves.borrow().is_empty());
        assert!(host.spawned.borrow().is_empty());
    }

    #[test]
    fn spawn_is_a_no_op_when_a_live_cog_already_holds_the_lock() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt"));
        session(&db, CrewKind::Worker, "PROJ-1", false); // a live worker already holds the slot

        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        // Call the executor path directly: plan(, true) would gate this out, but the DB lock is the
        // real guard — a lock hit must be a benign skip, not a failure.
        spawn(&db, &tracker, &host, "PROJ-1", "worker", &BARE).unwrap();

        // no duplicate session, no second launch.
        assert_eq!(SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap().len(), 1);
        assert!(host.spawned.borrow().is_empty(), "no launch when the lock skips the spawn");
    }

    #[test]
    fn spawn_skips_a_ticket_owned_by_a_peer() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        let tracker = FakeTracker::new();
        *tracker.peer.borrow_mut() = true; // a teammate owns it
        let host = FakeHost::new();

        spawn(&db, &tracker, &host, "PROJ-1", "worker", &BARE).unwrap();

        // the peer is respected: nothing moved, nothing claimed, no session, no launch.
        assert!(tracker.moves.borrow().is_empty(), "no transition on a peer's ticket");
        assert!(tracker.claims.borrow().is_empty());
        assert!(SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap().is_empty());
        assert!(host.spawned.borrow().is_empty());
    }

    #[test]
    fn spawn_survives_a_partial_claim() {
        // A claim follow-on failing is a partial claim — logged, not fatal: the ticket is still
        // transitioned, the session recorded, the cog launched.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        let tracker = FakeTracker::new();
        *tracker.fail_claim.borrow_mut() = true;
        let host = FakeHost::new();

        spawn(&db, &tracker, &host, "PROJ-1", "worker", &BARE).unwrap();

        assert_eq!(tracker.moves.borrow().len(), 1, "transitioned despite the partial claim");
        assert_eq!(SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap().len(), 1);
        assert_eq!(host.spawned.borrow().len(), 1, "the cog still launched");
    }

    // ── executor: handoff ────────────────────────────────────────────────────────────

    #[test]
    fn executes_handoff_moves_to_in_qa_and_reaps_the_builder() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        let w = live_cog(&db, CrewKind::Worker, "PROJ-1", Liveness::Quiet);
        report(&db, &w, CogState::Worker(WorkerState::Concluded));

        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        let forge = FakeForge::new();
        assert_eq!(tick(&db, &tracker, &host, &forge, &[w], "/project", &LIVE).unwrap(), 1);

        // Jira moved In Progress → In QA, and the ledger with it.
        assert_eq!(tracker.moves.borrow().as_slice(), &[("PROJ-1".to_string(), TicketStatus::InQa)]);
        assert_eq!(status_of(&db, "PROJ-1"), Some(TicketStatus::InQa), "the ledger moved with Jira");
        // The ready MR was handed to the team's review (once, at handoff).
        assert_eq!(forge.review_requested.borrow().as_slice(), &["PROJ-1".to_string()]);
        // Handoff does NOT launch the sailor (LaunchSailor owns that) — it only reaps the builder.
        assert!(host.spawned.borrow().is_empty(), "handoff launches no sailor");
        assert_eq!(host.killed.borrow().as_slice(), &["worker-PROJ-1".to_string()]);
        // ledger: the builder is ended; no sailor was created here.
        let sessions = SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap();
        let builder = sessions.iter().find(|s| s.kind == CrewKind::Worker).unwrap();
        assert!(builder.ended_at.is_some(), "builder reaped");
        assert!(sessions.iter().all(|s| s.kind != CrewKind::Sailor), "no sailor from handoff");
        // CDC: builder SessionEnded (reason=handoff); no sailor SessionStarted.
        let ev = db.since(Seq(0)).unwrap();
        assert!(ev.iter().any(|e| e.kind == EventKind::SessionEnded && e.payload["reason"] == "handoff"));
        assert!(!ev.iter().any(|e| e.kind == EventKind::SessionStarted && e.payload["kind"] == "sailor"));
    }

    #[test]
    fn hand_handoff_promotes_its_order_to_auto_so_a_sailor_takes_over() {
        // The "pawn it off" flow: a HAND the operator drove reports concluded → handoff promotes
        // its manual order to AUTO (so LaunchSailor engages a sailor), moves Jira → In QA, reaps it.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        order_wt(&db, "PROJ-1", false, Some("/wt/PROJ-1")); // manual (hand) order
        let h = live_cog(&db, CrewKind::Hand, "PROJ-1", Liveness::Quiet);
        report(&db, &h, CogState::Hand(HandState::Concluded));

        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        assert_eq!(tick(&db, &tracker, &host, &FakeForge::new(), &[h], "/project", &LIVE).unwrap(), 1);

        assert!(
            OrderRepo::get(&db, &TicketKey("PROJ-1".into())).unwrap().unwrap().auto_impl,
            "the hand's order is promoted to auto → LaunchSailor will engage a sailor",
        );
        assert_eq!(tracker.moves.borrow().as_slice(), &[("PROJ-1".to_string(), TicketStatus::InQa)]);
        assert_eq!(host.killed.borrow().as_slice(), &["hand-PROJ-1".to_string()], "the hand is reaped");
    }

    #[test]
    fn a_hand_done_with_no_mr_closes_its_ticket() {
        // Work off the line (no MR): the hand reports done → reap: Jira Done, the hand ended.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        order_wt(&db, "PROJ-1", false, Some("/wt/PROJ-1"));
        let h = live_cog(&db, CrewKind::Hand, "PROJ-1", Liveness::Quiet);
        report(&db, &h, CogState::Hand(HandState::Done));
        assert_eq!(plan(&db, std::slice::from_ref(&h), true, &LIVE).unwrap(), vec![Action::Reap { ticket: "PROJ-1".into() }]);

        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        tick(&db, &tracker, &host, &FakeForge::new(), &[h], "/project", &LIVE).unwrap();
        assert_eq!(tracker.moves.borrow().as_slice(), &[("PROJ-1".to_string(), TicketStatus::Done)]);
        assert_eq!(host.killed.borrow().as_slice(), &["hand-PROJ-1".to_string()], "the hand is reaped");
    }

    // ── LaunchSailor (the cold-loop sweep trigger) ───────────────────────────────────

    #[test]
    fn launches_a_sailor_when_an_open_ship_changed_since_last_sweep() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1")); // an AUTO order with a worktree → sailor-eligible
        ship(&db, 10, "PROJ-1", ShipState::Open); // swept = None → first sweep always fires
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), vec![Action::LaunchSailor { ticket: "PROJ-1".into() }]);
    }

    #[test]
    fn no_launch_on_a_manual_order_or_an_undispatched_ship() {
        // A manual order (a hand, operator-driven) spawns a HAND — never a cold-loop sailor —
        // even though its ship changed; the hand lands it. And an open ship with NO order (never
        // dispatched by the fleet) gets nothing — the fleet only lands work it commissioned.
        let d1 = db(); // `d1`/`d2`, not `db` — a `let db` shadows the db() helper below
        ticket(&d1, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&d1, "PROJ-1", false, Some("/wt/PROJ-1")); // auto_impl=false → hand
        ship(&d1, 10, "PROJ-1", ShipState::Open);
        assert_eq!(
            plan(&d1, &[], true, &LIVE).unwrap(),
            vec![Action::Spawn { ticket: "PROJ-1".into(), kind: "hand".into() }],
            "a manual/hand order spawns a hand, never a cold-loop sailor",
        );

        let d2 = db();
        ticket(&d2, "PROJ-2", TicketStatus::InQa, false, vec![]); // no order at all
        ship(&d2, 11, "PROJ-2", ShipState::Open);
        assert_eq!(plan(&d2, &[], true, &LIVE).unwrap(), vec![Action::LaunchLookout { iid: 11 }], "no order → no sailor; an ally's to review");
    }

    #[test]
    fn a_blocked_ship_is_swept_and_resweeps_when_its_blocker_lands() {
        // PROJ-2 is blocked by PROJ-1 (not Done): a blocker gates only the merge (`fleetc arm`
        // refuses), never the sweep — so PROJ-2's MR still gets a sailor.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        ticket(&db, "PROJ-2", TicketStatus::InQa, false, vec!["PROJ-1"]);
        order_wt(&db, "PROJ-2", true, Some("/wt/PROJ-2"));
        ship(&db, 10, "PROJ-2", ShipState::Open);
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), vec![Action::LaunchSailor { ticket: "PROJ-2".into() }]);

        // Swept while blocked (the sweep couldn't arm) → quiet while nothing changes…
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == 10).unwrap();
        let snap = ShipRepo::snapshot(&db, &s.id).unwrap().unwrap();
        db.set_swept(&s.id, Some(&ship_fingerprint(&snap, true, 0))).unwrap();
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty(), "unchanged while PROJ-1 is open");

        // …until PROJ-1 lands: the blocker lifting is itself a change → the sweep that arms.
        ticket(&db, "PROJ-1", TicketStatus::Done, false, vec![]);
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), vec![Action::LaunchSailor { ticket: "PROJ-2".into() }]);
    }

    #[test]
    fn a_ticket_a_teammate_holds_is_an_ally() {
        let db = db();
        let key = TicketKey("PROJ-1".into());
        ticket(&db, "PROJ-1", TicketStatus::Todo, true, vec![]);
        let class = |db: &SqliteLedger| {
            let t = TicketRepo::get(db, &key).unwrap().unwrap();
            classify(db, &t, &db.armada().unwrap(), true).unwrap()
        };
        assert_eq!(class(&db), Some(Classification::Hold));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        assert_eq!(class(&db), Some(Classification::Ally), "their MR is open on it: an ally, held or not");
        let mut t = TicketRepo::get(&db, &key).unwrap().unwrap();
        t.assignee = Some("me".into());
        TicketRepo::upsert(&db, &t).unwrap();
        assert_eq!(class(&db), Some(Classification::Hold), "assigned to us: ours, whoever's MR is on it");
        db.set_peers(std::slice::from_ref(&key), &[(key.clone(), "Morgan".into())]).unwrap();
        assert_eq!(class(&db), Some(Classification::Ally), "assigned to a teammate");
        db.set_peers(std::slice::from_ref(&key), &[]).unwrap();
        assert_eq!(class(&db), Some(Classification::Hold), "reassigned to us");
    }

    #[test]
    fn a_reply_alone_wakes_the_sailor() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == 10).unwrap();
        let snap = ShipRepo::snapshot(&db, &s.id).unwrap().unwrap();
        db.set_swept(&s.id, Some(&ship_fingerprint(&snap, false, 0))).unwrap();
        assert!(plan(&db, &[], true, &Levers { policy: LinePolicy { review_settle_secs: 0, ..LIVE.policy }, ..LIVE }).unwrap().is_empty(), "swept, unchanged");
        db.sync_snapshot(&ShipSnapshot { notes: snap.notes + 1, ..snap }).unwrap();
        assert_eq!(
            plan(&db, &[], true, &Levers { policy: LinePolicy { review_settle_secs: 0, ..LIVE.policy }, ..LIVE }).unwrap(),
            vec![Action::LaunchSailor { ticket: "PROJ-1".into() }],
            "a reviewer's reply, in a thread open or resolved"
        );
    }

    #[test]
    fn a_ticket_handed_to_a_teammate_is_ceded_never_sailed() {
        let db = db();
        let key = TicketKey("PROJ-1".into());
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), vec![Action::LaunchSailor { ticket: "PROJ-1".into() }], "ours: sailed");
        db.set_peers(std::slice::from_ref(&key), &[(key.clone(), "Alex".into())]).unwrap();
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), vec![Action::Cede { ticket: "PROJ-1".into() }], "theirs now: no sailor, our order ceded");
        clear(&db, &FakeHost::new(), "/project", "PROJ-1", false).unwrap();
        assert!(OrderRepo::get(&db, &key).unwrap().is_none(), "the order is gone");
        assert_eq!(TicketRepo::get(&db, &key).unwrap().unwrap().status, Some(TicketStatus::InQa), "the ticket is left as it stands");
        let after = plan(&db, &[], true, &LIVE).unwrap();
        assert!(!after.iter().any(|a| matches!(a, Action::Cede { .. } | Action::LaunchSailor { .. })), "an ally's MR now: {after:?}");
    }

    #[test]
    fn no_launch_when_the_ship_is_unchanged_since_the_last_sweep() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        // mark swept = the current fingerprint → nothing changed.
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == 10).unwrap();
        let snap = ShipRepo::snapshot(&db, &s.id).unwrap().unwrap();
        db.set_swept(&s.id, Some(&ship_fingerprint(&snap, false, 0))).unwrap();
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn a_ticket_that_needed_max_rulings_is_anchored_and_escalated_instead_of_sailed() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        let key = TicketKey("PROJ-1".into());
        let rule = || db.rule_alone(&key, &Ruling { question: "q".into(), answer: "a".into(), ruled_at: now_rfc3339(), by: domain::Ruler::Operator }).unwrap();
        let cap_2 = Levers { policy: LinePolicy { max_rulings: 2, boatswains: 1, ..LIVE.policy }, ..LIVE };

        rule();
        assert_eq!(plan(&db, &[], true, &cap_2).unwrap(), vec![Action::LaunchSailor { ticket: "PROJ-1".into() }], "1 of 2: sail on");
        rule();
        assert_eq!(plan(&db, &[], true, &cap_2).unwrap(), vec![Action::Capped { ticket: "PROJ-1".into(), rulings: 2 }]);

        let (forge, host) = (FakeForge::new(), FakeHost::new());
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == 10).unwrap();
        *forge.snapshot.borrow_mut() = Some(ForgeShip {
            iid: 10,
            url: "u".into(),
            target: "master".into(),
            source: String::new(),
            pilot: "me".into(),
            ticket: Some(key.clone()),
            title: "T".into(),
            state: ShipState::Open,
            head_sha: ShipRepo::snapshot(&db, &s.id).unwrap().unwrap().head_sha,
            has_conflicts: false,
            open_threads: 0,
            total_threads: 0,
            notes: 0,
            approvals: Approvals { current: 0, required: 0 },
            armed: false,
            on_merge_train: false,
            blocked_by: vec![],
            pipeline: None,
            merge_status: None,
        });
        capped(&db, &forge, &host, "PROJ-1", 2, &BARE).unwrap();
        assert!(TicketRepo::get(&db, &key).unwrap().unwrap().held, "anchored: ⚓");
        let cmd = host.spawned.borrow()[0].2.clone();
        assert!(cmd.contains("--agent sailor 'fleetd escalated PROJ-1 for you") && cmd.contains("Don'\\''t sweep"), "a sailor stands by: {cmd}");
        let sailor = SessionRepo::for_ticket(&db, &key).unwrap().into_iter().find(|s| s.kind == CrewKind::Sailor).unwrap();
        let case = db.open_case(&sailor.id).unwrap().expect("its escalation is a case");
        assert!(case.question.contains("needed 2 of your rulings"), "{}", case.question);
        let verdict = db.verdict(&case.id).unwrap().unwrap();
        assert_eq!((verdict.verdict, verdict.body.as_str()), (Verdict::Confirm, CAP_VERDICT), "CONFIRMed by fleetd: no inspection");
        let cogs = [Cog { session: sailor, liveness: Liveness::Idle }];
        assert!(plan(&db, &cogs, true, &cap_2).unwrap().is_empty(), "its captain's or the operator's to rule; no sweep");
    }

    #[test]
    fn a_sailor_waits_for_review_threads_to_hold_still() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == 10).unwrap();
        let sync = |mutate: &dyn Fn(&mut ShipSnapshot), at: &str| {
            let mut snap = ShipRepo::snapshot(&db, &s.id).unwrap().unwrap();
            mutate(&mut snap);
            snap.synced_at = at.into();
            db.sync_snapshot(&snap).unwrap();
        };
        let settling = Levers { policy: LinePolicy { review_settle_secs: 300, ..LIVE.policy }, ..LIVE };
        let launch = vec![Action::LaunchSailor { ticket: "PROJ-1".into() }];

        sync(&|n| n.pipeline = Some(PipelineStatus::Success), &now_rfc3339()); // threads didn't move
        assert_eq!(db.threads_changed_at(&s.id).unwrap(), None);
        sync(&|n| { n.open_threads = 1; n.total_threads = 1; }, &now_rfc3339()); // review a.1 lands
        assert!(plan(&db, &[], true, &settling).unwrap().is_empty(), "a reviewer may be mid-review: wait");
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), launch, "review_settle_secs 0: answer at once");

        sync(&|n| n.has_conflicts = true, &now_rfc3339());
        assert_eq!(plan(&db, &[], true, &settling).unwrap(), launch, "a conflict doesn't wait");
        sync(&|n| { n.has_conflicts = false; n.pipeline = Some(PipelineStatus::Failed) }, &now_rfc3339());
        assert_eq!(plan(&db, &[], true, &settling).unwrap(), launch, "nor does a red pipeline");

        let long_ago = "2000-01-01T00:00:00Z";
        sync(&|n| { n.open_threads = 2; n.total_threads = 2; n.pipeline = Some(PipelineStatus::Success) }, long_ago); // a.2
        sync(&|n| n.approvals.current = 1, &now_rfc3339()); // a later sync: the threads held still
        assert_eq!(db.threads_changed_at(&s.id).unwrap().as_deref(), Some(long_ago), "only a thread move restamps it");
        assert_eq!(plan(&db, &[], true, &settling).unwrap(), launch, "settled: the sailor answers");
        sync(&|n| n.notes += 1, &now_rfc3339()); // a reply in a thread, the counts unchanged
        assert!(plan(&db, &[], true, &settling).unwrap().is_empty(), "a reply moves the threads too: wait");
    }

    /// Re-sync ship `iid`'s snapshot through `mutate`, then mark swept = its (new) fingerprint —
    /// so the ship NEEDS the mutation's work but is "unchanged since last sweep" (`changed=false`).
    fn swept_with(db: &impl Ledger, iid: i64, mutate: impl FnOnce(&mut ShipSnapshot)) {
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == iid).unwrap();
        let mut snap = ShipRepo::snapshot(db, &s.id).unwrap().unwrap();
        mutate(&mut snap);
        db.sync_snapshot(&snap).unwrap();
        let snap = ShipRepo::snapshot(db, &s.id).unwrap().unwrap();
        db.set_swept(&s.id, Some(&ship_fingerprint(&snap, false, 0))).unwrap();
    }

    #[test]
    fn relaunches_a_sailor_on_a_failing_pipeline_even_when_unchanged() {
        // The needs-work net: a broken ship (failed pipeline) with no live sailor gets one even
        // though its fingerprint is UNCHANGED — the case fingerprint-change alone misses (an
        // escalated attendant was sunk/crashed, orphaning the failing ship).
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        swept_with(&db, 10, |s| s.pipeline = Some(PipelineStatus::Failed));
        assert_eq!(
            plan(&db, &[], true, &LIVE).unwrap(),
            vec![Action::LaunchSailor { ticket: "PROJ-1".into() }]
        );
    }

    #[test]
    fn relaunches_a_sailor_on_a_rebase_the_forge_could_not_finish() {
        // GitLab's own rebase failed: no merge conflict, but `merge_status` `conflict`. Only a
        // local rebase resolves it, so it's work for a sailor even when unchanged since its sweep.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        swept_with(&db, 10, |s| s.merge_status = Some("conflict".into()));
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), vec![Action::LaunchSailor { ticket: "PROJ-1".into() }]);
    }

    #[test]
    fn no_relaunch_on_a_blocked_ship_with_a_failing_pipeline() {
        // merge_request_blocked = waiting on an upstream MR, not working — needs_work excludes it
        // so we don't churn sailors on an unfixable-until-upstream failure; it re-engages via a
        // fingerprint change when the block clears.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        swept_with(&db, 10, |s| {
            s.pipeline = Some(PipelineStatus::Failed);
            s.merge_status = Some("merge_request_blocked".into());
        });
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty(), "a blocked ship doesn't re-launch while unchanged");
    }

    #[test]
    fn a_red_pipeline_waits_on_an_open_blocker_but_threads_dont() {
        // The red may be the blocker's to fix (a repo-wide failure): no sailor re-launched on it
        // while unchanged; the blocker landing re-fires the sweep. Open threads are still its work.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        ticket(&db, "PROJ-2", TicketStatus::InQa, false, vec!["PROJ-1"]);
        order_wt(&db, "PROJ-2", true, Some("/wt/PROJ-2"));
        ship(&db, 10, "PROJ-2", ShipState::Open);
        let swept = |mutate: &dyn Fn(&mut ShipSnapshot)| {
            let s = db.armada().unwrap().into_iter().find(|s| s.iid == 10).unwrap();
            let mut snap = ShipRepo::snapshot(&db, &s.id).unwrap().unwrap();
            mutate(&mut snap);
            db.sync_snapshot(&snap).unwrap();
            let snap = ShipRepo::snapshot(&db, &s.id).unwrap().unwrap();
            db.set_swept(&s.id, Some(&ship_fingerprint(&snap, true, 0))).unwrap();
        };
        let launch = vec![Action::LaunchSailor { ticket: "PROJ-2".into() }];
        swept(&|s| s.pipeline = Some(PipelineStatus::Failed));
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty(), "red, blocked, unchanged: it waits");
        swept(&|s| s.open_threads = 1);
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), launch, "a thread to answer is its work, blocked or not");
        swept(&|s| s.open_threads = 0);
        ticket(&db, "PROJ-1", TicketStatus::Done, false, vec![]);
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), launch, "the blocker landed");
    }

    #[test]
    fn no_relaunch_on_a_needy_ship_while_a_sailor_is_live() {
        // Loop-safety: a needy ship with a LIVE sailor (e.g. escalated, holding the slot) doesn't
        // re-launch — the live-sailor lock is what keeps needs_work from looping.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        swept_with(&db, 10, |s| s.pipeline = Some(PipelineStatus::Failed));
        session(&db, CrewKind::Sailor, "PROJ-1", false); // a live sailor holds the slot
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty(), "a live sailor blocks re-launch");
    }

    #[test]
    fn no_launch_when_the_ticket_is_held() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, true, vec![]); // held
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn no_launch_when_a_sailor_is_already_live() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        session(&db, CrewKind::Sailor, "PROJ-1", false); // a live sailor holds it
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn a_sailor_launches_on_a_ready_mr_never_a_draft_unless_its_ticket_is_anchored() {
        let free = db();
        ticket(&free, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&free, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&free, 10, "PROJ-1", ShipState::Draft); // drafted since its handoff: no hold
        let forge = FakeForge::new();
        *forge.snapshot.borrow_mut() = Some(ForgeShip {
            iid: 10,
            url: "u".into(),
            target: "master".into(),
            source: String::new(),
            pilot: "me".into(),
            ticket: Some(TicketKey("PROJ-1".into())),
            title: "T".into(),
            state: ShipState::Open,
            head_sha: "h".into(),
            has_conflicts: false,
            open_threads: 0,
            total_threads: 0,
            notes: 0,
            approvals: Approvals { current: 0, required: 0 },
            armed: false,
            on_merge_train: false,
            blocked_by: vec![],
            pipeline: None,
            merge_status: None,
        });
        launch_sailor(&free, &forge, &FakeHost::new(), "PROJ-1", None, &BARE).unwrap();
        assert_eq!(*forge.drafted.borrow(), vec![(10, false)], "marked ready before the sweep");

        let anchored = db();
        ticket(&anchored, "PROJ-1", TicketStatus::InQa, true, vec![]); // anchored: its draft is the hold
        order_wt(&anchored, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&anchored, 10, "PROJ-1", ShipState::Draft);
        let held = FakeForge::new();
        *held.snapshot.borrow_mut() = forge.snapshot.borrow().clone();
        launch_sailor(&anchored, &held, &FakeHost::new(), "PROJ-1", None, &BARE).unwrap();
        assert!(held.drafted.borrow().is_empty(), "an anchor's draft stays");
    }

    #[test]
    fn executes_launch_sailor_fresh_polls_sets_swept_and_spawns_in_the_order_worktree() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1")); // the sailor's worktree comes off the order
        ship(&db, 10, "PROJ-1", ShipState::Open); // helper snapshot: pipeline None

        // The fresh poll returns a DISTINCT state (pipeline Failed) so we can prove it landed.
        let forge = FakeForge::new();
        *forge.snapshot.borrow_mut() = Some(ForgeShip {
            iid: 10,
            url: "u".into(),
            target: "master".into(),
            source: String::new(),
            pilot: "me".into(),
            ticket: Some(TicketKey("PROJ-1".into())),
            title: "T".into(),
            state: ShipState::Open,
            head_sha: "fresh".into(),
            has_conflicts: false,
            open_threads: 0,
            total_threads: 0,
            notes: 0,
            approvals: Approvals { current: 0, required: 0 },
            armed: false,
            on_merge_train: false,
            blocked_by: vec![],
            pipeline: Some(PipelineStatus::Failed),
            merge_status: None,
        });
        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        assert_eq!(tick(&db, &tracker, &host, &forge, &[], "/project", &LIVE).unwrap(), 1);

        let sessions = SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap();
        let sailor = sessions.iter().find(|s| s.kind == CrewKind::Sailor).expect("a sailor");
        assert!(sailor.ended_at.is_none());
        assert_eq!(sailor.worktree_path, "/wt/PROJ-1");
        let spawned = host.spawned.borrow();
        assert_eq!(spawned.len(), 1);
        let (name, cwd, cmd) = &spawned[0];
        assert_eq!((name.as_str(), cwd.as_str()), ("sailor-PROJ-1", "/wt/PROJ-1"));
        assert!(
            cmd.starts_with("FLEET_COG=sailor FLEET_TICKET=PROJ-1 claude --session-id ") && cmd.ends_with(" --agent sailor"),
            "cmd was: {cmd}"
        );
        // the fresh poll was written to the ledger (pipeline now Failed, head_sha advanced).
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == 10).unwrap();
        let snap = ShipRepo::snapshot(&db, &s.id).unwrap().unwrap();
        assert_eq!(snap.pipeline, Some(PipelineStatus::Failed), "fresh poll landed");
        assert_eq!(snap.head_sha, "fresh");
        // swept recorded (so a second tick on the same snapshot wouldn't re-launch).
        assert!(s.swept.is_some(), "swept recorded at dispatch");
        assert_eq!(s.rounds, 1, "a sweep is a review round");
    }

    // ── LaunchLookout (the allied-ship review cold-loop) ────────────────────────────────────

    #[test]
    fn launches_the_lookout_on_an_unreviewed_allied_ship() {
        let db = db();
        allied_ship(&db, 77, ShipState::Open); // an allied MR, reviewed = None → review it
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), vec![Action::LaunchLookout { iid: 77 }]);
    }

    #[test]
    fn a_lookout_waits_for_an_allys_head_to_hold_still() {
        let db = db();
        allied_ship(&db, 77, ShipState::Open);
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == 77).unwrap();
        let push = |sha: &str, at: &str| {
            let mut snap = ShipRepo::snapshot(&db, &s.id).unwrap().unwrap();
            snap.head_sha = sha.into();
            snap.synced_at = at.into();
            db.sync_snapshot(&snap).unwrap();
        };
        let settling = Levers { policy: LinePolicy { review_settle_secs: 300, ..LIVE.policy }, ..LIVE };
        let launch = vec![Action::LaunchLookout { iid: 77 }];
        let long_ago = "2000-01-01T00:00:00Z";
        push("aaa", long_ago);
        assert_eq!(plan(&db, &[], true, &settling).unwrap(), launch, "its head held still: review it");
        push("bbb", &now_rfc3339());
        assert!(plan(&db, &[], true, &settling).unwrap().is_empty(), "a fresh push: its author may push again, wait");
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), launch, "review_settle_secs 0: review at once");
        let synced_again = now_rfc3339();
        push("bbb", &synced_again);
        assert_ne!(db.head_changed_at(&s.id).unwrap().as_deref(), Some(synced_again.as_str()), "only a head move restamps it");
    }

    #[test]
    fn no_lookout_launch_while_the_lookout_is_anchored() {
        // The operator anchored the review loop (its hold lives on the `lookout` row) → no relaunch,
        // even with an unreviewed ally waiting.
        let db = db();
        allied_ship(&db, 77, ShipState::Open);
        LookoutRepo::anchor(&db, "t").unwrap();
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn the_lookout_ignores_our_own_ships_but_reviews_a_peers_ticketed_one() {
        // Ours = dispatched (an order) — the sailor's. A peer's MR names a ticket too, but no order:
        // an ally, so the lookout reviews it.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        ship(&db, 10, "PROJ-1", ShipState::Open);
        let lookout = |db: &SqliteLedger| plan(db, &[], true, &LIVE).unwrap().into_iter().find(|a| matches!(a, Action::LaunchLookout { .. }));
        assert_eq!(lookout(&db), Some(Action::LaunchLookout { iid: 10 }), "a peer's ticketed MR is an ally");
        order(&db, "PROJ-1", true);
        assert_eq!(lookout(&db), None, "no lookout on our own ship");
    }

    #[test]
    fn no_lookout_when_every_ally_is_reviewed_at_head() {
        let db = db();
        allied_ship(&db, 77, ShipState::Open);
        mark_reviewed(&db, 77); // reviewed == head → nothing changed
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn no_lookout_for_a_draft_ally() {
        let db = db();
        allied_ship(&db, 77, ShipState::Draft); // a draft ally isn't ready to review
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn the_lookouts_lever_caps_the_reviews_one_per_ship_oldest_first() {
        let db = db();
        let watched = allied_ship_at(&db, 77, ShipState::Open, "2026-01-01T00:03:00Z");
        allied_ship_at(&db, 78, ShipState::Open, "2026-01-01T00:02:00Z");
        allied_ship_at(&db, 79, ShipState::Open, "2026-01-01T00:01:00Z");
        let launched = |cogs: &[Cog], lookouts| -> Vec<i64> {
            let plan = plan(&db, cogs, true, &Levers { policy: LinePolicy { lookouts, ..LIVE.policy }, ..LIVE }).unwrap();
            plan.into_iter().filter_map(|a| if let Action::LaunchLookout { iid } = a { Some(iid) } else { None }).collect()
        };
        assert_eq!(launched(&[], 2), [79, 78], "oldest MR first");
        assert_eq!(launched(&[], -1), [79, 78, 77], "-1: no cap");
        assert!(launched(&[], 0).is_empty(), "0: none");
        let on_77 = Cog { session: Session { ship: Some(watched), ..lookout_cog().session }, ..lookout_cog() };
        assert_eq!(launched(&[on_77], 2), [79], "a live lookout takes a seat, and keeps its ship");
    }

    // ── self-review: a lookout on our own MR ───────────────────────────────────────

    /// A worker on `key` in `review`, its ticket dispatched and its draft MR (`iid`) open.
    fn worker_in_review(db: &impl Ledger, key: &str, iid: i64, liveness: Liveness) -> Cog {
        ticket(db, key, TicketStatus::InProgress, false, vec![]);
        order_wt(db, key, true, Some(&format!("/wt/{key}")));
        ship(db, iid, key, ShipState::Draft);
        let cog = live_cog(db, CrewKind::Worker, key, liveness);
        report(db, &cog, CogState::Worker(WorkerState::Review));
        cog
    }

    fn lookout_on_ship(db: &impl Ledger, iid: i64) -> Cog {
        let id = db.armada().unwrap().into_iter().find(|s| s.iid == iid).unwrap().id;
        let session = Session { id: SessionId(0), ship: Some(id), ..lookout_cog().session };
        let id = SessionRepo::start(db, &session).unwrap().expect("session start");
        Cog { session: SessionRepo::get(db, &id).unwrap().unwrap(), liveness: Liveness::Active }
    }

    fn launched(actions: Vec<Action>) -> Vec<i64> {
        actions.into_iter().filter_map(|a| if let Action::LaunchLookout { iid } = a { Some(iid) } else { None }).collect()
    }

    #[test]
    fn a_worker_in_review_gets_a_lookout_on_its_draft_under_its_own_cap() {
        let db = db();
        let w1 = worker_in_review(&db, "PROJ-1", 7, Liveness::Quiet);
        let w2 = worker_in_review(&db, "PROJ-2", 8, Liveness::Quiet);
        allied_ship(&db, 77, ShipState::Open);
        let cogs = [w1.clone(), w2.clone()];
        let plan_with = |l: Levers| launched(plan(&db, &cogs, true, &l).unwrap());
        assert_eq!(plan_with(Levers { policy: LinePolicy { lookouts: 0, ..LIVE.policy }, ..LIVE }), [7, 8], "self_lookouts -1: no cap, apart from the allies'");
        assert_eq!(plan_with(Levers { policy: LinePolicy { self_lookouts: 1, ..LIVE.policy }, ..LIVE }), [77, 7], "each cap counts its own");
        assert_eq!(plan_with(Levers { policy: LinePolicy { self_lookouts: 0, lookouts: 0, ..LIVE.policy }, ..LIVE }), [] as [i64; 0]);

        mark_reviewed(&db, 7);
        assert_eq!(plan_with(Levers { policy: LinePolicy { lookouts: 0, ..LIVE.policy }, ..LIVE }), [8], "its head is reviewed");
        report(&db, &w2, CogState::Worker(WorkerState::Implementing));
        assert!(plan_with(Levers { policy: LinePolicy { lookouts: 0, ..LIVE.policy }, ..LIVE }).is_empty(), "not in review: no lookout on ours");
    }

    #[test]
    fn a_worker_in_review_is_woken_once_its_lookout_finished_or_healed_if_dead() {
        let db = db();
        let w = worker_in_review(&db, "PROJ-1", 7, Liveness::Quiet);
        let wake = Action::ReviewWake { ticket: "PROJ-1".into() };
        let wakes = |cogs: &[Cog]| plan(&db, cogs, true, &Levers { policy: LinePolicy { lookouts: 0, ..LIVE.policy }, ..LIVE }).unwrap().contains(&wake);
        assert!(!wakes(std::slice::from_ref(&w)), "not reviewed yet");

        mark_reviewed(&db, 7);
        let l = lookout_on_ship(&db, 7);
        assert!(!wakes(&[w.clone(), l.clone()]), "its lookout is still on it");
        SessionRepo::end(&db, &l.session.id, "t").unwrap();
        assert!(wakes(std::slice::from_ref(&w)), "reviewed, the lookout gone: wake it");

        let dead = Cog { liveness: Liveness::Dead, ..w };
        assert_eq!(
            plan(&db, &[dead], true, &Levers { policy: LinePolicy { lookouts: 0, ..LIVE.policy }, ..LIVE }).unwrap(),
            [Action::Heal { ticket: "PROJ-1".into(), kind: "worker".into() }],
            "dead: healed first, woken next tick"
        );
    }

    // ── trials: the pipeline tests a worker's head ─────────────────────────────────

    /// A worker on `key` on `trials`, its draft MR (`iid`) open, the pipeline on its head `pipeline`.
    fn worker_on_trials(db: &impl Ledger, key: &str, iid: i64, pipeline: Option<PipelineStatus>) -> Cog {
        let cog = worker_in_review(db, key, iid, Liveness::Quiet);
        report(db, &cog, CogState::Worker(WorkerState::Trials));
        pipeline_on(db, iid, pipeline);
        cog
    }

    /// The pipeline the forge reports on ship `iid`'s head.
    fn pipeline_on(db: &impl Ledger, iid: i64, pipeline: Option<PipelineStatus>) {
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == iid).unwrap();
        let snap = ShipRepo::snapshot(db, &s.id).unwrap().unwrap();
        db.sync_snapshot(&ShipSnapshot { pipeline, ..snap }).unwrap();
    }

    #[test]
    fn a_worker_on_trials_is_woken_once_its_pipeline_ends_or_healed_if_dead() {
        let db = db();
        let wake = Action::TrialsWake { ticket: "PROJ-1".into() };
        let wakes = |cogs: &[Cog]| plan(&db, cogs, true, &Levers { policy: LinePolicy { lookouts: 0, ..LIVE.policy }, ..LIVE }).unwrap().contains(&wake);
        let w = worker_on_trials(&db, "PROJ-1", 7, None);
        assert!(!wakes(std::slice::from_ref(&w)), "no pipeline on its head yet");
        pipeline_on(&db, 7, Some(PipelineStatus::Running));
        assert!(!wakes(std::slice::from_ref(&w)), "still running");
        assert!(!launched(plan(&db, std::slice::from_ref(&w), true, &LIVE).unwrap()).contains(&7), "untested: no lookout");
        for ended in [PipelineStatus::Success, PipelineStatus::Failed, PipelineStatus::Canceled, PipelineStatus::Manual] {
            pipeline_on(&db, 7, Some(ended));
            assert!(wakes(std::slice::from_ref(&w)), "{ended:?}: it ended");
        }
        let dead = Cog { liveness: Liveness::Dead, ..w };
        assert_eq!(
            plan(&db, &[dead], true, &Levers { policy: LinePolicy { lookouts: 0, ..LIVE.policy }, ..LIVE }).unwrap(),
            [Action::Heal { ticket: "PROJ-1".into(), kind: "worker".into() }],
            "dead: healed first, woken next tick"
        );
    }

    #[test]
    fn a_green_pipeline_puts_the_mr_up_for_review_and_a_red_one_wakes_the_worker_to_repair_it() {
        let db = db();
        let w = worker_on_trials(&db, "PROJ-1", 7, Some(PipelineStatus::Success));
        let (forge, host) = (FakeForge::new(), FakeHost::new());
        let fresh = |pipeline| ForgeShip {
            iid: 7,
            url: "u".into(),
            target: "master".into(),
            source: String::new(),
            pilot: "p".into(),
            ticket: None,
            title: "T".into(),
            state: ShipState::Draft,
            head_sha: "0123456789abcdef".into(),
            has_conflicts: false,
            open_threads: 0,
            total_threads: 0,
            notes: 0,
            approvals: Approvals { current: 0, required: 0 },
            armed: false,
            on_merge_train: false,
            blocked_by: vec![],
            pipeline,
            merge_status: None,
        };
        let state = || ReportRepo::latest(&db, &w.session.id).unwrap().unwrap().state;
        let woke = |pipeline, rounds| {
            host.sent.borrow_mut().clear();
            *forge.snapshot.borrow_mut() = Some(fresh(pipeline));
            trials_wake(&db, &forge, &host, "PROJ-1", rounds).unwrap();
            host.sent.borrow().first().map(|(_, text)| text.clone())
        };

        assert_eq!(woke(Some(PipelineStatus::Running), 5), None, "a push since: its pipeline still runs");
        assert_eq!(state(), CogState::Worker(WorkerState::Trials));

        assert_eq!(woke(Some(PipelineStatus::Success), 5), None, "green: the worker sleeps on");
        assert_eq!(state(), CogState::Worker(WorkerState::Review), "green: up for review");
        assert_eq!(launched(plan(&db, std::slice::from_ref(&w), true, &LIVE).unwrap()), [7], "a lookout on the tested head");

        report(&db, &w, CogState::Worker(WorkerState::Trials));
        let text = woke(Some(PipelineStatus::Failed), 2).unwrap();
        assert!(text.contains("failed at 01234567") && text.contains("red round 1 of 2") && text.contains("/fleet-repair"), "{text}");
        assert_eq!(state(), CogState::Worker(WorkerState::Implementing), "woken: no second wake");

        report(&db, &w, CogState::Worker(WorkerState::Trials));
        let text = woke(Some(PipelineStatus::Canceled), 2).unwrap();
        assert!(text.contains("canceled") && text.contains("the last of 2") && text.contains("escalate"), "{text}");
        let trials = db.armada().unwrap().into_iter().find(|s| s.iid == 7).unwrap().trials;
        assert_eq!(trials, 2, "each red pipeline is a trial round");
    }

    #[test]
    fn a_review_wake_carries_the_round_and_the_threads() {
        let db = db();
        let w = worker_in_review(&db, "PROJ-1", 7, Liveness::Quiet);
        mark_reviewed(&db, 7);
        let l = lookout_on_ship(&db, 7);
        SessionRepo::end(&db, &l.session.id, "t").unwrap();
        let forge = FakeForge::new();
        let fresh = |head: &str, open_threads| ForgeShip {
            iid: 7,
            url: "u".into(),
            target: "master".into(),
            source: String::new(),
            pilot: "p".into(),
            ticket: None,
            title: "T".into(),
            state: ShipState::Draft,
            head_sha: head.into(),
            has_conflicts: false,
            open_threads,
            total_threads: open_threads,
            notes: 0,
            approvals: Approvals { current: 0, required: 0 },
            armed: false,
            on_merge_train: false,
            blocked_by: vec![],
            pipeline: None,
            merge_status: None,
        };
        let host = FakeHost::new();
        let woke = |rounds| {
            host.sent.borrow_mut().clear();
            review_wake(&db, &forge, &host, "PROJ-1", rounds).unwrap();
            host.sent.borrow().first().map(|(_, text)| text.clone())
        };

        *forge.snapshot.borrow_mut() = Some(fresh("moved", 0));
        assert_eq!(woke(5), None, "the head moved since: not the one reviewed");
        *forge.snapshot.borrow_mut() = Some(fresh("s", 2));
        let text = woke(5).unwrap();
        assert!(text.contains("round 1") && text.contains("2 open threads") && text.contains("/fleet-parley"), "{text}");
        let latest = ReportRepo::latest(&db, &w.session.id).unwrap().unwrap().state;
        assert_eq!(latest, CogState::Worker(WorkerState::Implementing), "woken: no second wake");
        assert!(woke(1).unwrap().contains("escalate"), "the last round, threads still open");
        *forge.snapshot.borrow_mut() = Some(fresh("s", 0));
        assert!(woke(5).unwrap().contains("clean — conclude"));
    }

    #[test]
    fn a_lookout_that_dies_before_reporting_leaves_its_ship_unreviewed() {
        let db = db();
        allied_ship(&db, 77, ShipState::Open);
        let host = FakeHost::new();
        let reviewed = |db: &SqliteLedger| db.armada().unwrap().into_iter().find(|s| s.iid == 77).unwrap().reviewed;

        mark_reviewed(&db, 77);
        let died = lookout_on_ship(&db, 77);
        stand_down_lookout(&db, &host, "/project", &died.session.id).unwrap();
        assert_eq!(reviewed(&db), None, "no review stands: it's reviewed again");

        mark_reviewed(&db, 77);
        let done = lookout_on_ship(&db, 77);
        report(&db, &done, CogState::Lookout(LookoutState::Reviewed));
        stand_down_lookout(&db, &host, "/project", &done.session.id).unwrap();
        assert_eq!(reviewed(&db).as_deref(), Some("s"), "its review stands");
    }

    #[test]
    fn a_lookout_on_ours_or_an_allys_is_berthed_at_its_head_with_the_review_skill() {
        let (dir, project, sha) = crate::git::fixture::checkout("skill", &[7, 77]);
        let db = db();
        worker_in_review(&db, "PROJ-1", 7, Liveness::Quiet);
        allied_ship(&db, 77, ShipState::Open);
        let forge = FakeForge::new();
        let host = FakeHost::new();

        *forge.snapshot.borrow_mut() = Some(forge_ship(7, &sha));
        launch_lookout(&db, &forge, &host, &project, 7, Some("mr-review"), &BARE).unwrap();
        let (name, cwd, cmd) = host.spawned.borrow()[0].clone();
        assert_eq!(name, "lookout-PROJ-1");
        assert_eq!(Path::new(&cwd), dir.join("review/7"), "ours too: berthed, not in its worker's worktree");
        assert!(cmd.starts_with("FLEET_REVIEW_SKILL=mr-review FLEET_SHIP=7 claude "), "{cmd}");

        *forge.snapshot.borrow_mut() = Some(forge_ship(77, &sha));
        let ally = db.armada().unwrap().into_iter().find(|s| s.iid == 77).unwrap();
        db.set_reviewed(&ally.id, Some("abc123")).unwrap(); // a review finished at an older head
        launch_lookout(&db, &forge, &host, &project, 77, Some("x; rm -rf /"), &BARE).unwrap();
        let (_, cwd, cmd) = host.spawned.borrow()[1].clone();
        assert_eq!(Path::new(&cwd), dir.join("review/77"), "an ally's: berthed, not in the checkout");
        assert!(cmd.starts_with("FLEET_REVIEWED_HEAD=abc123 FLEET_SHIP=77 "), "no plain skill name: it never reaches the shell; a re-review knows what it last covered: {cmd}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lock_only_re_review_is_skipped_and_advances_reviewed() {
        let db = db();
        allied_ship(&db, 77, ShipState::Open);
        let ally = db.armada().unwrap().into_iter().find(|s| s.iid == 77).unwrap();
        db.set_reviewed(&ally.id, Some("abc123")).unwrap();
        let forge = FakeForge::new();
        *forge.snapshot.borrow_mut() = Some(forge_ship(77, "def456"));
        *forge.compare.borrow_mut() = Some(vec!["Cargo.lock".into()]);
        let host = FakeHost::new();

        launch_lookout(&db, &forge, &host, "/project", 77, None, &BARE).unwrap();

        assert!(host.spawned.borrow().is_empty(), "lock-only change since the last review: no lookout spawned");
        assert!(db.live().unwrap().iter().all(|s| s.kind != CrewKind::Lookout), "no lookout session opened");
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == 77).unwrap();
        assert_eq!(s.reviewed.as_deref(), Some("def456"), "reviewed advanced to the head, un-reviewed");
    }

    #[test]
    fn a_failed_health_check_holds_new_lookouts_while_the_rest_stand_down() {
        let db = db();
        allied_ship(&db, 77, ShipState::Open);
        let w = worker_in_review(&db, "PROJ-1", 7, Liveness::Quiet);
        let mut dead = lookout_cog();
        dead.liveness = Liveness::Dead;
        let sick = Levers { healthy: false, ..LIVE };
        assert_eq!(plan(&db, &[w.clone(), dead.clone()], true, &sick).unwrap(), vec![Action::StandDownLookout { session: 1 }]);
        assert_eq!(launched(plan(&db, &[w, dead], true, &LIVE).unwrap()), [77, 7], "healthy again: they launch");
    }

    #[test]
    fn a_lookout_stands_down_once_its_ship_merges() {
        let db = db();
        let id = allied_ship(&db, 77, ShipState::Merged);
        let cog = Cog { session: Session { ship: Some(id), ..lookout_cog().session }, ..lookout_cog() };
        assert_eq!(plan(&db, &[cog], true, &LIVE).unwrap(), vec![Action::StandDownLookout { session: 1 }]);
    }

    #[test]
    fn a_dead_lookout_stands_down() {
        let db = db();
        let mut cog = lookout_cog();
        cog.liveness = Liveness::Dead;
        assert_eq!(plan(&db, &[cog], true, &LIVE).unwrap(), vec![Action::StandDownLookout { session: 1 }]);
    }

    #[test]
    fn a_live_lookout_that_reported_reviewed_stands_down_and_the_next_ally_launches() {
        // `claude --agent` doesn't self-exit: the lookout's `reviewed` report, not a dead tmux, ends
        // its pass — and frees its seat for the next unreviewed ally in the same plan.
        let db = db();
        allied_ship(&db, 77, ShipState::Open);
        let id = SessionRepo::start(&db, &lookout_cog().session).unwrap().expect("session start");
        let cog = Cog { session: SessionRepo::get(&db, &id).unwrap().unwrap(), liveness: Liveness::Active };
        report(&db, &cog, CogState::Lookout(LookoutState::Escalated));
        assert!(plan(&db, std::slice::from_ref(&cog), true, &LIVE).unwrap().is_empty(), "an escalated lookout holds the slot");
        report(&db, &cog, CogState::Lookout(LookoutState::Reviewed));
        assert_eq!(
            plan(&db, &[cog], true, &LIVE).unwrap(),
            vec![Action::StandDownLookout { session: id.0 }, Action::LaunchLookout { iid: 77 }]
        );
    }

    /// What the forge says of ship `iid`, open at `head_sha`.
    fn forge_ship(iid: i64, head_sha: &str) -> ForgeShip {
        ForgeShip {
            iid,
            url: "u".into(),
            target: "master".into(),
            source: String::new(),
            pilot: "ally".into(),
            ticket: None,
            title: "T".into(),
            state: ShipState::Open,
            head_sha: head_sha.into(),
            has_conflicts: false,
            open_threads: 0,
            total_threads: 0,
            notes: 0,
            approvals: Approvals { current: 0, required: 0 },
            armed: false,
            on_merge_train: false,
            blocked_by: vec![],
            pipeline: None,
            merge_status: None,
        }
    }

    #[test]
    fn executes_launch_lookout_berths_at_the_fresh_head_marks_reviewed_and_strikes_at_stand_down() {
        let (dir, project, sha) = crate::git::fixture::checkout("tick", &[77]);
        let db = db();
        allied_ship(&db, 77, ShipState::Open);
        let forge = FakeForge::new();
        *forge.snapshot.borrow_mut() = Some(forge_ship(77, &sha));
        let host = FakeHost::new();
        assert_eq!(tick(&db, &FakeTracker::new(), &host, &forge, &[], &project, &LIVE).unwrap(), 1);

        // berthed: a detached clone of the fresh-polled head, beside the checkout, its cache shared, its git its own.
        let berth = dir.join("review/77");
        let git = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&berth).args(args).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&git(&["rev-parse", "HEAD"]).stdout).trim(), sha);
        assert!(!git(&["symbolic-ref", "-q", "HEAD"]).status.success(), "detached: no branch of ours");
        assert!(berth.join("target").is_symlink(), "the checkout's build cache, linked in");
        assert!(berth.join(".git").is_dir(), "a git of its own, not a worktree of the checkout's");
        let base = |dir: &Path| String::from_utf8_lossy(&std::process::Command::new("git").arg("-C").arg(dir).args(["rev-parse", "origin/master"]).output().unwrap().stdout).trim().to_string();
        assert_eq!(base(&berth), base(Path::new(&project)), "its base current");

        // a lookout launched there on the ship, with the allied iid injected.
        let live = db.live().unwrap();
        let lookout = live.iter().find(|s| s.kind == CrewKind::Lookout).expect("a lookout");
        assert!(lookout.ticket.is_none(), "keyed by its ship, not a ticket");
        assert!(lookout.ship.is_some(), "it reviews its ship");
        assert_eq!(Path::new(&lookout.worktree_path), berth);
        let (name, cwd, cmd) = host.spawned.borrow()[0].clone();
        assert_eq!((name.as_str(), Path::new(&cwd)), ("lookout-77", berth.as_path()), "no ticket: named by iid");
        assert!(cmd.starts_with("FLEET_SHIP=77 claude --session-id ") && cmd.contains(" --agent lookout"), "cmd was: {cmd}");
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == 77).unwrap();
        assert_eq!(s.reviewed.as_deref(), Some(sha.as_str()), "reviewed = the head it's berthed at");

        // stood down: the berth is struck, and the checkout lists no worktree of it.
        stand_down_lookout(&db, &host, &project, &lookout.id).unwrap();
        assert!(!berth.exists(), "struck");
        let list = std::process::Command::new("git").args(["-C", &project, "worktree", "list"]).output().unwrap();
        assert!(!String::from_utf8_lossy(&list.stdout).contains("review"), "pruned");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn executes_stand_down_lookout_ends_its_session() {
        let db = db();
        let id = SessionRepo::start(
            &db,
            &Session {
                id: SessionId(0),
                kind: CrewKind::Lookout,
                ticket: None,
                convoy: None,
                worktree_path: "/project".into(),
                tmux_session: "lookout".into(),
                harness_session_id: None,
                created_at: "t".into(),
                ended_at: None,
                anchored_at: None,
                ship: None,
            },
        )
        .unwrap()
        .expect("lookout session");
        let cog = Cog { session: SessionRepo::get(&db, &id).unwrap().unwrap(), liveness: Liveness::Dead };
        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        assert_eq!(tick(&db, &tracker, &host, &FakeForge::new(), &[cog], "/project", &LIVE).unwrap(), 1);
        assert!(db.live().unwrap().is_empty(), "the lookout session ended");
        assert!(host.killed.borrow().iter().any(|n| n == "lookout"));
    }

    // ── executor: reap ───────────────────────────────────────────────────────────────

    #[test]
    fn executes_reap_on_a_merged_ship_moves_to_done_reaps_the_sailor_and_retires_the_order() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        ticket(&db, "PROJ-2", TicketStatus::Todo, false, vec!["PROJ-1"]); // waits on PROJ-1
        order_wt(&db, "PROJ-1", true, Some("/wt")); // the fulfilled order to retire
        session(&db, CrewKind::Sailor, "PROJ-1", false); // live sailor
        ship(&db, 10, "PROJ-1", ShipState::Merged);

        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        assert_eq!(tick(&db, &tracker, &host, &FakeForge::new(), &[], "/project", &LIVE).unwrap(), 1);

        // merged ship on an In QA ticket → Jira driven to Done, and the ledger with it: what waits
        // on it is unblocked now, not at the next sync.
        assert_eq!(tracker.moves.borrow().as_slice(), &[("PROJ-1".to_string(), TicketStatus::Done)]);
        assert_eq!(status_of(&db, "PROJ-1"), Some(TicketStatus::Done), "the ledger moved with Jira");
        assert!(!has_open_blocker(&db, &TicketKey("PROJ-2".into())).unwrap(), "its dependent is unblocked");
        // the sailor was reaped: session ended, tmux killed.
        let sessions = SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap();
        assert!(sessions.iter().all(|s| s.ended_at.is_some()), "all sessions ended");
        assert_eq!(host.killed.borrow().as_slice(), &["sailor-PROJ-1".to_string()]);
        // the order (dispatch intent) was retired.
        assert!(OrderRepo::get(&db, &TicketKey("PROJ-1".into())).unwrap().is_none());
        // CDC SessionEnded(reason=reap).
        let ev = db.since(Seq(0)).unwrap();
        assert!(ev.iter().any(|e| e.kind == EventKind::SessionEnded && e.payload["reason"] == "reap"));
    }

    #[test]
    fn executes_reap_on_a_terminal_ticket_skips_jira_and_reaps_the_session() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Done, false, vec![]); // already terminal
        let c = live_cog(&db, CrewKind::Sailor, "PROJ-1", Liveness::Dead);

        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        assert_eq!(tick(&db, &tracker, &host, &FakeForge::new(), &[c], "/project", &LIVE).unwrap(), 1);

        // already Done → no Jira transition.
        assert!(tracker.moves.borrow().is_empty(), "no transition on an already-terminal ticket");
        // the live session was reaped anyway.
        let sessions = SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap();
        assert!(sessions.iter().all(|s| s.ended_at.is_some()));
        assert_eq!(host.killed.borrow().as_slice(), &["sailor-PROJ-1".to_string()]);
    }

    // ── executor: heal ───────────────────────────────────────────────────────────────

    #[test]
    fn executes_heal_relaunches_the_dead_session_in_place() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        let w = live_cog(&db, CrewKind::Worker, "PROJ-1", Liveness::Dead); // crashed: tmux gone

        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        assert_eq!(tick(&db, &tracker, &host, &FakeForge::new(), &[w], "/project", &LIVE).unwrap(), 1);

        // the tmux was relaunched in place (same session name, same worktree).
        assert_eq!(
            host.spawned.borrow().as_slice(),
            &[("worker-PROJ-1".to_string(), "/wt".to_string(), "FLEET_COG=worker FLEET_TICKET=PROJ-1 claude --agent worker".to_string())]
        );
        // the session row stays LIVE — the cog resumes from its status drop.
        let sessions = SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap();
        assert_eq!(sessions.len(), 1, "no new session row");
        assert!(sessions[0].ended_at.is_none(), "heal keeps the session live");
        // no Jira transition, nothing reaped.
        assert!(tracker.moves.borrow().is_empty());
        assert!(host.killed.borrow().is_empty());
    }

    // ── classify (fleetd's dispatch verdict, the absorbed classify.py) ───────────────

    #[test]
    fn classify_covers_clean_hold_blocked_stacked_and_off_frontier() {
        let db = db();
        let armada = |db: &SqliteLedger| db.armada().unwrap();

        // CLEAN — To Do, unblocked, not held.
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        let t1 = TicketRepo::get(&db, &TicketKey("PROJ-1".into())).unwrap().unwrap();
        assert_eq!(classify(&db, &t1, &armada(&db), true).unwrap(), Some(Classification::Clean));

        // HOLD — held takes precedence over the DAG.
        ticket(&db, "PROJ-2", TicketStatus::Todo, true, vec![]);
        let t2 = TicketRepo::get(&db, &TicketKey("PROJ-2".into())).unwrap().unwrap();
        assert_eq!(classify(&db, &t2, &armada(&db), true).unwrap(), Some(Classification::Hold));

        // None — past the frontier (not To Do).
        ticket(&db, "PROJ-3", TicketStatus::InProgress, false, vec![]);
        let t3 = TicketRepo::get(&db, &TicketKey("PROJ-3".into())).unwrap().unwrap();
        assert_eq!(classify(&db, &t3, &armada(&db), true).unwrap(), None);

        // BLOCKED — a non-terminal parent with NO ship to fork from.
        ticket(&db, "PROJ-10", TicketStatus::InProgress, false, vec![]); // parent, no ship
        ticket(&db, "PROJ-11", TicketStatus::Todo, false, vec!["PROJ-10"]);
        let t11 = TicketRepo::get(&db, &TicketKey("PROJ-11".into())).unwrap().unwrap();
        assert_eq!(classify(&db, &t11, &armada(&db), true).unwrap(), Some(Classification::Blocked));

        // Still BLOCKED — the parent has a branch, but its builder is still at work.
        ship(&db, 20, "PROJ-10", ShipState::Open);
        let t11 = TicketRepo::get(&db, &TicketKey("PROJ-11".into())).unwrap().unwrap();
        assert_eq!(classify(&db, &t11, &armada(&db), true).unwrap(), Some(Classification::Blocked));

        // STACKED — the single open parent is with its sailor (In QA, an open ship), one level deep.
        ticket(&db, "PROJ-10", TicketStatus::InQa, false, vec![]);
        assert_eq!(classify(&db, &t11, &armada(&db), true).unwrap(), Some(Classification::Stacked));
    }

    // ── blocks (keep our MRs' dependencies in step with the ticket graph) ─────────────

    #[test]
    fn blocks_wanted_for_our_child_on_its_blockers_open_ship() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]); // parent
        ticket(&db, "PROJ-2", TicketStatus::InProgress, false, vec!["PROJ-1"]); // child blocked_by parent
        order_wt(&db, "PROJ-2", true, Some("/wt")); // the child is OURS (dispatched); the blocker PROJ-1 need not be
        ship(&db, 101, "PROJ-1", ShipState::Open);
        ship(&db, 102, "PROJ-2", ShipState::Open);
        assert_eq!(wanted_blocks(&db).unwrap(), vec![(102, vec![101])]);
    }

    #[test]
    fn blocks_never_wanted_on_a_child_we_dont_own() {
        // An ally's MR (no order — we didn't dispatch it) is never given a dependency, even with a
        // blocked_by edge + both ships open. The fleet only sets a merge gate on an MR it owns.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        ticket(&db, "PROJ-2", TicketStatus::InProgress, false, vec!["PROJ-1"]); // allied child — NO order
        ship(&db, 101, "PROJ-1", ShipState::Open);
        ship(&db, 102, "PROJ-2", ShipState::Open);
        assert!(wanted_blocks(&db).unwrap().is_empty());
    }

    #[test]
    fn a_gated_child_with_no_blocker_left_is_still_tended() {
        // Its blocker's MR closed and the edge moved on: the forge still gates it, so it's listed
        // with no parent — sync_blocks then drops the dead dependency.
        let db = db();
        ticket(&db, "PROJ-2", TicketStatus::InProgress, false, vec![]);
        order_wt(&db, "PROJ-2", true, Some("/wt"));
        ship(&db, 102, "PROJ-2", ShipState::Open);
        assert!(wanted_blocks(&db).unwrap().is_empty(), "no edge, not gated → nothing to tend");
        let child = db.armada().unwrap().into_iter().find(|s| s.iid == 102).unwrap();
        let mut snap = ShipRepo::snapshot(&db, &child.id).unwrap().unwrap();
        snap.merge_status = Some("merge_request_blocked".into());
        db.sync_snapshot(&snap).unwrap();
        assert_eq!(wanted_blocks(&db).unwrap(), vec![(102, vec![])]);
    }

    #[test]
    fn blocks_skip_a_cycle_closing_edge() {
        let db = db();
        // Both tickets first (no edges), then the mutual edges — a 2-cycle can't be built with
        // inline blocked_by (each would reference the other before it exists → FK violation).
        ticket(&db, "PROJ-1", TicketStatus::InProgress, false, vec![]);
        ticket(&db, "PROJ-2", TicketStatus::InProgress, false, vec![]);
        TicketRepo::set_blocked_by(&db, &TicketKey("PROJ-1".into()), &[TicketKey("PROJ-2".into())]).unwrap();
        TicketRepo::set_blocked_by(&db, &TicketKey("PROJ-2".into()), &[TicketKey("PROJ-1".into())]).unwrap();
        order_wt(&db, "PROJ-1", true, Some("/wt")); // both ours, so the cycle guard is the only skip-reason tested
        order_wt(&db, "PROJ-2", true, Some("/wt"));
        ship(&db, 101, "PROJ-1", ShipState::Open);
        ship(&db, 102, "PROJ-2", ShipState::Open);
        assert_eq!(wanted_blocks(&db).unwrap(), vec![(101, vec![]), (102, vec![])], "a 2-cycle declares neither");
    }

    #[test]
    fn a_live_tick_tends_blocks_a_dry_run_doesnt() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        ticket(&db, "PROJ-2", TicketStatus::InProgress, false, vec!["PROJ-1"]);
        order_wt(&db, "PROJ-2", true, Some("/wt"));
        ship(&db, 101, "PROJ-1", ShipState::Open);
        ship(&db, 102, "PROJ-2", ShipState::Open);
        let (tracker, host, forge) = (FakeTracker::new(), FakeHost::new(), FakeForge::new());
        tick(&db, &tracker, &host, &forge, &[], "/project", &DRY).unwrap();
        assert!(forge.blocks.borrow().is_empty(), "a dry run touches no forge");
        tick(&db, &tracker, &host, &forge, &[], "/project", &LIVE).unwrap();
        assert_eq!(*forge.blocks.borrow(), vec![(102, vec![101])]);

        // Once the sync shows !101 declared, the forge isn't asked again.
        let child = db.armada().unwrap().into_iter().find(|s| s.iid == 102).unwrap();
        let mut snap = ShipRepo::snapshot(&db, &child.id).unwrap().unwrap();
        snap.blocked_by = vec![101];
        db.sync_snapshot(&snap).unwrap();
        tick(&db, &tracker, &host, &forge, &[], "/project", &LIVE).unwrap();
        assert_eq!(forge.blocks.borrow().len(), 1, "declared as wanted: no forge call");
    }

    fn target(db: &impl Ledger, iid: i64, target: &str) {
        let mut s = db.get_by_iid(iid).unwrap().unwrap();
        s.target = target.into();
        ShipRepo::upsert(db, &s).unwrap();
    }

    #[test]
    fn a_stacked_child_is_retargeted_once_its_parent_merges() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        ticket(&db, "PROJ-2", TicketStatus::InProgress, false, vec!["PROJ-1"]);
        order_wt(&db, "PROJ-2", true, Some("/wt"));
        ship(&db, 101, "PROJ-1", ShipState::Open);
        ship(&db, 102, "PROJ-2", ShipState::Open);
        target(&db, 102, "feature/PROJ-1");
        let (tracker, host, forge) = (FakeTracker::new(), FakeHost::new(), FakeForge::new());
        *forge.snapshot.borrow_mut() = Some(live(102, "PROJ-2", "feature/PROJ-1"));
        tick(&db, &tracker, &host, &forge, &[], "/project", &LIVE).unwrap();
        assert!(forge.retargets.borrow().is_empty(), "the parent is still open");

        merge(&db, 101);
        tick(&db, &tracker, &host, &forge, &[], "/project", &DRY).unwrap();
        assert!(forge.retargets.borrow().is_empty(), "a dry run touches no forge");
        tick(&db, &tracker, &host, &forge, &[], "/project", &LIVE).unwrap();
        assert_eq!(*forge.retargets.borrow(), vec![(102, "master".to_string())]);
        assert_eq!(db.get_by_iid(102).unwrap().unwrap().target, "master");
    }

    #[test]
    fn a_child_the_forge_already_moved_is_only_recorded() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Done, false, vec![]);
        ticket(&db, "PROJ-2", TicketStatus::InProgress, false, vec!["PROJ-1"]);
        order_wt(&db, "PROJ-2", true, Some("/wt"));
        ship(&db, 101, "PROJ-1", ShipState::Open);
        ship(&db, 102, "PROJ-2", ShipState::Open);
        target(&db, 102, "feature/PROJ-1");
        merge(&db, 101);
        let (tracker, host, forge) = (FakeTracker::new(), FakeHost::new(), FakeForge::new());
        *forge.snapshot.borrow_mut() = Some(live(102, "PROJ-2", "master"));
        tick(&db, &tracker, &host, &forge, &[], "/project", &LIVE).unwrap();
        assert!(forge.retargets.borrow().is_empty());
        assert_eq!(db.get_by_iid(102).unwrap().unwrap().target, "master");
    }

    #[test]
    fn a_child_of_a_branch_its_ticket_does_not_wait_on_stays_put() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Done, false, vec![]);
        ticket(&db, "PROJ-2", TicketStatus::InProgress, false, vec![]);
        order_wt(&db, "PROJ-2", true, Some("/wt"));
        ship(&db, 101, "PROJ-1", ShipState::Open);
        ship(&db, 102, "PROJ-2", ShipState::Open);
        target(&db, 102, "feature/PROJ-1");
        merge(&db, 101);
        let (tracker, host, forge) = (FakeTracker::new(), FakeHost::new(), FakeForge::new());
        *forge.snapshot.borrow_mut() = Some(live(102, "PROJ-2", "feature/PROJ-1"));
        tick(&db, &tracker, &host, &forge, &[], "/project", &LIVE).unwrap();
        assert!(forge.retargets.borrow().is_empty(), "a long-lived branch once merged is no stack");
    }

    fn merge(db: &impl Ledger, iid: i64) {
        let s = db.get_by_iid(iid).unwrap().unwrap();
        let mut snap = ShipRepo::snapshot(db, &s.id).unwrap().unwrap();
        snap.state = ShipState::Merged;
        db.sync_snapshot(&snap).unwrap();
        db.retire(&s.id, "t2").unwrap();
    }

    fn live(iid: i64, key: &str, target: &str) -> ForgeShip {
        ForgeShip {
            target: target.into(),
            source: format!("feature/{key}"),
            ticket: Some(TicketKey(key.into())),
            ..forge_ship(iid, "s")
        }
    }

    // ── stand-down (the cold-cog session close) ──────────────────────────────────────

    #[test]
    fn a_dead_sailor_stands_down_rather_than_heals() {
        // A cold sailor whose tmux is gone (finished its sweep, or crashed) is stood down —
        // its session ended — NOT healed in place. The sweep trigger re-launches on a change.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        let cogs = vec![dead_cog("PROJ-1", CrewKind::Sailor)];
        assert_eq!(
            plan(&db, &cogs, true, &LIVE).unwrap(),
            vec![Action::StandDown { ticket: "PROJ-1".into(), kind: "sailor".into() }]
        );
    }

    #[test]
    fn a_dead_anchored_sailor_is_left_alone() {
        // The operator anchored it: a hold, not a finish — never stand it down (weigh resumes it).
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        let mut cog = dead_cog("PROJ-1", CrewKind::Sailor);
        cog.session.anchored_at = Some("t1".into());
        assert!(plan(&db, &[cog], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn executes_stand_down_ends_the_sailor_session_and_kills_tmux() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        let s = live_cog(&db, CrewKind::Sailor, "PROJ-1", Liveness::Dead); // finished its sweep
        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        assert_eq!(tick(&db, &tracker, &host, &FakeForge::new(), &[s], "/project", &LIVE).unwrap(), 1);

        let sessions = SessionRepo::for_ticket(&db, &TicketKey("PROJ-1".into())).unwrap();
        assert!(sessions.iter().all(|s| s.ended_at.is_some()), "the sailor stood down");
        assert!(host.spawned.borrow().is_empty(), "stand-down never respawns (that's heal)");
        assert_eq!(host.killed.borrow().as_slice(), &["sailor-PROJ-1".to_string()]);
        assert!(tracker.moves.borrow().is_empty(), "stand-down touches no Jira");
        let ev = db.since(Seq(0)).unwrap();
        assert!(ev.iter().any(|e| e.kind == EventKind::SessionEnded && e.payload["reason"] == "stand_down"));
    }

    #[test]
    fn a_live_sailor_that_reported_sleeping_stands_down() {
        // Graceful cold-loop reap: a sailor that swept clean reports `sleeping` and idles —
        // still Active, because `claude --agent` doesn't self-exit. The report, not a dead
        // tmux, stands it down so the sweep trigger re-fires on the next change.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        let s = live_cog(&db, CrewKind::Sailor, "PROJ-1", Liveness::Active);
        report(&db, &s, CogState::Sailor(SailorState::Sleeping));
        assert_eq!(
            plan(&db, &[s], true, &LIVE).unwrap(),
            vec![Action::StandDown { ticket: "PROJ-1".into(), kind: "sailor".into() }]
        );
    }

    #[test]
    fn a_live_sailor_mid_sweep_is_left_running() {
        // Only the `sleeping` terminal report reaps a LIVE cog — a sailor still working (no report
        // yet, Active) is left to finish.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        let s = live_cog(&db, CrewKind::Sailor, "PROJ-1", Liveness::Active);
        assert!(plan(&db, &[s], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn a_sleeping_but_anchored_sailor_is_left_alone() {
        // Operator anchor outranks the sleeping reap — a hold is a hold (weigh resumes it).
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        let mut s = live_cog(&db, CrewKind::Sailor, "PROJ-1", Liveness::Active);
        report(&db, &s, CogState::Sailor(SailorState::Sleeping));
        s.session.anchored_at = Some("t1".into());
        assert!(plan(&db, &[s], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn reaps_a_merged_ship_with_no_live_session_while_the_order_stands() {
        // Cold model: the sailor stood down (no live session) before the MR merged. The open
        // order is the "not yet reaped" marker → reap still drives Jira Done + retires it.
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt"));
        ship(&db, 10, "PROJ-1", ShipState::Merged);
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), vec![Action::Reap { ticket: "PROJ-1".into() }]);
    }

    // ── parent roll-up (converge rollup_parent) ─────────────────────────────────────

    #[test]
    fn reap_rolls_up_the_parent_when_all_subtasks_are_terminal() {
        let db = db();
        ticket(&db, "PROJ-100", TicketStatus::InProgress, false, vec![]); // the parent, on the board too
        ticket(&db, "PROJ-101", TicketStatus::InQa, false, vec![]); // the sub-task being reaped
        let tracker = FakeTracker::new();
        *tracker.parent.borrow_mut() = Some(TicketKey("PROJ-100".into()));
        *tracker.subtasks.borrow_mut() = vec![TicketStatus::Done, TicketStatus::Done]; // all terminal
        let host = FakeHost::new();

        reap(&db, &tracker, &host, "/project", "PROJ-101").unwrap();

        let moves = tracker.moves.borrow();
        assert!(moves.contains(&("PROJ-101".to_string(), TicketStatus::Done)), "sub-task closed");
        assert!(moves.contains(&("PROJ-100".to_string(), TicketStatus::Done)), "parent rolled up");
        assert_eq!(status_of(&db, "PROJ-100"), Some(TicketStatus::Done), "the ledger moved with Jira");
    }

    #[test]
    fn reap_never_closes_a_standing_convoys_epic() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, true, "t1").unwrap();
        ticket(&db, "PROJ-101", TicketStatus::InQa, false, vec![]);
        let tracker = FakeTracker::new();
        *tracker.parent.borrow_mut() = Some(TicketKey("PROJ-100".into()));
        *tracker.subtasks.borrow_mut() = vec![TicketStatus::Done];
        reap(&db, &tracker, &FakeHost::new(), "/project", "PROJ-101").unwrap();
        assert!(!tracker.moves.borrow().iter().any(|(k, _)| k == "PROJ-100"), "its last ticket landed: it stands");
    }

    #[test]
    fn reap_leaves_the_parent_open_while_a_sibling_is_unfinished() {
        let db = db();
        ticket(&db, "PROJ-101", TicketStatus::InQa, false, vec![]);
        let tracker = FakeTracker::new();
        *tracker.parent.borrow_mut() = Some(TicketKey("PROJ-100".into()));
        *tracker.subtasks.borrow_mut() = vec![TicketStatus::Done, TicketStatus::InProgress]; // one still going
        let host = FakeHost::new();

        reap(&db, &tracker, &host, "/project", "PROJ-101").unwrap();

        assert!(
            !tracker.moves.borrow().iter().any(|(k, _)| k == "PROJ-100"),
            "parent untouched until every sub-task is terminal"
        );
    }

    // ── captain (the cold-looped reconcile_foremen port) ────────────────────────────

    #[test]
    fn launches_a_captain_on_a_convoy_never_commanded() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::Done); // delivered: a pass would close it
        assert_eq!(
            plan(&db, &[], true, &Levers { policy: LinePolicy { captain_sleep_secs: 900, ..LIVE.policy }, ..LIVE }).unwrap(),
            vec![Action::LaunchCaptain { convoy: "PROJ-100".into() }]
        );
    }

    #[test]
    fn no_captain_for_a_convoy_with_no_work() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::InProgress); // in flight: nothing to dispatch, close or inspect
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty(), "a rested convoy with no work gets no captain");
    }

    #[test]
    fn a_confirmed_case_in_a_delegated_convoy_is_urgent_work() {
        let db = db();
        let convoy = ConvoyKey("PROJ-100".into());
        db.open(&convoy, None, false, "t1").unwrap();
        db.set_delegation(&convoy, true, "t2").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::InProgress);
        let w = live_cog(&db, CrewKind::Worker, "PROJ-1", Liveness::Active);
        let at = "2026-01-01T00:00:00Z".to_string();
        ReportRepo::record(&db, &Report { session: w.session.id.clone(), state: CogState::Worker(WorkerState::Escalated), last_action: None, reported_at: at.clone() }).unwrap();
        let case = db.open_case(&w.session.id).unwrap().map(|c| c.id);
        InspectionRepo::inspect(&db, &Inspection { session: w.session.id.clone(), case, reported_at: at.clone(), verdict: Verdict::Confirm, body: "v".into(), inspected_at: at }).unwrap();
        let rest = Levers { policy: LinePolicy { captain_sleep_secs: 900, ..LIVE.policy }, ..LIVE };
        assert_eq!(
            plan(&db, &[w], true, &rest).unwrap(),
            vec![Action::LaunchCaptain { convoy: "PROJ-100".into() }],
            "a delegated convoy's confirmed case is the captain's to settle — rest or not"
        );
    }

    #[test]
    fn a_standing_convoy_wakes_a_captain_only_while_it_holds_an_open_ticket() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, true, "t1").unwrap();
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty(), "empty: no one to wake");
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::Done);
        convoy_ticket(&db, "PROJ-2", "PROJ-100", TicketStatus::Cancelled);
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty(), "all delivered: still no one");
        convoy_ticket(&db, "PROJ-3", "PROJ-100", TicketStatus::Todo);
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), vec![Action::LaunchCaptain { convoy: "PROJ-100".into() }], "a ticket joined");
    }

    #[test]
    fn a_convoy_rests_captain_sleep_secs_after_its_last_captain_finished() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::Done); // close work, so rest is the only gate
        let id = SessionRepo::start(&db, &captain_cog("PROJ-100").session).unwrap().expect("session start");
        SessionRepo::end(&db, &id, &now_rfc3339()).unwrap();
        assert!(plan(&db, &[], true, &Levers { policy: LinePolicy { captain_sleep_secs: 900, ..LIVE.policy }, ..LIVE }).unwrap().is_empty(), "finished just now: resting");
        let launch = vec![Action::LaunchCaptain { convoy: "PROJ-100".into() }];
        assert_eq!(plan(&db, &[], true, &LIVE).unwrap(), launch, "rested");
        let id = SessionRepo::start(&db, &captain_cog("PROJ-100").session).unwrap().expect("session start");
        SessionRepo::end(&db, &id, "2000-01-01T00:00:00Z").unwrap();
        assert!(plan(&db, &[], true, &Levers { policy: LinePolicy { captain_sleep_secs: 900, ..LIVE.policy }, ..LIVE }).unwrap().is_empty(), "the latest finish counts");
    }

    fn amendment(from: &str, ticket: &str, at: &str) -> domain::Amendment {
        domain::Amendment {
            id: domain::AmendmentId(0),
            from_ticket: TicketKey(from.into()),
            ticket: TicketKey(ticket.into()),
            edit: "add AC4".into(),
            threads: vec!["d1".into()],
            base: String::new(),
            created_at: at.into(),
            referred: None,
            ended_at: None,
            outcome: None,
            reason: None,
        }
    }

    #[test]
    fn a_new_amendment_from_the_convoy_cuts_its_rest_short_until_referred() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::InQa);
        ticket(&db, "PROJ-2", TicketStatus::Todo, false, vec![]);
        let rest = Levers { policy: LinePolicy { captain_sleep_secs: 900, ..LIVE.policy }, ..LIVE };
        let id = SessionRepo::start(&db, &captain_cog("PROJ-100").session).unwrap().expect("session start");
        SessionRepo::end(&db, &id, &now_rfc3339()).unwrap();
        assert_eq!(plan(&db, &[], true, &rest).unwrap(), vec![], "resting");
        let (asked, _) = db.file(&amendment("PROJ-1", "PROJ-2", &now_rfc3339())).unwrap();
        assert_eq!(plan(&db, &[], true, &rest).unwrap(), vec![Action::LaunchCaptain { convoy: "PROJ-100".into() }]);
        db.refer(&asked, "touches security").unwrap();
        assert!(plan(&db, &[], true, &rest).unwrap().is_empty(), "referred: the operator's, not the captain's");
    }

    #[test]
    fn a_settled_amendment_wakes_the_sailor_and_a_new_ask_does_not() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        ticket(&db, "PROJ-2", TicketStatus::Todo, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == 10).unwrap();
        let snap = ShipRepo::snapshot(&db, &s.id).unwrap().unwrap();
        db.set_swept(&s.id, Some(&ship_fingerprint(&snap, false, 0))).unwrap();
        let levers = Levers { policy: LinePolicy { review_settle_secs: 0, ..LIVE.policy }, ..LIVE };
        let (asked, _) = db.file(&amendment("PROJ-1", "PROJ-2", "t1")).unwrap();
        assert!(plan(&db, &[], true, &levers).unwrap().is_empty(), "its own ask, filed mid-sweep, wakes no one");
        db.settle_amendment(&asked, domain::AmendmentOutcome::Applied, "AC4 added", "t2").unwrap();
        assert_eq!(plan(&db, &[], true, &levers).unwrap(), vec![Action::LaunchSailor { ticket: "PROJ-1".into() }]);
    }

    #[test]
    fn a_ruling_with_no_cog_on_its_ticket_brings_a_sailor_that_reads_it() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        order_wt(&db, "PROJ-1", true, Some("/wt/PROJ-1"));
        ship(&db, 10, "PROJ-1", ShipState::Open);
        let key = TicketKey("PROJ-1".into());
        let s = db.armada().unwrap().into_iter().find(|s| s.iid == 10).unwrap();
        let snap = ShipRepo::snapshot(&db, &s.id).unwrap().unwrap();
        db.set_swept(&s.id, Some(&ship_fingerprint(&snap, false, 0))).unwrap();
        let levers = Levers { policy: LinePolicy { review_settle_secs: 0, ..LIVE.policy }, ..LIVE };
        assert!(plan(&db, &[], true, &levers).unwrap().is_empty(), "nothing changed");

        let case = db.rule_alone(&key, &Ruling { question: "q".into(), answer: "a".into(), ruled_at: now_rfc3339(), by: domain::Ruler::Operator }).unwrap();
        assert_eq!(db.unheard_ruling(&key).unwrap(), Some(case.clone()));
        assert_eq!(plan(&db, &[], true, &levers).unwrap(), vec![Action::LaunchSailor { ticket: "PROJ-1".into() }], "unheard: a sweep");

        let (forge, host) = (FakeForge::new(), FakeHost::new());
        *forge.snapshot.borrow_mut() = Some(ForgeShip {
            iid: 10,
            url: "u".into(),
            target: "master".into(),
            source: String::new(),
            pilot: "me".into(),
            ticket: Some(key.clone()),
            title: "T".into(),
            state: ShipState::Open,
            head_sha: snap.head_sha.clone(),
            has_conflicts: false,
            open_threads: 0,
            total_threads: 0,
            notes: 0,
            approvals: Approvals { current: 0, required: 0 },
            armed: false,
            on_merge_train: false,
            blocked_by: vec![],
            pipeline: None,
            merge_status: None,
        });
        launch_sailor(&db, &forge, &host, "PROJ-1", None, &BARE).unwrap();
        let cmd = host.spawned.borrow()[0].2.clone();
        assert!(cmd.contains(&format!("fleetc escalations --case {}", case.0)), "its first prompt names the case: {cmd}");
        assert_eq!(db.unheard_ruling(&key).unwrap(), None, "heard by the sailor it brought");
    }

    #[test]
    fn a_ruling_sent_to_a_live_cog_is_heard() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::InQa, false, vec![]);
        let key = TicketKey("PROJ-1".into());
        session(&db, CrewKind::Worker, "PROJ-1", false);
        db.rule_alone(&key, &Ruling { question: "q".into(), answer: "a".into(), ruled_at: "u".into(), by: domain::Ruler::Operator }).unwrap();
        assert_eq!(db.unheard_ruling(&key).unwrap(), None, "its worker had it");
    }

    #[test]
    fn a_new_escalation_cuts_the_convoys_rest_short() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::InProgress);
        let pass = |launched: &str, finished: &str| {
            let captain = Session { created_at: launched.into(), ..captain_cog("PROJ-100").session };
            let id = SessionRepo::start(&db, &captain).unwrap().expect("session start");
            SessionRepo::end(&db, &id, finished).unwrap();
        };
        session(&db, CrewKind::Worker, "PROJ-1", false);
        let worker = SessionRepo::live(&db).unwrap().into_iter().find(|s| s.kind == CrewKind::Worker).unwrap();
        let escalate = |question: &str, at: &str| {
            let state = CogState::Worker(WorkerState::Escalated);
            let r = Report { session: worker.id.clone(), state, last_action: Some(question.into()), reported_at: at.into() };
            ReportRepo::record(&db, &r).unwrap();
        };
        let launch = vec![Action::LaunchCaptain { convoy: "PROJ-100".into() }];
        escalate("X?", "2000-01-01T00:00:00Z");
        pass("2000-01-01T00:01:00Z", &now_rfc3339());
        assert!(plan(&db, &[], true, &Levers { policy: LinePolicy { captain_sleep_secs: 900, ..LIVE.policy }, ..LIVE }).unwrap().is_empty(), "escalated before the last pass: it rests");
        escalate("relaunched; still X?", &now_rfc3339());
        assert!(plan(&db, &[], true, &Levers { policy: LinePolicy { captain_sleep_secs: 900, ..LIVE.policy }, ..LIVE }).unwrap().is_empty(), "a re-report of a case awaiting its answer (a restart's) wakes no one");
        let state = CogState::Worker(WorkerState::Implementing);
        ReportRepo::record(&db, &Report { session: worker.id.clone(), state, last_action: None, reported_at: now_rfc3339() }).unwrap();
        escalate("Y?", &now_rfc3339());
        assert_eq!(plan(&db, &[], true, &Levers { policy: LinePolicy { captain_sleep_secs: 900, ..LIVE.policy }, ..LIVE }).unwrap(), launch, "a new case since: a pass is due");
    }

    #[test]
    fn a_case_raised_mid_pass_is_still_new_once_that_pass_finishes() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::InQa);
        let sailor = live_cog(&db, CrewKind::Sailor, "PROJ-1", Liveness::Active);
        let state = CogState::Sailor(SailorState::Escalated);
        ReportRepo::record(&db, &Report { session: sailor.session.id.clone(), state, last_action: Some("X?".into()), reported_at: "2000-01-01T00:01:00Z".into() }).unwrap();
        let captain = Session { created_at: "2000-01-01T00:00:00Z".into(), ..captain_cog("PROJ-100").session };
        let id = SessionRepo::start(&db, &captain).unwrap().expect("session start");
        SessionRepo::end(&db, &id, &now_rfc3339()).unwrap();
        let rest = Levers { policy: LinePolicy { captain_sleep_secs: 900, ..LIVE.policy }, ..LIVE };
        assert_eq!(
            plan(&db, &[sailor], true, &rest).unwrap(),
            vec![Action::LaunchCaptain { convoy: "PROJ-100".into() }],
            "the pass read the convoy before the case: a new captain inspects it"
        );
    }

    #[test]
    fn no_captain_launch_for_an_anchored_convoy() {
        // The operator anchored the convoy (its hold lives on the convoy row) → no captain relaunch.
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        ConvoyRepo::anchor(&db, &ConvoyKey("PROJ-100".into()), "t2").unwrap();
        assert!(plan(&db, &[], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn no_launch_when_a_captain_already_commands_the_convoy() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::Todo); // work waiting
        // an alive captain already holds the convoy → no second launch.
        assert!(plan(&db, &[captain_cog("PROJ-100")], true, &LIVE).unwrap().is_empty());
    }

    #[test]
    fn stands_down_a_captain_whose_convoy_is_no_longer_active() {
        let db = db();
        // convoy never active (closed/gone) + a live captain → stand it down.
        assert_eq!(
            plan(&db, &[captain_cog("PROJ-100")], true, &LIVE).unwrap(),
            vec![Action::StandDownCaptain { convoy: "PROJ-100".into() }]
        );
    }

    #[test]
    fn a_captain_that_reported_done_stands_down_and_its_convoy_rests() {
        // `claude --agent` doesn't self-exit: the captain's `done` report, not a dead tmux, ends its
        // pass. Its finish starts the rest, so no relaunch in the same plan.
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        let id = SessionRepo::start(&db, &captain_cog("PROJ-100").session).unwrap().expect("session start");
        let cog = Cog { session: SessionRepo::get(&db, &id).unwrap().unwrap(), liveness: Liveness::Active };
        assert!(plan(&db, std::slice::from_ref(&cog), true, &LIVE).unwrap().is_empty(), "mid-pass, it holds the slot");
        report(&db, &cog, CogState::Captain(CaptainState::Done));
        assert_eq!(plan(&db, &[cog], true, &LIVE).unwrap(), vec![Action::StandDownCaptain { convoy: "PROJ-100".into() }]);
    }

    #[test]
    fn an_escalated_captain_holds_its_convoy_for_the_operator() {
        // Escalated isn't done: it waits in its pane, neither stood down nor doubled by a relaunch.
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        let id = SessionRepo::start(&db, &captain_cog("PROJ-100").session).unwrap().expect("session start");
        let cog = Cog { session: SessionRepo::get(&db, &id).unwrap().unwrap(), liveness: Liveness::Active };
        report(&db, &cog, CogState::Captain(CaptainState::Escalated));
        assert!(plan(&db, &[cog], true, &LIVE).unwrap().is_empty());
    }

    // ── boatswain ───────────────────────────────────────────────────────────────────

    fn judged(db: &impl Ledger, key: &str, verdict: Verdict, at: &str) -> Cog {
        ticket(db, key, TicketStatus::InProgress, false, vec![]);
        let w = live_cog(db, CrewKind::Worker, key, Liveness::Active);
        let reported_at = "2026-01-01T00:00:00Z".to_string();
        let state = CogState::Worker(WorkerState::Escalated);
        ReportRepo::record(db, &Report { session: w.session.id.clone(), state, last_action: None, reported_at: reported_at.clone() })
            .unwrap();
        let body = "the verdict".into();
        let case = db.open_case(&w.session.id).unwrap().map(|c| c.id);
        InspectionRepo::inspect(db, &Inspection { session: w.session.id.clone(), case, reported_at, verdict, body, inspected_at: at.into() })
            .unwrap();
        w
    }

    fn boatswain(db: &impl Ledger, key: &str, at: &str, liveness: Liveness) -> Cog {
        let session = Session {
            id: SessionId(0),
            kind: CrewKind::Boatswain,
            ticket: Some(TicketKey(key.into())),
            convoy: None,
            worktree_path: "/project".into(),
            tmux_session: format!("boatswain-{key}"),
            harness_session_id: None,
            created_at: at.into(),
            ended_at: None,
            anchored_at: None,
            ship: None,
        };
        let id = SessionRepo::start(db, &session).unwrap().expect("session start");
        Cog { session: SessionRepo::get(db, &id).unwrap().unwrap(), liveness }
    }

    fn convened(actions: Vec<Action>) -> Vec<String> {
        actions.into_iter().filter_map(|a| if let Action::LaunchBoatswain { ticket } = a { Some(ticket) } else { None }).collect()
    }

    fn not_ready(db: &impl Ledger, key: &str, at: &str) {
        let k = TicketKey(key.into());
        let why = "AC-GAP: AC2 doesn't say what 'done' is";
        TicketRepo::set_held(db, &k, true, Some(why), at).unwrap();
        db.append(at, EventKind::TicketNotReady, EntityKind::Ticket, key, &serde_json::json!({ "reason": why })).unwrap();
    }

    #[test]
    fn a_critical_path_ticket_takes_the_free_boatswain_seat_ahead_of_an_older_one_off_it() {
        let db = db();
        let c = ConvoyKey("PROJ-100".into());
        db.open(&c, None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::Todo);
        convoy_ticket(&db, "PROJ-2", "PROJ-100", TicketStatus::Todo);
        ConvoyRepo::set_goal(&db, &c, &TicketKey("PROJ-2".into()), "t1").unwrap();
        not_ready(&db, "PROJ-1", "2026-01-01T00:01:00Z");
        not_ready(&db, "PROJ-2", "2026-01-01T00:02:00Z");
        let one_seat = Levers { policy: LinePolicy { boatswains: 1, ..LIVE.policy }, ..LIVE };
        assert_eq!(convened(plan(&db, &[], true, &one_seat).unwrap()), ["PROJ-2"], "the goal's path first, though held later");
        let both = Levers { policy: LinePolicy { boatswains: 2, ..LIVE.policy }, ..LIVE };
        assert_eq!(convened(plan(&db, &[], true, &both).unwrap()), ["PROJ-2", "PROJ-1"], "then the rest, oldest first");
    }

    #[test]
    fn a_captains_not_ready_hold_convenes_a_boatswain_to_groom_it_until_it_is_weighed() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        let levers = Levers { policy: LinePolicy { boatswains: 3, ..LIVE.policy }, ..LIVE };
        assert!(convened(plan(&db, &[], true, &levers).unwrap()).is_empty(), "not held");
        TicketRepo::set_held(&db, &TicketKey("PROJ-1".into()), true, Some("the operator's"), "2026-01-01T00:00:00Z").unwrap();
        assert!(convened(plan(&db, &[], true, &levers).unwrap()).is_empty(), "a hold that isn't a not-Ready verdict");
        TicketRepo::set_held(&db, &TicketKey("PROJ-1".into()), false, None, "2026-01-01T00:00:30Z").unwrap();

        not_ready(&db, "PROJ-1", "2026-01-01T00:01:00Z");
        assert_eq!(convened(plan(&db, &[], true, &levers).unwrap()), ["PROJ-1"]);
        let b = boatswain(&db, "PROJ-1", "2026-01-01T00:02:00Z", Liveness::Active);
        let cogs = [b.clone()];
        let actions = plan(&db, &cogs, true, &levers).unwrap();
        assert!(convened(actions.clone()).is_empty() && !actions.iter().any(|x| matches!(x, Action::StandDown { .. })), "it sits until the weigh");
        TicketRepo::set_held(&db, &TicketKey("PROJ-1".into()), false, None, "2026-01-01T00:03:00Z").unwrap();
        assert_eq!(
            plan(&db, &cogs, true, &levers).unwrap(),
            [Action::StandDown { ticket: "PROJ-1".into(), kind: "boatswain".into() }],
            "weighed: its work is done"
        );

        groomed(&db, &b, "2026-01-01T00:03:30Z");
        SessionRepo::end(&db, &b.session.id, "2026-01-01T00:04:00Z").unwrap();
        not_ready(&db, "PROJ-1", "2999-01-01T00:05:00Z");
        assert_eq!(convened(plan(&db, &[], true, &levers).unwrap()), ["PROJ-1"], "the second hold: a second round");
        let b = boatswain(&db, "PROJ-1", "2999-01-01T00:05:30Z", Liveness::Active);
        groomed(&db, &b, "2999-01-01T00:05:40Z");
        SessionRepo::end(&db, &b.session.id, "2999-01-01T00:05:50Z").unwrap();
        TicketRepo::set_held(&db, &TicketKey("PROJ-1".into()), false, None, "2999-01-01T00:06:00Z").unwrap();
        not_ready(&db, "PROJ-1", "2999-01-01T00:07:00Z");
        assert!(convened(plan(&db, &[], true, &levers).unwrap()).is_empty(), "past GROOM_ROUNDS: the operator's");
    }

    fn groomed(db: &impl Ledger, b: &Cog, at: &str) {
        let state = CogState::Boatswain(domain::BoatswainState::Done);
        ReportRepo::record(db, &Report { session: b.session.id.clone(), state, last_action: Some("weighed".into()), reported_at: at.into() }).unwrap();
    }

    #[test]
    fn an_anchored_convoy_convenes_no_boatswain_and_stands_its_seated_one_down() {
        let db = db();
        let c = ConvoyKey("PROJ-100".into());
        db.open(&c, None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::Todo);
        convoy_ticket(&db, "PROJ-2", "PROJ-100", TicketStatus::Todo);
        not_ready(&db, "PROJ-1", "2026-01-01T00:01:00Z");
        not_ready(&db, "PROJ-2", "2026-01-01T00:01:00Z");
        let levers = Levers { policy: LinePolicy { boatswains: 3, ..LIVE.policy }, ..LIVE };
        let seated = [boatswain(&db, "PROJ-1", "2026-01-01T00:02:00Z", Liveness::Active)];
        assert_eq!(convened(plan(&db, &seated, true, &levers).unwrap()), ["PROJ-2"], "under way: groomed");
        ConvoyRepo::anchor(&db, &c, "2026-01-01T00:03:00Z").unwrap();
        assert_eq!(
            plan(&db, &seated, true, &levers).unwrap(),
            [Action::StandDown { ticket: "PROJ-1".into(), kind: "boatswain".into() }],
            "anchored: its seat freed, nothing convened"
        );
    }

    #[test]
    fn holds_waiting_on_a_seat_spend_no_groom_round() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        let levers = Levers { policy: LinePolicy { boatswains: 3, ..LIVE.policy }, ..LIVE };
        for at in ["2026-01-01T00:01:00Z", "2026-01-01T00:02:00Z", "2026-01-01T00:03:00Z", "2026-01-01T00:04:00Z"] {
            not_ready(&db, "PROJ-1", at);
        }
        assert_eq!(convened(plan(&db, &[], true, &levers).unwrap()), ["PROJ-1"], "four holds, no boatswain yet: still its first round");
        let b = boatswain(&db, "PROJ-1", "2026-01-01T00:05:00Z", Liveness::Active);
        SessionRepo::end(&db, &b.session.id, "2026-01-01T00:06:00Z").unwrap();
        assert_eq!(convened(plan(&db, &[], true, &levers).unwrap()), ["PROJ-1"], "a boatswain sunk without done spent no round");
    }

    #[test]
    fn a_dead_boatswain_stands_down() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        not_ready(&db, "PROJ-1", "2026-01-01T00:01:00Z");
        let b = boatswain(&db, "PROJ-1", "2026-01-01T00:02:00Z", Liveness::Dead);
        assert_eq!(
            plan(&db, &[b], true, &Levers { policy: LinePolicy { boatswains: 3, ..LIVE.policy }, ..LIVE }).unwrap(),
            [Action::StandDown { ticket: "PROJ-1".into(), kind: "boatswain".into() }]
        );
    }

    #[test]
    fn a_boatswain_that_reports_done_stands_down_and_leaves_its_hold_to_the_navigator() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        not_ready(&db, "PROJ-1", "2026-01-01T00:01:00Z");
        let b = boatswain(&db, "PROJ-1", "2026-01-01T00:02:00Z", Liveness::Active);
        let state = CogState::Boatswain(domain::BoatswainState::Done);
        ReportRepo::record(&db, &Report { session: b.session.id.clone(), state, last_action: Some("left held: the brief drops the AC proving the goal".into()), reported_at: "2026-01-01T00:03:00Z".into() }).unwrap();
        let levers = Levers { policy: LinePolicy { boatswains: 3, ..LIVE.policy }, ..LIVE };
        assert_eq!(plan(&db, std::slice::from_ref(&b), true, &levers).unwrap(), [Action::StandDown { ticket: "PROJ-1".into(), kind: "boatswain".into() }], "done, though still held");
        SessionRepo::end(&db, &b.session.id, "2026-01-01T00:04:00Z").unwrap();
        assert!(convened(plan(&db, &[], true, &levers).unwrap()).is_empty(), "its hold is groomed: never convened again on it");
    }

    #[test]
    fn a_boatswain_sunk_without_done_leaves_its_ticket_due_again() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        not_ready(&db, "PROJ-1", "2026-01-01T00:01:00Z");
        let b = boatswain(&db, "PROJ-1", "2026-01-01T00:02:00Z", Liveness::Active);
        let state = CogState::Boatswain(domain::BoatswainState::Escalated);
        ReportRepo::record(&db, &Report { session: b.session.id.clone(), state, last_action: None, reported_at: "2026-01-01T00:03:00Z".into() }).unwrap();
        SessionRepo::end(&db, &b.session.id, "2026-01-01T00:04:00Z").unwrap();
        assert_eq!(convened(plan(&db, &[], true, &Levers { policy: LinePolicy { boatswains: 3, ..LIVE.policy }, ..LIVE }).unwrap()), ["PROJ-1"], "groomed fresh");
    }

    #[test]
    fn a_closed_ticket_gets_no_boatswain_and_stands_its_boatswain_down() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Cancelled, false, vec![]);
        ticket(&db, "PROJ-2", TicketStatus::Todo, false, vec![]);
        ticket(&db, "PROJ-3", TicketStatus::InProgress, false, vec![]);
        for key in ["PROJ-1", "PROJ-2", "PROJ-3"] {
            not_ready(&db, key, "2026-01-01T00:01:00Z");
        }
        let levers = Levers { policy: LinePolicy { boatswains: 3, ..LIVE.policy }, ..LIVE };
        assert_eq!(convened(plan(&db, &[], true, &levers).unwrap()), ["PROJ-2"], "a cancelled ticket isn't groomed, nor one under an MR");
        let b = boatswain(&db, "PROJ-1", "2026-01-01T00:02:00Z", Liveness::Active);
        let down = plan(&db, &[b], true, &levers).unwrap();
        assert!(down.contains(&Action::StandDown { ticket: "PROJ-1".into(), kind: "boatswain".into() }), "{down:?}");
    }

    #[test]
    fn an_admiral_left_from_before_is_never_healed_only_stood_down_once_dead() {
        let db = db();
        let w = judged(&db, "PROJ-1", Verdict::Confirm, "2026-01-01T00:01:00Z");
        let session = Session { kind: CrewKind::Admiral, tmux_session: "admiral-PROJ-1".into(), ..w.session.clone() };
        let id = SessionRepo::start(&db, &Session { id: SessionId(0), ..session }).unwrap().unwrap();
        let state = CogState::Admiral(domain::AdmiralState::Escalated);
        ReportRepo::record(&db, &Report { session: id.clone(), state, last_action: None, reported_at: "2026-01-01T00:02:00Z".into() }).unwrap();
        let admiral = |liveness| Cog { session: SessionRepo::get(&db, &id).unwrap().unwrap(), liveness };
        assert!(plan(&db, &[w.clone(), admiral(Liveness::Active)], true, &LIVE).unwrap().is_empty(), "the operator's while it lives");
        assert_eq!(
            plan(&db, &[w, admiral(Liveness::Dead)], true, &LIVE).unwrap(),
            [Action::StandDown { ticket: "PROJ-1".into(), kind: "admiral".into() }],
            "dead: stood down, never healed"
        );
    }

    #[test]
    fn a_confirmed_escalation_convenes_no_one() {
        let db = db();
        let cogs = [judged(&db, "PROJ-1", Verdict::Confirm, "2026-01-01T00:01:00Z")];
        assert!(convened(plan(&db, &cogs, true, &Levers { policy: LinePolicy { boatswains: 3, ..LIVE.policy }, ..LIVE }).unwrap()).is_empty(), "its captain rules it, or the operator");
    }

    #[test]
    fn the_boatswains_lever_seats_the_oldest_holds_first() {
        let db = db();
        for (key, at) in [("PROJ-1", "2026-01-01T00:03:00Z"), ("PROJ-2", "2026-01-01T00:01:00Z"), ("PROJ-3", "2026-01-01T00:02:00Z")] {
            ticket(&db, key, TicketStatus::Todo, false, vec![]);
            not_ready(&db, key, at);
        }
        assert_eq!(convened(plan(&db, &[], true, &Levers { policy: LinePolicy { boatswains: 2, ..LIVE.policy }, ..LIVE }).unwrap()), ["PROJ-2", "PROJ-3"]);
        assert_eq!(convened(plan(&db, &[], true, &Levers { policy: LinePolicy { boatswains: -1, ..LIVE.policy }, ..LIVE }).unwrap()).len(), 3, "-1: no cap");
        assert!(convened(plan(&db, &[], true, &LIVE).unwrap()).is_empty(), "0: none");
        let seated = [boatswain(&db, "PROJ-2", "2026-01-01T00:04:00Z", Liveness::Active)];
        assert_eq!(convened(plan(&db, &seated, true, &Levers { policy: LinePolicy { boatswains: 2, ..LIVE.policy }, ..LIVE }).unwrap()), ["PROJ-3"], "a seated boatswain takes a seat");
    }

    #[test]
    fn launch_boatswain_convenes_it_in_the_project_with_its_order_the_projects_skills_and_no_cog_env() {
        let db = db();
        ticket(&db, "PROJ-1", TicketStatus::Todo, false, vec![]);
        not_ready(&db, "PROJ-1", "2026-01-01T00:01:00Z");
        let host = FakeHost::new();
        let skills = [("FLEET_GROOM_SKILL", Some("groom-ticket")), ("FLEET_ASSESS_SKILL", Some("assess-ticket"))];
        launch_boatswain(&db, &host, "/project", "PROJ-1", &skills, &BARE).unwrap();
        let (name, cwd, cmd) = host.spawned.borrow()[0].clone();
        assert_eq!((name.as_str(), cwd.as_str()), ("boatswain-PROJ-1", "/project"));
        assert!(cmd.starts_with("FLEET_GROOM_SKILL=groom-ticket FLEET_ASSESS_SKILL=assess-ticket claude "), "the project's skills ride in: {cmd}");
        assert!(cmd.contains("--agent boatswain -- 'Groom PROJ-1 to Ready, to its brief: AC-GAP: AC2 doesn'\\''t say"), "{cmd}");
        assert!(!cmd.contains("FLEET_TICKET"), "a boatswain keeps the operator's verbs: {cmd}");
        let live = SessionRepo::live(&db).unwrap();
        assert!(live.iter().any(|s| s.kind == CrewKind::Boatswain && s.ticket == Some(TicketKey("PROJ-1".into()))));
    }

    #[test]
    fn stands_down_a_dead_captain() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        let mut cog = captain_cog("PROJ-100");
        cog.liveness = Liveness::Dead; // finished its pass (or crashed) on a still-active convoy
        assert_eq!(
            plan(&db, &[cog], true, &LIVE).unwrap(),
            vec![Action::StandDownCaptain { convoy: "PROJ-100".into() }]
        );
    }

    #[test]
    fn executes_launch_captain_records_a_ticketless_session_and_injects_the_convoy_env() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::Todo);
        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        assert_eq!(tick(&db, &tracker, &host, &FakeForge::new(), &[], "/project", &LIVE).unwrap(), 1);

        let live = db.live().unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].kind, CrewKind::Captain);
        assert!(live[0].ticket.is_none(), "a captain is ticketless");
        assert_eq!(live[0].convoy, Some(ConvoyKey("PROJ-100".into())));
        // launched in the project checkout (no worktree), convoy identity injected via FLEET_CONVOY, no Jira.
        let spawned = host.spawned.borrow();
        assert_eq!(spawned.len(), 1);
        let (name, cwd, cmd) = &spawned[0];
        assert_eq!((name.as_str(), cwd.as_str()), ("captain-PROJ-100", "/project"));
        assert!(
            cmd.starts_with("FLEET_CONVOY=PROJ-100 claude --session-id ") && cmd.ends_with(" --agent captain"),
            "cmd was: {cmd}"
        );
        assert!(tracker.moves.borrow().is_empty());
    }

    #[test]
    fn a_cog_launches_at_its_kinds_effort_over_the_fleet_wide_one() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::Todo);
        let host = FakeHost::new();
        let levers = Levers { effort: Some(Effort::High), efforts: [("captain".to_string(), Effort::Xhigh)].into(), ..LIVE };
        tick(&db, &FakeTracker::new(), &host, &FakeForge::new(), &[], "/project", &levers).unwrap();
        let spawned = host.spawned.borrow();
        assert!(spawned[0].2.starts_with("FLEET_CONVOY=PROJ-100 claude --effort xhigh --session-id "), "{}", spawned[0].2);
    }

    fn navigated(db: &impl Ledger, goal: bool, standing: bool) -> ConvoyKey {
        let c = ConvoyKey("PROJ-100".into());
        db.open(&c, None, standing, "t1").unwrap();
        convoy_ticket(db, "PROJ-1", "PROJ-100", TicketStatus::InProgress);
        if goal {
            db.set_goal(&c, &TicketKey("PROJ-1".into()), "t1").unwrap();
        }
        c
    }

    fn navigator_pass(db: &impl Ledger, ended: &str) {
        let pass = Session { kind: CrewKind::Navigator, tmux_session: "navigator-PROJ-100".into(), ..captain_cog("PROJ-100").session };
        let id = SessionRepo::start(db, &pass).unwrap().expect("session start");
        SessionRepo::end(db, &id, ended).unwrap();
    }

    fn navigator_cogs(plan: Vec<Action>) -> Vec<Action> {
        plan.into_iter().filter(|a| matches!(a, Action::LaunchNavigator { .. } | Action::StandDownNavigator { .. })).collect()
    }

    #[test]
    fn every_convoy_with_a_goal_has_a_navigator_but_a_standing_or_anchored_one() {
        let launch = vec![Action::LaunchNavigator { convoy: "PROJ-100".into() }];
        for (goal, standing) in [(false, false), (true, true)] {
            let db = db();
            navigated(&db, goal, standing);
            assert!(navigator_cogs(plan(&db, &[], true, &LIVE).unwrap()).is_empty(), "goal {goal}, standing {standing}: none");
        }
        let db = db();
        let c = navigated(&db, true, false);
        assert_eq!(navigator_cogs(plan(&db, &[], true, &LIVE).unwrap()), launch, "no pass yet: due");
        ConvoyRepo::anchor(&db, &c, "t2").unwrap();
        assert!(navigator_cogs(plan(&db, &[], true, &LIVE).unwrap()).is_empty(), "an anchored convoy holds it");
    }

    #[test]
    fn a_navigator_passes_again_only_once_its_convoy_moved_and_it_rested() {
        let launch = vec![Action::LaunchNavigator { convoy: "PROJ-100".into() }];
        let db = db();
        navigated(&db, true, false);
        convoy_ticket(&db, "PROJ-2", "PROJ-100", TicketStatus::Todo);
        navigator_pass(&db, "2026-01-01T00:10:00Z");
        assert!(navigator_cogs(plan(&db, &[], true, &LIVE).unwrap()).is_empty(), "nothing moved since its pass: idle");

        TicketRepo::set_held(&db, &TicketKey("PROJ-2".into()), true, Some("not Ready"), "2026-01-01T00:05:00Z").unwrap();
        assert!(navigator_cogs(plan(&db, &[], true, &LIVE).unwrap()).is_empty(), "a hold before its finish was its own pass's");
        TicketRepo::set_held(&db, &TicketKey("PROJ-2".into()), false, None, "2026-01-01T00:20:00Z").unwrap();
        assert_eq!(navigator_cogs(plan(&db, &[], true, &LIVE).unwrap()), launch, "a weigh since: due");
        let rest = Levers { policy: LinePolicy { navigator_sleep_secs: 3600, ..LIVE.policy }, ..LIVE };
        navigator_pass(&db, &now_rfc3339());
        TicketRepo::set_held(&db, &TicketKey("PROJ-2".into()), true, Some("not Ready"), "2999-01-01T00:00:00Z").unwrap();
        assert!(navigator_cogs(plan(&db, &[], true, &rest).unwrap()).is_empty(), "moved, but resting after its pass");
        assert_eq!(navigator_cogs(plan(&db, &[], true, &LIVE).unwrap()), launch, "moved and rested");

    }

    #[test]
    fn a_boatswain_finishing_on_a_convoys_ticket_makes_its_navigator_due() {
        let db = db();
        navigated(&db, true, false);
        navigator_pass(&db, "2026-01-01T00:10:00Z");
        convoy_ticket(&db, "PROJ-3", "PROJ-100", TicketStatus::Todo);
        let b = boatswain(&db, "PROJ-3", "2026-01-01T00:11:00Z", Liveness::Active);
        assert!(navigator_cogs(plan(&db, std::slice::from_ref(&b), true, &LIVE).unwrap()).is_empty(), "a boatswain grooming: not yet");
        SessionRepo::end(&db, &b.session.id, "2026-01-01T00:12:00Z").unwrap();
        assert_eq!(
            navigator_cogs(plan(&db, &[], true, &LIVE).unwrap()),
            [Action::LaunchNavigator { convoy: "PROJ-100".into() }],
            "its boatswain finished: the path is re-checked"
        );
    }

    #[test]
    fn a_navigator_stands_down_when_done_or_dead_but_waits_escalated() {
        let db = db();
        let c = navigated(&db, true, false);
        let pass = Session { kind: CrewKind::Navigator, tmux_session: "navigator-PROJ-100".into(), ..captain_cog("PROJ-100").session };
        let id = SessionRepo::start(&db, &pass).unwrap().expect("session start");
        let cog = |liveness| Cog { session: Session { id: id.clone(), ..pass.clone() }, liveness };
        let report = |state| ReportRepo::record(&db, &Report { session: id.clone(), state: CogState::Navigator(state), last_action: None, reported_at: now_rfc3339() }).unwrap();
        let down = vec![Action::StandDownNavigator { convoy: "PROJ-100".into() }];

        assert!(navigator_cogs(plan(&db, &[cog(Liveness::Active)], true, &LIVE).unwrap()).is_empty(), "mid-pass");
        report(domain::NavigatorState::Escalated);
        assert!(navigator_cogs(plan(&db, &[cog(Liveness::Quiet)], true, &LIVE).unwrap()).is_empty(), "escalated: it waits for the operator");
        assert_eq!(navigator_cogs(plan(&db, &[cog(Liveness::Dead)], true, &LIVE).unwrap()), down, "dead");
        report(domain::NavigatorState::Done);
        assert_eq!(navigator_cogs(plan(&db, &[cog(Liveness::Active)], true, &LIVE).unwrap()), down, "done");
        report(domain::NavigatorState::Escalated);
        ConvoyRepo::anchor(&db, &c, "t2").unwrap();
        assert_eq!(navigator_cogs(plan(&db, &[cog(Liveness::Active)], true, &LIVE).unwrap()), down, "its convoy anchored");
    }

    #[test]
    fn a_navigator_launches_in_the_project_with_its_convoy_its_kind_and_the_projects_skills() {
        let db = db();
        navigated(&db, true, false);
        let host = FakeHost::new();
        let levers = Levers { path_skill: Some("assess-epic".into()), groom_skill: Some("groom-ticket".into()), ..LIVE };
        execute(&Action::LaunchNavigator { convoy: "PROJ-100".into() }, &db, &FakeTracker::new(), &host, &FakeForge::new(), "/project", &levers).unwrap();
        let (name, cwd, cmd) = host.spawned.borrow()[0].clone();
        assert_eq!((name.as_str(), cwd.as_str()), ("navigator-PROJ-100", "/project"));
        assert!(cmd.starts_with("FLEET_PATH_SKILL=assess-epic FLEET_GROOM_SKILL=groom-ticket FLEET_COG=navigator FLEET_CONVOY=PROJ-100 claude "), "{cmd}");
        assert!(cmd.contains("--agent navigator"), "{cmd}");
        execute(&Action::StandDownNavigator { convoy: "PROJ-100".into() }, &db, &FakeTracker::new(), &host, &FakeForge::new(), "/project", &levers).unwrap();
        assert!(SessionRepo::live(&db).unwrap().is_empty());
    }

    #[test]
    fn a_captain_is_handed_the_projects_readiness_check_and_filing_skill() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::Todo);
        let host = FakeHost::new();
        let levers = Levers { assess_skill: Some("assess-ticket".into()), create_skill: Some("create-ticket".into()), ..LIVE };
        tick(&db, &FakeTracker::new(), &host, &FakeForge::new(), &[], "/project", &levers).unwrap();
        let cmd = host.spawned.borrow()[0].2.clone();
        assert!(cmd.starts_with("FLEET_ASSESS_SKILL=assess-ticket FLEET_CREATE_SKILL=create-ticket FLEET_CONVOY=PROJ-100 claude "), "{cmd}");
        assert_eq!(skill_env(&[("X", Some("a b;rm")), ("Y", None)]), "", "a name a skill can't have, or none, is left out");
    }

    #[test]
    fn executes_stand_down_captain_ends_the_session_and_kills_tmux() {
        let db = db();
        db.open(&ConvoyKey("PROJ-100".into()), None, false, "t1").unwrap();
        convoy_ticket(&db, "PROJ-1", "PROJ-100", TicketStatus::Todo);
        let tracker = FakeTracker::new();
        let host = FakeHost::new();
        tick(&db, &tracker, &host, &FakeForge::new(), &[], "/project", &LIVE).unwrap(); // launches the captain
        db.close(&ConvoyKey("PROJ-100".into()), "t2").unwrap(); // captain signs off → convoy inactive

        // live captain + inactive convoy → StandDownCaptain (the real session is found by convoy).
        assert_eq!(tick(&db, &tracker, &host, &FakeForge::new(), &[captain_cog("PROJ-100")], "/project", &LIVE).unwrap(), 1);
        assert!(db.live().unwrap().is_empty(), "the captain session ended");
        assert!(host.killed.borrow().iter().any(|n| n == "captain-PROJ-100"));
        assert!(tracker.moves.borrow().is_empty(), "a captain owns no ticket, so no Jira");
    }
}
