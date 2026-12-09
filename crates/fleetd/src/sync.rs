//! Sync the ledger from the external surfaces (PLAN §3: upsert-all the armada/board).
//! The scheduler will call these on a slow cadence (minutes), separate from the ~5s
//! liveness poll. For now `fleetd sync` runs the armada sync on demand.

use anyhow::Result;
use domain::ports::{Ledger, ConvoyRepo, Forge, OrderRepo, SessionRepo, ShipRepo, TicketRepo, Tracker};
use domain::{ConvoyKey, Ship, ShipId, ShipSnapshot, ShipState, TicketKey, TrackerTicket};
use std::collections::HashSet;

/// Fetch the board from the tracker and upsert each ticket,
/// preserving our own `held`/`created_at`. Run this BEFORE `sync_armada` so ships
/// can link their `ticket` FK.
pub fn sync_board(ledger: &impl Ledger, tracker: &dyn Tracker, now: &str) -> Result<usize> {
    let mut tickets = tracker.board()?;
    let count = tickets.len();
    // Off the board (no sprint, or another team's), the fleet still tracks an open convoy's
    // tickets, what it works (an order), and what those wait on: refresh them too, or their status
    // and `is blocked by` edges go stale — a captain would miss a ticket, a sailor would boot blind
    // to its blocker, and the gate would never lift.
    for convoy in ConvoyRepo::active(ledger)? {
        match tracker.children(&TicketKey(convoy.key.0.clone())) {
            Ok(children) => tickets.extend(children),
            Err(e) => tracing::warn!("sync: convoy {} not refreshed: {e:#}", convoy.key.0),
        }
    }
    let tracked = OrderRepo::queue(ledger)?.into_iter().map(|o| o.ticket).chain(ledger.added_members()?);
    let off_board = missing(&tickets, tracked);
    tickets.extend(fetch(tracker, &off_board, "off the board"));
    sync_with_blockers(ledger, tracker, &tickets, now)?;
    Ok(count)
}

/// Pull the convoy's tickets (its epic's children, whatever their sprint) and their blockers into
/// the ledger — `convoy open` runs it, so its captain starts on the whole convoy. Returns the
/// children, as the tracker has them now.
pub fn sync_convoy(ledger: &impl Ledger, tracker: &dyn Tracker, convoy: &ConvoyKey, now: &str) -> Result<Vec<TrackerTicket>> {
    let children = tracker.children(&TicketKey(convoy.0.clone()))?;
    sync_with_blockers(ledger, tracker, &children, now)?;
    Ok(children)
}

/// Sync `tickets` and each one's blockers, the ones not among them fetched in one call: the
/// blockers first, then the tickets, then the tickets' edges again, so an edge between two tickets
/// new to the ledger has both ends when it's written.
fn sync_with_blockers(ledger: &impl Ledger, tracker: &dyn Tracker, tickets: &[TrackerTicket], now: &str) -> Result<()> {
    let mut blockers = fetch(tracker, &missing(tickets, tickets.iter().flat_map(|t| t.blocked_by.iter().cloned())), "blocker");
    blockers.extend_from_slice(tickets);
    record(ledger, tracker, &blockers, now)?;
    for t in tickets {
        ledger.set_blocked_by(&t.key, &t.blocked_by)?;
    }
    Ok(())
}

pub fn record(ledger: &impl Ledger, tracker: &dyn Tracker, tickets: &[TrackerTicket], now: &str) -> Result<()> {
    for t in tickets {
        TicketRepo::sync(ledger, t, now)?;
    }
    let keys: Vec<TicketKey> = tickets.iter().map(|t| t.key.clone()).collect();
    ledger.set_peers(&keys, &tracker.assigned_peers(&keys)?)
}

/// The keys of `wanted` not among `have`, each once, in order.
fn missing(have: &[TrackerTicket], wanted: impl IntoIterator<Item = TicketKey>) -> Vec<TicketKey> {
    let mut seen: HashSet<TicketKey> = have.iter().map(|t| t.key.clone()).collect();
    wanted.into_iter().filter(|k| seen.insert(k.clone())).collect()
}

/// The tickets of `keys` the tracker returns, in one call; one it doesn't is logged and left for
/// the next sync.
fn fetch(tracker: &dyn Tracker, keys: &[TicketKey], what: &str) -> Vec<TrackerTicket> {
    if keys.is_empty() {
        return vec![];
    }
    match tracker.get_many(keys) {
        Ok(found) => {
            for k in keys.iter().filter(|k| !found.iter().any(|t| &t.key == *k)) {
                tracing::warn!("sync: {} ({what}) not refreshed", k.0);
            }
            found
        }
        Err(e) => {
            tracing::warn!("sync: {} tickets ({what}) not refreshed: {e:#}", keys.len());
            vec![]
        }
    }
}

/// Fetch the armada from the forge and upsert each ship (+ its snapshot). A ship's
/// `ticket` FK is linked only if we already track that ticket; otherwise left `None`
/// (the tracker sync creates tickets; a later reconcile links any stragglers). This
/// keeps the forge-only path from tripping the `ships.ticket` foreign key.
pub fn sync_armada(ledger: &impl Ledger, forge: &dyn Forge, now: &str) -> Result<usize> {
    let ships = forge.armada()?;
    let count = ships.len();
    let open: std::collections::HashSet<i64> = ships.iter().map(|s| s.iid).collect();
    for fs in ships {
        let linked = matches!(&fs.ticket, Some(k) if TicketRepo::get(ledger, k)?.is_some());
        // Enrich OUR ships (linked to a tracked ticket) with pipeline/approvals/threads, unless the
        // armada already carries them; allies keep the list data. Best-effort — a failed enrich
        // falls back.
        let fs = if linked && !forge.armada_is_exact() {
            match forge.snapshot(fs.iid) {
                Ok(enriched) => enriched,
                Err(e) => {
                    tracing::warn!("enrich !{} failed: {e:#}", fs.iid);
                    fs
                }
            }
        } else {
            fs
        };
        record_ship(ledger, fs, now)?;
    }
    retire_departed(ledger, forge, &open, now)?;
    Ok(count)
}

/// Upsert one MR and its snapshot, its ticket linked only if the ledger tracks that ticket (else
/// the FK would trip). The sync's step per ship, and `fleetc launch`'s for the MR it just opened.
pub fn record_ship(ledger: &impl Ledger, fs: domain::ForgeShip, now: &str) -> Result<ShipId> {
    let linked = matches!(&fs.ticket, Some(k) if TicketRepo::get(ledger, k)?.is_some());
    let id = ShipRepo::upsert(
        ledger,
        &Ship {
            id: ShipId(0), // ignored; assigned/looked-up by iid
            ticket: if linked { fs.ticket } else { None },
            iid: fs.iid,
            url: fs.url,
            target: fs.target,
            source: fs.source,
            pilot: fs.pilot,
            created_at: now.to_string(),
            ended_at: None,
            swept: None,
            reviewed: None,
            rounds: 0,
            trials: 0,
        },
    )?;
    ledger.sync_snapshot(&ShipSnapshot {
        ship: id.clone(),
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
        synced_at: now.to_string(),
    })?;
    Ok(id)
}

/// Ships that left the forge's open list merged or closed — the list never says which. Either way
/// it leaves `review_priority`. An ally's just ends. Ours is re-read once for its final state, then
/// ends — unless it merged and its ticket still has an order or a live cog: reconcile reaps that one
/// (Jira → Done, cleanup) and ends it. Best-effort per ship: a failed read is retried next sync.
fn retire_departed(ledger: &impl Ledger, forge: &dyn Forge, open: &std::collections::HashSet<i64>, now: &str) -> Result<()> {
    for ship in ledger.armada()?.into_iter().filter(|s| !open.contains(&s.iid)) {
        crate::settings::drop_from_review_priority(ledger, ship.iid)?;
        let Some(ticket) = &ship.ticket else {
            ShipRepo::retire(ledger, &ship.id, now)?;
            continue;
        };
        let fs = match forge.snapshot(ship.iid) {
            Ok(fs) => fs,
            Err(e) => {
                tracing::warn!("sync: departed !{} not re-read: {e:#}", ship.iid);
                continue;
            }
        };
        let merged = fs.state == ShipState::Merged;
        ledger.sync_snapshot(&ShipSnapshot {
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
            synced_at: now.to_string(),
        })?;
        let to_reap = merged
            && (OrderRepo::get(ledger, ticket)?.is_some()
                || SessionRepo::for_ticket(ledger, ticket)?.iter().any(|s| s.ended_at.is_none()));
        if !to_reap {
            ShipRepo::retire(ledger, &ship.id, now)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ledger::SqliteLedger;
    use domain::*;

    /// The open MRs (`.0`) plus ones only `snapshot` reaches (`.1`): merged or closed since. `.2`:
    /// the armada is exact (no per-MR enrich).
    struct FakeForge(Vec<ForgeShip>, Vec<ForgeShip>, bool);
    impl Forge for FakeForge {
        fn preflight(&self) -> Result<String> {
            Ok("fake".into())
        }
        fn stacks(&self) -> bool {
            true
        }

        fn armada_is_exact(&self) -> bool {
            self.2
        }
        fn armada(&self) -> Result<Vec<ForgeShip>> {
            Ok(self.0.clone())
        }
        fn snapshot(&self, iid: i64) -> Result<ForgeShip> {
            // Simulate enrichment: the detail fills approvals + pipeline.
            let mut fs = self.0.iter().chain(&self.1).find(|s| s.iid == iid).cloned()
                .ok_or_else(|| anyhow::anyhow!("no mr {iid}"))?;
            fs.approvals = Approvals { current: 1, required: 1 };
            fs.pipeline = Some(PipelineStatus::Success);
            Ok(fs)
        }
        fn review_state(&self, _: i64, _: &str) -> Result<ReviewState> {
            unimplemented!()
        }
        fn rebase(&self, _: i64) -> Result<()> {
            Ok(())
        }
        fn sync_blocks(&self, _: i64, _: &[i64]) -> Result<usize> {
            Ok(0)
        }
        fn arm_merge(&self, _: i64) -> Result<()> {
            Ok(())
        }
        fn disarm(&self, _: i64) -> Result<()> {
            Ok(())
        }
        fn close_mr(&self, _: i64) -> Result<()> {
            Ok(())
        }
        fn set_draft(&self, _: i64, _: bool) -> Result<()> {
            Ok(())
        }
        fn open_mr(&self, _: &domain::MrDraft) -> Result<String> {
            Ok("https://x/1".into())
        }
        fn describe_mr(&self, _: i64, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn retarget(&self, _: i64, _: &str) -> Result<()> {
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
        fn request_review(&self, _: &domain::TicketKey) -> Result<Vec<String>> {
            Ok(vec![])
        }
    }

    fn fs(iid: i64, ticket: Option<&str>) -> ForgeShip {
        ForgeShip {
            iid,
            url: "u".into(),
            target: "master".into(),
            source: String::new(),
            pilot: "p".into(),
            ticket: ticket.map(|t| TicketKey(t.into())),
            title: "T".into(),
            state: ShipState::Open,
            head_sha: "sha".into(),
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
    fn syncs_ships_and_links_only_known_tickets() {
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

        let forge = FakeForge(vec![fs(1, Some("PROJ-1")), fs(2, Some("PROJ-999")), fs(3, None)], vec![], false);
        let n = sync_armada(&db, &forge, "now").unwrap();

        assert_eq!(n, 3);
        assert_eq!(ShipRepo::armada(&db).unwrap().len(), 3);
        // PROJ-1 is tracked → linked; PROJ-999 unknown → None; iid 3 had no ticket.
        assert_eq!(
            ShipRepo::get_by_iid(&db, 1).unwrap().unwrap().ticket,
            Some(TicketKey("PROJ-1".into()))
        );
        assert_eq!(ShipRepo::get_by_iid(&db, 2).unwrap().unwrap().ticket, None);
        // and a snapshot was written.
        let id = ShipRepo::get_by_iid(&db, 1).unwrap().unwrap().id;
        assert!(db.snapshot(&id).unwrap().is_some());

        // OUR ship (PROJ-1, tracked) is enriched; the unknown/allied ships are not.
        assert_eq!(db.snapshot(&id).unwrap().unwrap().approvals, Approvals { current: 1, required: 1 });
        let ally = ShipRepo::get_by_iid(&db, 2).unwrap().unwrap().id; // PROJ-999, untracked
        assert_eq!(db.snapshot(&ally).unwrap().unwrap().approvals, Approvals { current: 0, required: 0 });
    }

    /// The sprint board (`.0`) plus tickets only `get` reaches (`.1`): off the board, in no sprint.
    struct FakeTracker(Vec<TrackerTicket>, Vec<TrackerTicket>);
    thread_local! {
        /// Each `get_many` call's keys, on this test's thread.
        static CALLS: std::cell::RefCell<Vec<Vec<String>>> = const { std::cell::RefCell::new(vec![]) };
    }
    impl Tracker for FakeTracker {
        fn preflight(&self) -> Result<String> {
            Ok("fake".into())
        }
        fn board(&self) -> Result<Vec<TrackerTicket>> {
            Ok(self.0.clone())
        }
        fn get(&self, key: &TicketKey) -> Result<TrackerTicket> {
            self.0.iter().chain(&self.1).find(|t| &t.key == key).cloned().ok_or_else(|| anyhow::anyhow!("no {}", key.0))
        }
        fn get_many(&self, keys: &[TicketKey]) -> Result<Vec<TrackerTicket>> {
            CALLS.with(|c| c.borrow_mut().push(keys.iter().map(|k| k.0.clone()).collect()));
            Ok(keys.iter().filter_map(|k| self.get(k).ok()).collect())
        }
        fn transition(&self, _: &TicketKey, _: TicketStatus) -> Result<()> {
            Ok(())
        }
        fn assigned_peers(&self, _: &[TicketKey]) -> Result<Vec<(TicketKey, String)>> {
            Ok(vec![])
        }
        fn assign_to_me(&self, _: &TicketKey) -> Result<()> {
            Ok(())
        }
        fn claim(&self, _: &TicketKey) -> Result<()> {
            Ok(())
        }
        fn parent_of(&self, _: &TicketKey) -> Result<Option<TicketKey>> {
            Ok(None)
        }
        fn children(&self, parent: &TicketKey) -> Result<Vec<TrackerTicket>> {
            Ok(self.0.iter().chain(&self.1).filter(|t| t.convoy.as_ref().is_some_and(|c| c.0 == parent.0)).cloned().collect())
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

    fn tt(key: &str, status: TicketStatus) -> TrackerTicket {
        TrackerTicket {
            key: TicketKey(key.into()),
            title: "T".into(),
            status,
            assignee: Some("me".into()),
            convoy: None,
            blocked_by: vec![],
            labels: vec![],
        }
    }

    #[test]
    fn sync_board_upserts_the_sprint() {
        let db = SqliteLedger::in_memory().unwrap();
        let tracker = FakeTracker(vec![
            tt("PROJ-1", TicketStatus::InProgress),
            tt("PROJ-2", TicketStatus::Todo),
        ], vec![]);
        let n = sync_board(&db, &tracker, "now").unwrap();
        assert_eq!(n, 2);
        assert_eq!(TicketRepo::board(&db).unwrap().len(), 2);
        assert_eq!(
            TicketRepo::get(&db, &TicketKey("PROJ-1".into())).unwrap().unwrap().status,
            Some(TicketStatus::InProgress)
        );
    }

    #[test]
    fn a_board_tickets_blocker_off_the_board_is_pulled_in_with_its_edge() {
        // PROJ-1 is in the sprint; its blocker PROJ-9 (another convoy's) isn't.
        let db = SqliteLedger::in_memory().unwrap();
        let mut blocked = tt("PROJ-1", TicketStatus::InProgress);
        blocked.blocked_by = vec![TicketKey("PROJ-9".into())];
        let tracker = FakeTracker(vec![blocked], vec![tt("PROJ-9", TicketStatus::Todo)]);

        sync_board(&db, &tracker, "now").unwrap();
        let t = TicketRepo::get(&db, &TicketKey("PROJ-1".into())).unwrap().unwrap();
        assert_eq!(t.blocked_by, vec![TicketKey("PROJ-9".into())], "the edge holds");
        assert_eq!(TicketRepo::get(&db, &TicketKey("PROJ-9".into())).unwrap().unwrap().status, Some(TicketStatus::Todo));
    }

    #[test]
    fn a_worked_ticket_off_the_board_is_refreshed_with_its_blocker() {
        // PROJ-3 fell out of every sprint, but the fleet still works it (an order); since its last
        // sync it moved on and gained a blocker, PROJ-4 — also off the board.
        let db = SqliteLedger::in_memory().unwrap();
        let stale = tt("PROJ-3", TicketStatus::Todo);
        sync_board(&db, &FakeTracker(vec![stale], vec![]), "then").unwrap();
        db.dispatch(&Order {
            ticket: TicketKey("PROJ-3".into()),
            auto_impl: true,
            fork_from: "origin/main".into(),
            ac_summary: "do it".into(),
            park_at: None,
            worktree_path: None,
            created_at: "then".into(),
        })
        .unwrap();
        let mut moved = tt("PROJ-3", TicketStatus::InQa);
        moved.blocked_by = vec![TicketKey("PROJ-4".into())];
        let tracker = FakeTracker(vec![tt("PROJ-1", TicketStatus::Todo)], vec![moved, tt("PROJ-4", TicketStatus::InQa)]);

        CALLS.with(|c| c.borrow_mut().clear());
        sync_board(&db, &tracker, "now").unwrap();
        let calls = CALLS.with(|c| c.borrow().clone());
        assert_eq!(calls, [vec!["PROJ-3".to_string()], vec!["PROJ-4".to_string()]], "one call for the off-board tickets, one for their blockers");
        let t = TicketRepo::get(&db, &TicketKey("PROJ-3".into())).unwrap().unwrap();
        assert_eq!(t.status, Some(TicketStatus::InQa), "refreshed off the board");
        assert_eq!(t.blocked_by, vec![TicketKey("PROJ-4".into())], "its blocker synced first, so the edge holds");
        assert_eq!(TicketRepo::get(&db, &TicketKey("PROJ-4".into())).unwrap().unwrap().status, Some(TicketStatus::InQa));
    }

    #[test]
    fn an_open_convoy_holds_its_epics_tickets_whatever_their_sprint() {
        // PROJ-5 and PROJ-6 are the epic PROJ-280's tickets, in no sprint; PROJ-6 waits on PROJ-7,
        // another epic's. Opening the convoy pulls them in, edges and all; each sync refreshes them.
        let db = SqliteLedger::in_memory().unwrap();
        let epic = ConvoyKey("PROJ-280".into());
        let child = |key: &str, status, blocked_by: Vec<&str>| TrackerTicket {
            convoy: Some(epic.clone()),
            blocked_by: blocked_by.into_iter().map(|b| TicketKey(b.into())).collect(),
            ..tt(key, status)
        };
        let off = vec![child("PROJ-5", TicketStatus::Todo, vec![]), child("PROJ-6", TicketStatus::Todo, vec!["PROJ-7"]), tt("PROJ-7", TicketStatus::InQa)];
        sync_convoy(&db, &FakeTracker(vec![], off), &epic, "now").unwrap();
        let six = TicketRepo::get(&db, &TicketKey("PROJ-6".into())).unwrap().unwrap();
        assert_eq!(six.blocked_by, vec![TicketKey("PROJ-7".into())], "its blocker came in first");
        db.open(&epic, None, false, "now").unwrap();

        let off = vec![child("PROJ-5", TicketStatus::Done, vec![]), child("PROJ-6", TicketStatus::Todo, vec!["PROJ-7"]), tt("PROJ-7", TicketStatus::InQa)];
        sync_board(&db, &FakeTracker(vec![], off), "later").unwrap();
        assert_eq!(TicketRepo::get(&db, &TicketKey("PROJ-5".into())).unwrap().unwrap().status, Some(TicketStatus::Done), "refreshed off the board");
    }

    #[test]
    fn a_tracked_ticket_met_first_as_a_blocker_still_pulls_in_its_own_blockers() {
        // Convoy PROJ-280's tickets, in no sprint. PROJ-1 waits on PROJ-2, added to convoy PROJ-290;
        // PROJ-4 waits on PROJ-5, a later ticket of the same epic. Each is met first as the other's
        // blocker, fetched alone — its own turn must still bring in what it waits on (PROJ-3, PROJ-6).
        let db = SqliteLedger::in_memory().unwrap();
        let (epic, added) = (ConvoyKey("PROJ-280".into()), ConvoyKey("PROJ-290".into()));
        let ticket = |key: &str, convoy: Option<&ConvoyKey>, blocked_by: Vec<&str>| TrackerTicket {
            convoy: convoy.cloned(),
            blocked_by: blocked_by.into_iter().map(|b| TicketKey(b.into())).collect(),
            ..tt(key, TicketStatus::Todo)
        };
        db.open(&epic, None, false, "then").unwrap();
        db.open(&added, None, false, "then").unwrap();
        TicketRepo::sync(&db, &ticket("PROJ-2", None, vec![]), "then").unwrap();
        db.add_member(&added, &TicketKey("PROJ-2".into()), "then").unwrap();
        let off = vec![
            ticket("PROJ-1", Some(&epic), vec!["PROJ-2"]),
            ticket("PROJ-2", None, vec!["PROJ-3"]),
            tt("PROJ-3", TicketStatus::InQa),
            ticket("PROJ-4", Some(&epic), vec!["PROJ-5"]),
            ticket("PROJ-5", Some(&epic), vec!["PROJ-6"]),
            tt("PROJ-6", TicketStatus::InQa),
        ];

        sync_board(&db, &FakeTracker(vec![], off), "now").unwrap();
        let get = |key: &str| TicketRepo::get(&db, &TicketKey(key.into())).unwrap();
        for (tracked, blocker) in [("PROJ-2", "PROJ-3"), ("PROJ-5", "PROJ-6")] {
            assert_eq!(get(tracked).unwrap().blocked_by, vec![TicketKey(blocker.into())], "{tracked}'s edge holds");
            let b = get(blocker).unwrap_or_else(|| panic!("{tracked}'s blocker {blocker} pulled in"));
            assert_eq!((b.status, b.synced_at.as_deref()), (Some(TicketStatus::InQa), Some("now")), "{blocker} refreshed");
        }
    }

    #[test]
    fn a_ship_that_left_the_open_list_ends_unless_its_merge_waits_on_a_reap() {
        let db = SqliteLedger::in_memory().unwrap();
        let board = vec![tt("PROJ-1", TicketStatus::InQa), tt("PROJ-2", TicketStatus::InQa)];
        sync_board(&db, &FakeTracker(board, vec![]), "now").unwrap();
        sync_armada(&db, &FakeForge(vec![fs(1, Some("PROJ-1")), fs(2, Some("PROJ-2")), fs(3, None)], vec![], false), "now").unwrap();
        db.dispatch(&Order {
            ticket: TicketKey("PROJ-2".into()),
            auto_impl: true,
            fork_from: "origin/main".into(),
            ac_summary: "do it".into(),
            park_at: None,
            worktree_path: None,
            created_at: "then".into(),
        })
        .unwrap();
        // All three left the open list: !1 closed, !2 merged (its order still open), !3 an ally.
        let mut closed = fs(1, Some("PROJ-1"));
        closed.state = ShipState::Closed;
        let mut merged = fs(2, Some("PROJ-2"));
        merged.state = ShipState::Merged;
        db.setting_set("review_priority", "3,9,1").unwrap();
        sync_armada(&db, &FakeForge(vec![], vec![closed, merged], false), "later").unwrap();
        assert_eq!(crate::settings::review_priority(&db), [9], "every MR that left the open list leaves the queue");

        let open: Vec<i64> = db.armada().unwrap().iter().map(|s| s.iid).collect();
        assert_eq!(open, vec![2], "the closed one and the ally end; the merge waits for its reap");
        let s2 = ShipRepo::get_by_iid(&db, 2).unwrap().unwrap();
        assert_eq!(ShipRepo::snapshot(&db, &s2.id).unwrap().unwrap().state, ShipState::Merged, "its final state, for reconcile");
    }

    #[test]
    fn an_exact_armada_is_taken_as_is() {
        // The forge's armada already carries each MR exact: ours isn't re-read one by one.
        let db = SqliteLedger::in_memory().unwrap();
        sync_board(&db, &FakeTracker(vec![tt("PROJ-1", TicketStatus::InProgress)], vec![]), "now").unwrap();
        let mut ours = fs(1, Some("PROJ-1"));
        ours.blocked_by = vec![7];
        sync_armada(&db, &FakeForge(vec![ours], vec![], true), "now").unwrap();
        let id = ShipRepo::get_by_iid(&db, 1).unwrap().unwrap().id;
        let snap = db.snapshot(&id).unwrap().unwrap();
        assert_eq!(snap.approvals, Approvals { current: 0, required: 0 }, "not the snapshot's enrichment");
        assert_eq!(snap.blocked_by, vec![7], "its declared blocks are kept");
    }

    #[test]
    fn board_then_armada_links_ship_tickets() {
        let db = SqliteLedger::in_memory().unwrap();
        // board first → PROJ-1 exists
        sync_board(&db, &FakeTracker(vec![tt("PROJ-1", TicketStatus::InProgress)], vec![]), "now").unwrap();
        // then armada → the ship for PROJ-1 links its FK
        sync_armada(&db, &FakeForge(vec![fs(1, Some("PROJ-1"))], vec![], false), "now").unwrap();
        assert_eq!(
            ShipRepo::get_by_iid(&db, 1).unwrap().unwrap().ticket,
            Some(TicketKey("PROJ-1".into()))
        );
    }
}
