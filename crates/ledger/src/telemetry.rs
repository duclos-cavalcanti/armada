//! telemetry — the fleet's cost/health store (PLAN §telemetry). A SEPARATE SQLite DB from the
//! operational ledger: telemetry is append-heavy (a row per cog `api_request`), so it stays off
//! the ledger's single-writer path and can't contend with reconcile/dispatch. fleetd's OTLP
//! receiver writes rows here; the read-side rollups consume them (optionally via DuckDB ATTACH).
//!
//! Logs-first: a row is one Claude Code log event (the granular `cost_usd`/tokens live on
//! `claude_code.api_request`). The hot facts (cost, model, attribution) are columns; the full
//! attribute bag stays in `attrs_json`, so a new Claude attribute never needs a migration.

use anyhow::Result;
use rusqlite::{params, Connection};

const SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS telemetry (
    id          INTEGER PRIMARY KEY,
    received_at TEXT NOT NULL,   -- fleetd ingest time (RFC3339)
    ts          TEXT,            -- the OTEL record time (RFC3339), when present
    event       TEXT NOT NULL,   -- log event name (body.stringValue), e.g. claude_code.api_request
    service     TEXT,            -- resource service.name (fleet-<role>)
    role        TEXT,            -- from the fleet.role resource attribute
    ticket      TEXT,            -- from the fleet.ticket resource attribute
    session_id  TEXT,            -- Claude's session.id
    cost_usd    REAL,            -- hot fact: per-request cost
    model       TEXT,            -- hot dimension
    attrs_json  TEXT NOT NULL    -- the remaining attributes (those not promoted to columns)
);
-- Access path: SUM(cost_usd) GROUP BY role[, ticket] over a time window (the rollup query).
CREATE INDEX IF NOT EXISTS telemetry_by_role_ticket ON telemetry(role, ticket);
CREATE INDEX IF NOT EXISTS telemetry_by_ts ON telemetry(ts);
CREATE TABLE IF NOT EXISTS grafana_receipts (
    segment_id          TEXT PRIMARY KEY,
    metrics_exported_at TEXT,
    logs_exported_at    TEXT,
    CHECK (metrics_exported_at IS NOT NULL OR logs_exported_at IS NOT NULL)
);
CREATE TABLE IF NOT EXISTS grafana_counters (
    series_key      TEXT PRIMARY KEY,
    start_unix_nano TEXT NOT NULL,
    value           REAL NOT NULL,
    count           INTEGER NOT NULL DEFAULT 0,
    buckets_json    TEXT NOT NULL DEFAULT '[]'
);
";

/// One ingested telemetry record (logs-first — a Claude Code log event).
#[derive(Debug, Clone, PartialEq)]
pub struct TelemetryRow {
    pub received_at: String,
    pub ts: Option<String>,
    pub event: String,
    pub service: Option<String>,
    pub role: Option<String>,
    pub ticket: Option<String>,
    pub session_id: Option<String>,
    pub cost_usd: Option<f64>,
    pub model: Option<String>,
    pub attrs_json: String,
}

/// The telemetry DB's schema version (`user_version`) — bump with `SCHEMA` (see the ledger's).
pub const SCHEMA_VERSION: i64 = 1;

/// The telemetry store — a dedicated SQLite DB, separate from the operational ledger.
pub struct TelemetryStore {
    conn: Connection,
}

impl TelemetryStore {
    /// Open (or create) the telemetry DB at `path`: WAL mode, schema applied.
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        crate::stamp(&conn, SCHEMA_VERSION, "telemetry")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Ok(Self { conn })
    }

    /// An in-memory store for tests.
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    /// Open read-only (no schema write, no WAL change) — for consumers like `fleetc cost`.
    /// Errors if the DB doesn't exist yet (nothing has been collected).
    pub fn open_readonly(path: &str) -> Result<Self> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(Self { conn })
    }

    /// Append one telemetry row; returns its rowid.
    pub fn record(&self, row: &TelemetryRow) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO telemetry
               (received_at, ts, event, service, role, ticket, session_id, cost_usd, model, attrs_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                row.received_at, row.ts, row.event, row.service, row.role,
                row.ticket, row.session_id, row.cost_usd, row.model, row.attrs_json,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Cost rolled up by role for records at/after `since` (RFC3339) — the hot read the dashboard
    /// wants. A one-off `claude` (no attribution) has a NULL role and rolls up under `interactive`.
    /// Sorted by spend, descending.
    pub fn cost_by_role(&self, since: &str) -> Result<Vec<(String, f64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(role, 'interactive') AS r, SUM(cost_usd) AS c
             FROM telemetry
             WHERE cost_usd IS NOT NULL AND ts >= ?1
             GROUP BY r
             ORDER BY c DESC",
        )?;
        let rows = stmt.query_map(params![since], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Receipt {
    pub metrics: bool,
    pub logs: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Counter {
    pub start_unix_nano: String,
    pub value: f64,
    pub count: i64,
    pub buckets: Vec<i64>,
}

impl TelemetryStore {
    pub fn receipts(&self, since: &str) -> Result<std::collections::HashMap<String, Receipt>> {
        let mut stmt = self.conn.prepare(
            "SELECT segment_id, metrics_exported_at IS NOT NULL, logs_exported_at IS NOT NULL FROM grafana_receipts
             WHERE metrics_exported_at >= ?1 OR logs_exported_at >= ?1",
        )?;
        let rows = stmt.query_map(params![since], |r| Ok((r.get(0)?, Receipt { metrics: r.get(1)?, logs: r.get(2)? })))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn counters(&self) -> Result<std::collections::HashMap<String, Counter>> {
        let mut stmt = self.conn.prepare("SELECT series_key, start_unix_nano, value, count, buckets_json FROM grafana_counters")?;
        let rows = stmt.query_map([], |r| {
            let buckets: String = r.get(4)?;
            Ok((r.get(0)?, Counter { start_unix_nano: r.get(1)?, value: r.get(2)?, count: r.get(3)?, buckets: serde_json::from_str(&buckets).unwrap_or_default() }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn commit_metrics(&self, counters: &[(String, Counter)], segments: &[String], at: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for (key, c) in counters {
            tx.execute(
                "INSERT INTO grafana_counters (series_key, start_unix_nano, value, count, buckets_json) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(series_key) DO UPDATE SET value = excluded.value, count = excluded.count, buckets_json = excluded.buckets_json",
                params![key, c.start_unix_nano, c.value, c.count, serde_json::to_string(&c.buckets)?],
            )?;
        }
        for id in segments {
            tx.execute(
                "INSERT INTO grafana_receipts (segment_id, metrics_exported_at) VALUES (?1, ?2)
                 ON CONFLICT(segment_id) DO UPDATE SET metrics_exported_at = excluded.metrics_exported_at",
                params![id, at],
            )?;
        }
        Ok(tx.commit()?)
    }

    pub fn commit_logs(&self, segments: &[String], at: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for id in segments {
            tx.execute(
                "INSERT INTO grafana_receipts (segment_id, logs_exported_at) VALUES (?1, ?2)
                 ON CONFLICT(segment_id) DO UPDATE SET logs_exported_at = excluded.logs_exported_at",
                params![id, at],
            )?;
        }
        Ok(tx.commit()?)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkSegment {
    pub session_id: String,
    pub role: String,
    pub ticket: Option<String>,
    pub convoy: Option<String>,
    pub iid: Option<i64>,
    pub head_sha: Option<String>,
    pub model: String,
    pub effort: Option<String>,
    pub provider: Option<String>,
    pub window: Option<String>,
    pub ended_at: Option<String>,
    pub started_at: String,
    pub finished_at: String,
    pub requests: i64,
    pub turns: i64,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
}

const WORK_SEGMENTS: &str = r#"
WITH cogs AS (
  SELECT harness_session_id AS sid, max(id) AS cog FROM l.sessions WHERE harness_session_id IS NOT NULL GROUP BY 1
),
req AS (
  SELECT t.session_id AS sid, t.ts, t.role AS t_role, t.ticket AS t_ticket, t.cost_usd AS usd,
         coalesce(t.model, '?') AS model,
         json_extract(t.attrs_json, '$.effort') AS effort,
         json_extract(t.attrs_json, '$."anthropic.provider"') AS provider,
         json_extract(t.attrs_json, '$."prompt.id"') AS prompt,
         coalesce(json_extract(t.attrs_json, '$.input_tokens'), 0) AS input,
         coalesce(json_extract(t.attrs_json, '$.cache_read_tokens'), 0) AS cache_read,
         coalesce(json_extract(t.attrs_json, '$.cache_creation_tokens'), 0) AS cache_write,
         coalesce(json_extract(t.attrs_json, '$.output_tokens'), 0) AS output,
         cogs.cog
  FROM telemetry t LEFT JOIN cogs ON cogs.sid = t.session_id
  WHERE t.event = 'claude_code.api_request' AND t.cost_usd IS NOT NULL
    AND t.session_id IS NOT NULL AND t.ts IS NOT NULL
),
seg AS (
  SELECT sid, cog, t_role, t_ticket, model, effort,
         CASE WHEN cog IS NULL THEN substr(ts, 1, 14) || printf('%02d', (CAST(substr(ts, 15, 2) AS INTEGER) / 15) * 15) || ':00Z' END AS win,
         max(provider) AS provider, min(ts) AS first, max(ts) AS last, count(*) AS requests,
         count(DISTINCT prompt) AS turns, sum(input) AS input, sum(cache_read) AS cache_read,
         sum(cache_write) AS cache_write, sum(output) AS output, sum(usd) AS usd
  FROM req GROUP BY sid, cog, t_role, t_ticket, model, effort, win
  HAVING max(ts) >= ?1
),
attributed AS (
  SELECT seg.*, coalesce(s.kind, seg.t_role, 'interactive') AS role, coalesce(s.ticket, seg.t_ticket) AS ticket,
         s.ended_at, s.convoy AS cog_convoy, s.ship AS cog_ship
  FROM seg LEFT JOIN l.sessions s ON s.id = seg.cog
),
shipped AS (
  SELECT a.*, coalesce(a.cog_ship, (SELECT id FROM l.ships WHERE ticket = a.ticket ORDER BY created_at DESC LIMIT 1)) AS ship
  FROM attributed a
)
SELECT sh.sid, sh.role, sh.ticket,
       coalesce(sh.cog_convoy, (SELECT convoy FROM l.convoy_members WHERE ticket = sh.ticket), (SELECT convoy FROM l.tickets WHERE key = sh.ticket)),
       (SELECT iid FROM l.ships WHERE id = sh.ship), (SELECT head_sha FROM l.ship_snapshots WHERE ship_id = sh.ship),
       sh.model, sh.effort, sh.provider, sh.win, sh.ended_at, sh.first, sh.last, sh.requests, sh.turns,
       sh.input, sh.cache_read, sh.cache_write, sh.output, sh.usd
FROM shipped sh ORDER BY sh.last
"#;

pub fn work_segments(telemetry_db: &str, ledger_db: &str, since: &str) -> Result<Vec<WorkSegment>> {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(format!("file:{telemetry_db}?mode=ro"), flags)?;
    conn.execute("ATTACH DATABASE ?1 AS l", params![format!("file:{ledger_db}?mode=ro")])?;
    let mut stmt = conn.prepare(WORK_SEGMENTS)?;
    let rows = stmt.query_map(params![since], |r| {
        Ok(WorkSegment {
            session_id: r.get(0)?,
            role: r.get(1)?,
            ticket: r.get(2)?,
            convoy: r.get(3)?,
            iid: r.get(4)?,
            head_sha: r.get(5)?,
            model: r.get(6)?,
            effort: r.get(7)?,
            provider: r.get(8)?,
            window: r.get(9)?,
            ended_at: r.get(10)?,
            started_at: r.get(11)?,
            finished_at: r.get(12)?,
            requests: r.get(13)?,
            turns: r.get(14)?,
            input_tokens: r.get(15)?,
            cache_read_tokens: r.get(16)?,
            cache_write_tokens: r.get(17)?,
            output_tokens: r.get(18)?,
            cost_usd: r.get(19)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(role: &str, ticket: &str, ts: &str, cost: f64) -> TelemetryRow {
        TelemetryRow {
            received_at: "r".into(),
            ts: Some(ts.into()),
            event: "claude_code.api_request".into(),
            service: Some(format!("fleet-{role}")),
            role: Some(role.into()),
            ticket: Some(ticket.into()),
            session_id: Some("s1".into()),
            cost_usd: Some(cost),
            model: Some("claude-opus".into()),
            attrs_json: "{}".into(),
        }
    }

    #[test]
    fn records_a_row_and_returns_its_id() {
        let db = TelemetryStore::in_memory().unwrap();
        let id = db.record(&row("worker", "PROJ-1", "2026-10-13T00:00:00Z", 0.5)).unwrap();
        assert!(id > 0);
    }

    #[test]
    fn cost_by_role_sums_within_the_window_and_sorts_by_spend() {
        let db = TelemetryStore::in_memory().unwrap();
        db.record(&row("worker", "PROJ-1", "2026-10-13T01:00:00Z", 1.0)).unwrap();
        db.record(&row("worker", "PROJ-2", "2026-10-13T02:00:00Z", 2.0)).unwrap();
        db.record(&row("sailor", "PROJ-1", "2026-10-13T03:00:00Z", 0.5)).unwrap();
        // older than the window → excluded.
        db.record(&row("worker", "PROJ-9", "2026-10-12T00:00:00Z", 99.0)).unwrap();

        let got = db.cost_by_role("2026-10-13T00:00:00Z").unwrap();
        assert_eq!(got, vec![("worker".to_string(), 3.0), ("sailor".to_string(), 0.5)]);
    }

    #[test]
    fn a_null_role_rolls_up_under_interactive() {
        let db = TelemetryStore::in_memory().unwrap();
        db.record(&row("worker", "PROJ-1", "2026-10-14T01:00:00Z", 1.0)).unwrap();
        let mut one_off = row("x", "x", "2026-10-14T02:00:00Z", 2.0); // a bare `claude`
        one_off.role = None;
        one_off.ticket = None;
        db.record(&one_off).unwrap();

        let got = db.cost_by_role("2026-10-14T00:00:00Z").unwrap();
        assert_eq!(got, vec![("interactive".to_string(), 2.0), ("worker".to_string(), 1.0)]);
    }

    #[test]
    fn work_segments_join_a_cogs_session_and_window_the_rest() {
        use domain::ports::SessionRepo;
        let dir = std::env::temp_dir().join(format!("telemetry-segments-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (tdb, ldb) = (dir.join("t.db").to_string_lossy().into_owned(), dir.join("l.db").to_string_lossy().into_owned());
        let ledger = crate::SqliteLedger::open(&ldb).unwrap();
        let hand = domain::Session {
            id: domain::SessionId(0),
            kind: domain::CrewKind::Hand,
            ticket: None,
            convoy: None,
            worktree_path: "/wt".into(),
            tmux_session: "hand-x".into(),
            harness_session_id: Some("cog".into()),
            created_at: "2026-12-01T09:00:00Z".into(),
            ended_at: None,
            anchored_at: None,
            ship: None,
        };
        let id = ledger.start(&hand).unwrap().unwrap();
        ledger.end(&id, "2026-12-01T11:00:00Z").unwrap();
        let store = TelemetryStore::open(&tdb).unwrap();
        let req = |sid: &str, ts: &str, cost: f64| TelemetryRow {
            session_id: Some(sid.into()),
            role: None,
            ticket: None,
            attrs_json: r#"{"cache_read_tokens":4,"cache_creation_tokens":1,"prompt.id":"p"}"#.into(),
            ..row("x", "PROJ-1", ts, cost)
        };
        store.record(&req("cog", "2026-12-01T09:05:00Z", 1.0)).unwrap();
        store.record(&req("cog", "2026-12-01T10:55:00Z", 2.0)).unwrap();
        store.record(&req("me", "2026-12-01T10:01:00Z", 0.5)).unwrap();
        store.record(&req("me", "2026-12-01T10:16:00Z", 0.25)).unwrap();

        let all = work_segments(&tdb, &ldb, "").unwrap();
        let cog = all.iter().find(|s| s.session_id == "cog").unwrap();
        assert_eq!((cog.role.as_str(), cog.window.as_deref(), cog.ended_at.as_deref()), ("hand", None, Some("2026-12-01T11:00:00Z")));
        assert_eq!((cog.cost_usd, cog.requests, cog.turns, cog.cache_read_tokens, cog.cache_write_tokens), (3.0, 2, 1, 8, 2));
        let windows: Vec<_> = all.iter().filter(|s| s.session_id == "me").map(|s| (s.role.as_str(), s.window.as_deref().unwrap())).collect();
        assert_eq!(windows, [("interactive", "2026-12-01T10:00:00Z"), ("interactive", "2026-12-01T10:15:00Z")]);

        let recent = work_segments(&tdb, &ldb, "2026-12-01T10:30:00Z").unwrap();
        assert_eq!(recent.iter().map(|s| (s.session_id.as_str(), s.cost_usd)).collect::<Vec<_>>(), [("cog", 3.0)], "a segment ending after `since` keeps all its spend");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn receipts_and_counters_persist_per_signal() {
        let db = TelemetryStore::in_memory().unwrap();
        let c = Counter { start_unix_nano: "1".into(), value: 2.5, count: 1, buckets: vec![0, 1] };
        db.commit_metrics(&[("k".into(), c.clone())], &["a".into(), "b".into()], "2026-12-01T10:00:00Z").unwrap();
        db.commit_logs(&["a".into()], "2026-12-01T10:01:00Z").unwrap();
        let r = db.receipts("2026-12-01T00:00:00Z").unwrap();
        assert_eq!((r["a"], r["b"]), (Receipt { metrics: true, logs: true }, Receipt { metrics: true, logs: false }));
        assert!(db.receipts("2026-12-02T00:00:00Z").unwrap().is_empty(), "older receipts aren't read");
        let grown = Counter { start_unix_nano: "9".into(), value: 4.0, count: 2, buckets: vec![1, 1] };
        db.commit_metrics(&[("k".into(), grown)], &[], "2026-12-01T10:02:00Z").unwrap();
        let k = &db.counters().unwrap()["k"];
        assert_eq!((k.start_unix_nano.as_str(), k.value, k.count, &k.buckets), ("1", 4.0, 2, &vec![1, 1]), "a series keeps its first start");
    }
}
